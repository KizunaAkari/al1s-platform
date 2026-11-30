use std::collections::{HashMap, HashSet};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{Error, MISSING, Store, get};

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/maa_quick_events.rs"]
mod tests;

#[derive(Deserialize, Serialize)]
pub(crate) struct EventInput {
    pub sequence: i32,
    kind: String,
    pub step_number: Option<i32>,
    pub code: Option<String>,
    created_at: DateTime<Utc>,
}

const INVALID: Error = Error::maa(
    422,
    "invalid_quick_test_events",
    "Quick-test events are invalid",
);

type EventRow = (i32, String, Option<i32>, Option<String>, DateTime<Utc>);

impl Store {
    pub(crate) async fn add_events(
        &self,
        id: Uuid,
        terminal: Uuid,
        events: Vec<EventInput>,
    ) -> Result<Value, Error> {
        if !(1..=50).contains(&events.len())
            || events.iter().any(|event| {
                !(1..=1000).contains(&event.sequence)
                    || !matches!(
                        event.kind.as_str(),
                        "started" | "step_started" | "step_succeeded" | "step_failed" | "log"
                    )
                    || event.step_number.is_some_and(|n| !(1..=1000).contains(&n))
                    || event
                        .code
                        .as_ref()
                        .is_some_and(|value| value.len() > 100 || !value.is_ascii())
            })
        {
            return Err(INVALID);
        }
        if events
            .iter()
            .map(|event| event.sequence)
            .collect::<HashSet<_>>()
            .len()
            != events.len()
        {
            return Err(Error::maa(
                422,
                "invalid_quick_test_events",
                "Duplicate event sequence",
            ));
        }
        let mut tx = self.pool.begin().await?;
        let session = get(&mut tx, id, true).await?;
        if session.terminal != terminal {
            return Err(MISSING);
        }
        if !matches!(session.status.as_str(), "claimed" | "completed") {
            return Err(Error::maa(
                409,
                "quick_test_session_conflict",
                "Quick-test session is not running",
            ));
        }
        let now = Utc::now();
        let cutoff = now - TimeDelta::days(7);
        if session.completed.is_some_and(|time| time <= cutoff) {
            return Err(Error::maa(
                409,
                "quick_test_event_window_closed",
                "Debug event window has closed",
            ));
        }
        if events.iter().any(|event| {
            event.created_at < session.created - TimeDelta::minutes(5)
                || event.created_at > now + TimeDelta::minutes(5)
        }) {
            return Err(Error::maa(
                422,
                "invalid_quick_test_events",
                "Event time is invalid",
            ));
        }
        let last = session.last_sequence;
        let replay_ids = events
            .iter()
            .filter(|event| event.sequence <= last)
            .map(|event| event.sequence)
            .collect::<Vec<_>>();
        let replay = if replay_ids.is_empty() {
            HashMap::new()
        } else {
            sqlx::query_as::<_,(i32,String,Option<i32>,Option<String>)>(
                "SELECT sequence,kind,step_number,code FROM maa_quick_test_events WHERE session_id=$1 AND sequence=ANY($2)",
            ).bind(id).bind(&replay_ids).fetch_all(&mut *tx).await?
                .into_iter().map(|(number,kind,step,code)|(number,(kind,step,code))).collect()
        };
        let incoming = unseen(events, last, cutoff, &replay)?;
        let accepted = last + incoming.len() as i32;
        if !incoming.is_empty() {
            let started = (last == 0).then(|| incoming[0].created_at);
            sqlx::query(
                "INSERT INTO maa_quick_test_events (session_id,sequence,kind,step_number,code,created_at)
                 SELECT $1,r.sequence,r.kind,r.step_number,r.code,r.created_at
                 FROM jsonb_to_recordset($2) r(sequence int,kind text,step_number int,code text,created_at timestamptz)
                 WHERE r.created_at>$3",
            ).bind(id).bind(sqlx::types::Json(incoming)).bind(cutoff).execute(&mut *tx).await?;
            sqlx::query(
                "UPDATE maa_quick_test_sessions SET event_last_sequence=$2,started_at=coalesce(started_at,$3) WHERE id=$1",
            ).bind(id).bind(accepted).bind(started).execute(&mut *tx).await?;
        }
        tx.commit().await?;
        Ok(json!({"last_sequence":accepted}))
    }

