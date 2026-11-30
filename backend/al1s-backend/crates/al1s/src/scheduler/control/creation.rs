use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, FixedOffset, NaiveDate, NaiveTime, TimeZone, Timelike, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use sqlx::{Postgres, Transaction};
use uuid::Uuid;

use super::{
    Error, Store,
    queries::task_view,
    writes::{self, Change},
};
use crate::scheduler::definitions;

pub(super) const MAX_OCCURRENCES: usize = 10_000;

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Single,
    Loop,
    Timed,
    Batch,
}

impl Kind {
    fn name(self) -> &'static str {
        match self {
            Self::Single => "single",
            Self::Loop => "loop",
            Self::Timed => "timed",
            Self::Batch => "batch",
        }
    }
}

#[derive(Deserialize, Serialize)]
struct Loop {
    repeat_count: i32,
}

#[derive(Deserialize, Serialize)]
pub(super) struct Timed {
    pub(super) timezone: String,
    pub(super) start_date: NaiveDate,
    pub(super) end_date: NaiveDate,
    pub(super) daily_times: Vec<DailyTime>,
}

#[derive(Clone)]
pub(crate) struct DailyTime {
    wall: NaiveTime,
    offset: Option<FixedOffset>,
}

impl<'de> Deserialize<'de> for DailyTime {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(d)?;
        let parsed = match &value {
            Value::String(text) => parse_wall_time(text),
            Value::Number(number) => number.as_f64().and_then(|seconds| {
                if !(0.0..86_400.0).contains(&seconds) {
                    return None;
                }
                let micros = (seconds * 1_000_000.0).round_ties_even() as u64;
                NaiveTime::from_num_seconds_from_midnight_opt(
                    (micros / 1_000_000) as u32,
                    (micros % 1_000_000 * 1000) as u32,
                )
                .map(|wall| Self {
                    wall,
                    offset: FixedOffset::east_opt(0),
                })
            }),
            _ => None,
        };
        parsed.ok_or_else(|| serde::de::Error::custom("invalid daily time"))
    }
}

impl Serialize for DailyTime {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        let format = if self.wall.nanosecond() == 0 {
            "%H:%M:%S"
        } else {
            "%H:%M:%S%.6f"
        };
        let mut value = self.wall.format(format).to_string();
        if let Some(offset) = self.offset {
            value.push_str(&offset.to_string());
        }
        s.serialize_str(&value)
    }
}

fn parse_wall_time(text: &str) -> Option<DailyTime> {
    let (time, suffix) =
        if let Some(time) = text.strip_suffix('Z').or_else(|| text.strip_suffix('z')) {
            (time, FixedOffset::east_opt(0))
        } else if let Some(index) = text.find(['+', '-']) {
            let (time, offset) = text.split_at(index);
            let normalized =
                if offset.len() == 5 && offset.as_bytes()[1..].iter().all(u8::is_ascii_digit) {
                    format!("{}:{}", &offset[..3], &offset[3..])
                } else {
                    offset.to_owned()
                };
            let date =
                DateTime::parse_from_rfc3339(&format!("2000-01-01T00:00:00{normalized}")).ok()?;
            (time, Some(*date.offset()))
        } else {
            (text, None)
        };
    let wall = NaiveTime::parse_from_str(time, "%H:%M:%S%.f")
        .or_else(|_| NaiveTime::parse_from_str(time, "%H:%M"))
        .ok()?;
    if wall.nanosecond() >= 1_000_000_000 {
        return None;
    }
    Some(DailyTime {
        wall: wall.with_nanosecond(wall.nanosecond() / 1000 * 1000)?,
        offset: suffix,
    })
}

impl Timed {
    pub(super) fn instants(&self, max_message: &'static str) -> Result<Vec<DateTime<Utc>>, Error> {
        if self.start_date > self.end_date {
            return Err(Error::Invalid(
                "invalid_timed_date_range",
                "Timed task end date must not precede start date",
            ));
        }
        if self.daily_times.is_empty() {
            return Err(Error::Invalid(
                "missing_timed_daily_times",
                "Timed task requires at least one daily time",
            ));
        }
        if self
            .daily_times
            .iter()
            .any(|time| time.offset.is_some() != self.daily_times[0].offset.is_some())
        {
            return Err(Error::Invalid(
                "invalid_timed_daily_times",
                "Daily times must consistently include or omit an offset",
            ));
        }
        let zone = self.timezone.parse::<chrono_tz::Tz>().map_err(|_| {
            Error::Invalid(
                "invalid_task_timezone",
                "Timed task timezone is not a valid IANA timezone",
            )
        })?;
        let times = self.local_times();
        let mut day = self.start_date;
        let mut results = BTreeSet::new();
        loop {
            for time in &times {
                let local = day.and_time(*time);
                let instant = zone
                    .from_local_datetime(&local)
                    .single()
                    .ok_or(Error::Invalid(
                        "ambiguous_timed_local_time",
                        "Timed task contains an ambiguous or nonexistent local time",
                    ))?;
                results.insert(instant.with_timezone(&Utc));
            }
            if results.len() > MAX_OCCURRENCES {
                return Err(Error::Invalid(
                    "invalid_timed_occurrence_count",
                    max_message,
                ));
            }
            if day == self.end_date {
                break;
            }
            day = day.succ_opt().ok_or(Error::Invalid(
                "invalid_timed_date_range",
                "Timed task date is out of range",
            ))?;
        }
        Ok(results.into_iter().collect())
    }

    pub(super) fn local_times(&self) -> Vec<NaiveTime> {
        let mut sorted = BTreeMap::new();
        for time in &self.daily_times {
            let seconds = i64::from(time.wall.num_seconds_from_midnight())
                - i64::from(
                    time.offset
                        .map(|offset| offset.local_minus_utc())
                        .unwrap_or(0),
                );
            let micros = seconds * 1_000_000 + i64::from(time.wall.nanosecond() / 1000);
            sorted.entry(micros).or_insert(time.wall);
        }
        sorted.into_values().collect()
    }
}

#[derive(Deserialize, Serialize)]
pub(crate) struct CreateTask {
    idempotency_key: String,
    name: String,
    task_type: Kind,
    source_module: String,
    logical_content_id: String,
    #[serde(default)]
    parameters: Map<String, Value>,
    requested_terminal_id: Option<Uuid>,
    requested_target_device_id: Option<Uuid>,
    #[serde(default = "timeout")]
    timeout_seconds: i32,
    #[serde(default)]
    max_retries: i32,
    #[serde(default)]
    record_video: bool,
    #[serde(rename = "loop")]
    repeat: Option<Loop>,
    timed: Option<Timed>,
}

fn timeout() -> i32 {
    1800
}
pub(super) fn trim(value: &str) -> &str {
    value.trim_matches(|c: char| c.is_whitespace() || ('\u{1c}'..='\u{1f}').contains(&c))
}

impl CreateTask {
    pub(crate) fn shape_valid(&self) -> bool {
        let lengths = [
            (&self.idempotency_key, 128),
            (&self.name, 160),
            (&self.source_module, 80),
            (&self.logical_content_id, 255),
        ];
        lengths
            .into_iter()
            .all(|(value, max)| (1..=max).contains(&value.chars().count()))
            && (1..=14_400).contains(&self.timeout_seconds)
            && (0..=100).contains(&self.max_retries)
            && match (self.task_type, &self.repeat, &self.timed) {
                (Kind::Single, None, None) => true,
                (Kind::Loop, Some(spec), None) => (1..=10_000).contains(&spec.repeat_count),
                (Kind::Timed, None, Some(spec)) => {
                    (1..=100).contains(&spec.timezone.chars().count())
                        && (1..=48).contains(&spec.daily_times.len())
                }
                _ => false,
            }
    }