    pub(crate) async fn events(
        &self,
        script: Uuid,
        id: Uuid,
        after: i32,
        limit: u8,
    ) -> Result<Value, Error> {
        let mut tx = self.pool.begin().await?;
        let session = get(&mut tx, id, false).await?;
        if session.script != script {
            return Err(MISSING);
        }
        let rows = sqlx::query_as::<_, EventRow>(
            "SELECT sequence,kind,step_number,code,created_at FROM maa_quick_test_events
             WHERE session_id=$1 AND sequence>$2 ORDER BY sequence LIMIT $3",
        )
        .bind(id)
        .bind(after)
        .bind(i64::from(limit))
        .fetch_all(&mut *tx)
        .await?;
        tx.commit().await?;
        let next = rows
            .last()
            .filter(|_| rows.len() == usize::from(limit))
            .map(|row| row.0);
        let items=rows.into_iter().map(|(sequence,kind,step,code,created_at)|{
            let rule_name=if kind=="log"&&step.is_none(){rule(&session.definition,code.as_deref())}else{None};
            json!({"sequence":sequence,"kind":kind,"step_number":step,"code":code,"created_at":created_at,"rule_name":rule_name})
        }).collect::<Vec<_>>();
        Ok(json!({"items":items,"next_after":next}))
    }
}

type EventIdentity = (String, Option<i32>, Option<String>);

fn unseen(
    events: Vec<EventInput>,
    last: i32,
    cutoff: DateTime<Utc>,
    stored: &HashMap<i32, EventIdentity>,
) -> Result<Vec<EventInput>, Error> {
    for event in events.iter().filter(|event| event.sequence <= last) {
        let different = match stored.get(&event.sequence) {
            Some((kind, step, code)) => {
                kind != &event.kind || *step != event.step_number || code != &event.code
            }
            None => event.created_at > cutoff,
        };
        if different {
            return Err(Error::maa(
                409,
                "quick_test_event_replay_conflict",
                "Quick-test event sequence conflict",
            ));
        }
    }
    let incoming = events
        .into_iter()
        .filter(|event| event.sequence > last)
        .collect::<Vec<_>>();
    if last == 0
        && incoming
            .first()
            .is_some_and(|event| event.kind != "started")
    {
        return Err(Error::maa(
            409,
            "quick_test_started_event_required",
            "Quick-test event sequence conflict",
        ));
    }
    if incoming
        .iter()
        .zip(last + 1..)
        .any(|(event, expect)| event.sequence != expect)
    {
        return Err(Error::maa(
            409,
            "quick_test_event_sequence_gap",
            "Quick-test event sequence conflict",
        ));
    }
    Ok(incoming)
}

fn rule(definition: &Value, code: Option<&str>) -> Option<String> {
    let code = code?;
    let suffix = [
        "maa_rule_started:",
        "maa_rule_succeeded:",
        "maa_rule_failed:",
    ]
    .into_iter()
    .find_map(|prefix| code.strip_prefix(prefix))?;
    let (key, index) = suffix.rsplit_once(':')?;
    if key.is_empty() || key.contains('\n') || !index.bytes().all(|byte| byte.is_ascii_digit()) {
        return None;
    }
    let index = index.parse::<usize>().ok().filter(|index| *index < 50)?;
    let rule = definition["manifest"]["definitions"][key]["independent_rules"]
        .as_array()?
        .get(index)?
        .as_object()?;
    Some(
        rule.get("name")
            .and_then(Value::as_str)
            .filter(|name| !name.is_empty())
            .map(|name| name.chars().take(200).collect())
            .unwrap_or_else(|| format!("独立规则 {}", index + 1)),
    )
}