    fn request_hash(&self) -> String {
        al1s_maa::manifest_hash(&serde_json::to_value(self).expect("task request serializes"))
    }
}

const REPLAY_CONFLICT: Error = Error::Conflict(
    "idempotency_key_reused",
    "Idempotency key was already used for a different task request",
);
const REPLAY_INCOMPLETE: Error = Error::Conflict(
    "task_state_incomplete",
    "Existing task request is incomplete",
);

impl Store {
    pub(crate) async fn create(
        &self,
        input: CreateTask,
        correlation: Uuid,
    ) -> Result<Value, Error> {
        let key = trim(&input.idempotency_key);
        let name = trim(&input.name);
        if key.is_empty() {
            return Err(Error::Invalid(
                "invalid_idempotency_key",
                "Idempotency key must contain 1 to 128 characters",
            ));
        }
        if name.is_empty() {
            return Err(Error::Invalid("invalid_task_name", "Task name is invalid"));
        }
        if trim(&input.source_module).is_empty() || trim(&input.logical_content_id).is_empty() {
            return Err(Error::Invalid(
                "invalid_execution_reference",
                "Execution definition reference is required",
            ));
        }
        let hash = input.request_hash();
        let mut tx = self.pool.begin().await?;
        let existing = replay(&mut tx, key, &hash).await?;
        tx.commit().await?;
        if let Some(existing) = existing {
            return Ok(existing);
        }
        definitions::check_submission(
            &self.pool,
            &input.source_module,
            &input.logical_content_id,
            &input.parameters,
            input.requested_target_device_id,
        )
        .await?;
        let now = Utc::now();
        let instants = if let Some(timed) = &input.timed {
            timed
                .instants("Timed task must create between 1 and 10000 occurrences")?
                .into_iter()
                .map(Some)
                .collect()
        } else if let Some(repeat) = &input.repeat {
            vec![None; repeat.repeat_count as usize]
        } else {
            vec![Some(now)]
        };

        let mut tx = self.pool.begin().await?;
        if let Some(existing) = replay(&mut tx, key, &hash).await? {
            tx.commit().await?;
            return Ok(existing);
        }
        writes::admit(
            &mut tx,
            input.requested_terminal_id,
            input.requested_target_device_id,
        )
        .await?;
        definitions::lock_task_content(
            &mut tx,
            trim(&input.source_module),
            trim(&input.logical_content_id),
        )
        .await?;
        let task = Uuid::new_v4();
        let kind = input.task_type.name();
        if !insert_task(&mut tx, task, &input, &hash, now).await? {
            let result = replay(&mut tx, key, &hash)
                .await?
                .ok_or(REPLAY_INCOMPLETE)?;
            tx.commit().await?;
            return Ok(result);
        }
        let mut changes = vec![Change {
            aggregate_type: "task_request",
            aggregate_id: task,
            from_status: None,
            to_status: "active",
            reason_code: "task_created",
        }];
        let mut revision = None;
        let schedule = if input.repeat.is_some() || input.timed.is_some() {
            let schedule = Uuid::new_v4();
            let timed = input.timed.as_ref();
            sqlx::query(
                "INSERT INTO task_schedules (id,task_request_id,schedule_type,status,total_occurrences,repeat_count,
                    timezone,start_date,end_date,current_revision,created_at,updated_at,row_version)
                 VALUES ($1,$2,$3,'active',$4,$5,$6,$7,$8,$9,$10,$10,1)",
            ).bind(schedule).bind(task).bind(kind).bind(instants.len() as i32)
                .bind(input.repeat.as_ref().map(|s|s.repeat_count)).bind(timed.map(|s|s.timezone.as_str()))
                .bind(timed.map(|s|s.start_date)).bind(timed.map(|s|s.end_date)).bind(timed.map(|_|1i32)).bind(now)
                .execute(&mut *tx).await?;
            if let Some(timed) = timed {
                revision = Some(save_revision(&mut tx, schedule, 1, timed, now).await?);
            }
            changes.push(Change {
                aggregate_type: "task_schedule",
                aggregate_id: schedule,
                from_status: None,
                to_status: "active",
                reason_code: "schedule_created",
            });
            Some(schedule)
        } else {
            None
        };
        add_occurrences(&mut tx, task, schedule, revision, 1, &instants, now).await?;
        writes::transitions(&mut tx, &changes, correlation, now).await?;
        writes::record(
            &mut tx,
            (
                "execution.task_created.v1",
                "execution.task.create",
                "task_created",
            ),
            ("task_request", task),
            correlation,
            now,
            json!({"task_id":task,"task_type":kind,"occurrence_count":instants.len()}),
        )
        .await?;
        let value = task_view(&mut tx, task).await?.ok_or(REPLAY_INCOMPLETE)?;
        tx.commit().await?;
        Ok(value)
    }
}

async fn insert_task(
    tx: &mut Transaction<'_, Postgres>,
    task: Uuid,
    input: &CreateTask,
    hash: &str,
    now: DateTime<Utc>,
) -> Result<bool, Error> {
    let inserted=sqlx::query(
        "INSERT INTO task_requests (id,idempotency_key,request_hash,name,task_type,lifecycle_status,source_module,
           logical_content_id,parameters,requested_terminal_id,requested_target_device_id,timeout_seconds,
           max_retries,record_video,created_at,row_version)
         VALUES ($1,$2,$3,$4,$5,'active',$6,$7,$8,$9,$10,$11,$12,$13,$14,1)
         ON CONFLICT (idempotency_key) DO NOTHING",
    ).bind(task).bind(trim(&input.idempotency_key)).bind(hash).bind(trim(&input.name)).bind(input.task_type.name()).bind(trim(&input.source_module))
       .bind(trim(&input.logical_content_id)).bind(sqlx::types::Json(&input.parameters)).bind(input.requested_terminal_id)
       .bind(input.requested_target_device_id).bind(input.timeout_seconds).bind(input.max_retries)
       .bind(input.record_video).bind(now).execute(&mut **tx).await;
    match inserted {
        Ok(value) => Ok(value.rows_affected() == 1),
        Err(sqlx::Error::Database(e)) if e.code().is_some_and(|code| code.starts_with("23")) => {
            Err(Error::Conflict(
                "task_creation_conflict",
                "Task creation conflicted",
            ))
        }
        Err(e) => Err(e.into()),
    }
}

pub(crate) async fn create_lineup_single(
    tx: &mut Transaction<'_, Postgres>,
    record: Uuid,
    terminal: Uuid,
    parameters: Map<String, Value>,
    correlation: Uuid,
) -> Result<Uuid, Error> {
    let input = CreateTask {
        idempotency_key: format!("lineup:{record}"),
        name: "阵容识别 · 1 张".to_owned(),
        task_type: Kind::Single,
        source_module: "lineup".to_owned(),
        logical_content_id: record.to_string(),
        parameters,
        requested_terminal_id: Some(terminal),
        requested_target_device_id: None,
        timeout_seconds: 180,
        max_retries: 0,
        record_video: false,
        repeat: None,
        timed: None,
    };
    let hash = input.request_hash();
    let key = &input.idempotency_key;
    if let Some(task) = replay_id(tx, key, &hash).await? {
        return Ok(task);
    }
    writes::admit(tx, Some(terminal), None).await?;
    let now = Utc::now();
    let task = Uuid::new_v4();
    if !insert_task(tx, task, &input, &hash, now).await? {
        return replay_id(tx, key, &hash).await?.ok_or(REPLAY_INCOMPLETE);
    }
    add_occurrences(tx, task, None, None, 1, &[Some(now)], now).await?;
    writes::transitions(
        tx,
        &[Change {
            aggregate_type: "task_request",
            aggregate_id: task,
            from_status: None,
            to_status: "active",
            reason_code: "task_created",
        }],
        correlation,
        now,
    )
    .await?;
    writes::record(
        tx,
        (
            "execution.task_created.v1",
            "execution.task.create",
            "task_created",
        ),
        ("task_request", task),
        correlation,
        now,
        json!({"task_id":task,"task_type":"single","occurrence_count":1}),
    )
    .await?;
    Ok(task)
}

async fn replay(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
    hash: &str,
) -> Result<Option<Value>, Error> {
    let Some(id) = replay_id(tx, key, hash).await? else {
        return Ok(None);
    };
    Ok(Some(task_view(tx, id).await?.ok_or(REPLAY_INCOMPLETE)?))
}

async fn replay_id(
    tx: &mut Transaction<'_, Postgres>,
    key: &str,
    hash: &str,
) -> Result<Option<Uuid>, Error> {
    let found = sqlx::query_as::<_, (Uuid, String, bool)>(
        "SELECT id,request_hash,deleted_at IS NOT NULL FROM task_requests WHERE idempotency_key=$1",
    )
    .bind(key)
    .fetch_optional(&mut **tx)
    .await?;
    let Some((id, expected, deleted)) = found else {
        return Ok(None);
    };
    if expected != hash {
        return Err(REPLAY_CONFLICT);
    }
    if deleted {
        return Err(REPLAY_INCOMPLETE);
    }
    Ok(Some(id))
}

pub(super) async fn save_revision(
    tx: &mut Transaction<'_, Postgres>,
    schedule: Uuid,
    number: i32,
    timed: &Timed,
    now: DateTime<Utc>,
) -> Result<Uuid, sqlx::Error> {
    let id = Uuid::new_v4();
    sqlx::query(
        "INSERT INTO task_schedule_revisions (id,schedule_id,revision,timezone,start_date,end_date,created_at)
         VALUES ($1,$2,$3,$4,$5,$6,$7)",
    ).bind(id).bind(schedule).bind(number).bind(&timed.timezone).bind(timed.start_date).bind(timed.end_date)
        .bind(now).execute(&mut **tx).await?;
    sqlx::query(
        "INSERT INTO task_schedule_revision_times (id,schedule_revision_id,ordinal,local_time)
         SELECT gen_random_uuid(),$1,t.ordinal::int,t.local_time
         FROM unnest($2::time[]) WITH ORDINALITY t(local_time,ordinal)",
    )
    .bind(id)
    .bind(timed.local_times())
    .execute(&mut **tx)
    .await?;
    Ok(id)
}

pub(crate) async fn add_occurrences(
    tx: &mut Transaction<'_, Postgres>,
    task: Uuid,
    schedule: Option<Uuid>,
    revision: Option<Uuid>,
    first: i32,
    instants: &[Option<DateTime<Utc>>],
    now: DateTime<Utc>,
) -> Result<Vec<Uuid>, sqlx::Error> {
    let ids=sqlx::query_scalar::<_,Uuid>(
        "WITH added AS (INSERT INTO plan_occurrences (id,task_request_id,schedule_id,schedule_revision_id,ordinal,scheduled_for,
             status,created_at,row_version)
         SELECT gen_random_uuid(),$1,$2,$3,($4::bigint + o.ordinal - 1)::int,o.scheduled_for,'planned',$6,1
         FROM unnest($5::timestamptz[]) WITH ORDINALITY o(scheduled_for,ordinal) RETURNING id,ordinal)
         SELECT id FROM added ORDER BY ordinal",
    ).bind(task).bind(schedule).bind(revision).bind(i64::from(first)).bind(instants).bind(now)
        .fetch_all(&mut **tx).await?;
    Ok(ids)
}

#[cfg(test)]
#[path = "../../../../../../../automation-tests/rust/work_creation.rs"]
mod tests;
