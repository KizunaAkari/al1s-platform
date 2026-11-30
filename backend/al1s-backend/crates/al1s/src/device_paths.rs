use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

mod repository;

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/device_paths.rs"]
mod device_path_tests;

const OBSERVATION_WINDOW: TimeDelta = TimeDelta::seconds(30);
const HEARTBEAT_WINDOW: TimeDelta = TimeDelta::seconds(90);
const FUTURE_TOLERANCE: TimeDelta = TimeDelta::seconds(10);

#[derive(Debug)]
pub(crate) enum Error {
    Missing,
    Conflict(&'static str, &'static str),
    Database(sqlx::Error),
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Database(error)
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct Observation {
    pub device_id: Uuid,
    instance_id: Uuid,
    control_ready: bool,
    pub release_generation: Option<i32>,
    released_previous_instance_id: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Kind {
    Linux,
    Android,
}

impl Kind {
    fn decode(value: &str) -> Result<Self, sqlx::Error> {
        match value {
            "linux" => Ok(Self::Linux),
            "android" => Ok(Self::Android),
            _ => Err(sqlx::Error::Protocol("unexpected device path kind".into())),
        }
    }

    fn as_str(self) -> &'static str {
        match self {
            Self::Linux => "linux",
            Self::Android => "android",
        }
    }

    fn source(self) -> &'static str {
        match self {
            Self::Linux => "adb_serial",
            Self::Android => "apk_installation",
        }
    }

    fn mode(self) -> &'static str {
        match self {
            Self::Linux => "mounted",
            Self::Android => "standalone",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Active,
    Releasing,
    Released,
}

impl Phase {
    fn decode(value: &str) -> Result<Self, sqlx::Error> {
        match value {
            "active" => Ok(Self::Active),
            "releasing" => Ok(Self::Releasing),
            "released" => Ok(Self::Released),
            _ => Err(sqlx::Error::Protocol(
                "unexpected device authority state".into(),
            )),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
struct Authority {
    device_id: Uuid,
    holder_terminal_id: Option<Uuid>,
    instance_id: Option<Uuid>,
    requested_terminal_id: Option<Uuid>,
    generation: i32,
    state: Phase,
    require_ocr: bool,
}

struct Path {
    terminal: Uuid,
    kind: Kind,
    instance: Uuid,
    observed: DateTime<Utc>,
    heartbeat: DateTime<Utc>,
    ready_count: i32,
    control_ready: bool,
    protocol: i32,
    providers: Vec<String>,
}

struct State {
    authority: Authority,
    before: Authority,
    manager: Option<Uuid>,
    paths: Vec<Path>,
    pending_control: bool,
    editor_open: bool,
    pending_editor_same_holder: bool,
}

impl State {
    fn preferred(&self, now: DateTime<Utc>) -> Option<&Path> {
        let requires_ocr = self.authority.require_ocr;
        choose(&self.paths, now, |path| {
            !requires_ocr || path.providers.iter().any(|p| p == "ocr")
        })
    }

    fn holder_supports_release(&self) -> bool {
        self.paths
            .iter()
            .any(|p| Some(p.terminal) == self.authority.holder_terminal_id && p.protocol == 1)
    }

    fn request(&mut self, target: Uuid, generation: i32, now: DateTime<Utc>) -> Result<(), Error> {
        let current = self.authority;
        if generation != current.generation {
            return Err(Error::Conflict(
                "stale_path_generation",
                "Refresh the current path before handoff",
            ));
        }
        if self.preferred(now).map(|path| path.terminal) != Some(target) {
            return Err(Error::Conflict(
                "path_not_preferred",
                "Target must be the fresh policy-qualified path",
            ));
        }
        if (current.state == Phase::Active && current.holder_terminal_id == Some(target))
            || (current.state == Phase::Releasing && current.requested_terminal_id == Some(target))
        {
            return Ok(());
        }
        if self.pending_control {
            return Err(Error::Conflict(
                "outstanding_control",
                "Finish existing work and offline permits first",
            ));
        }
        if current.state != Phase::Active || !self.holder_supports_release() {
            return Err(Error::Conflict(
                "physical_release_required",
                "Current holder must support physical release",
            ));
        }
        self.request_release(target);
        Ok(())
    }

    fn request_release(&mut self, target: Uuid) {
        self.authority.state = Phase::Releasing;
        self.authority.requested_terminal_id = Some(target);
    }

    fn qualify(&mut self, required: &BTreeSet<&str>, now: DateTime<Utc>) {
        self.authority.require_ocr = required.contains("ocr");
        let candidate = choose(&self.paths, now, |path| {
            required
                .iter()
                .all(|p| path.providers.iter().any(|key| key == *p))
        })
        .map(|path| path.terminal);
        if let Some(candidate) =
            candidate.filter(|id| Some(*id) != self.authority.holder_terminal_id)
            && !self.pending_control
            && self.holder_supports_release()
        {
            self.request_release(candidate);
        }
    }

    fn advance(&mut self, item: Observation, terminal: Uuid, now: DateTime<Utc>) {
        let authority = &mut self.authority;
        let holder = authority.holder_terminal_id == Some(terminal);
        if holder && authority.instance_id.is_none() {
            authority.instance_id = Some(item.instance_id);
        }
        let same_instance = authority.instance_id == Some(item.instance_id);
        let release_matches = item.release_generation == Some(authority.generation);
        let replaced = holder
            && !same_instance
            && authority.instance_id == item.released_previous_instance_id
            && release_matches;
        if replaced
            && authority.state == Phase::Active
            && !self.pending_control
            && (!self.editor_open || self.pending_editor_same_holder)
        {
            authority.instance_id = Some(item.instance_id);
            authority.generation += 1;
        }
        if holder
            && authority.state == Phase::Releasing
            && (same_instance || replaced)
            && release_matches
            && !self.pending_control
            && !self.editor_open
        {
            authority.state = Phase::Released;
        }
        let Some((terminal, instance)) = self
            .preferred(now)
            .map(|path| (path.terminal, path.instance))
        else {
            return;
        };
        let authority = &mut self.authority;
        if authority.state == Phase::Released || authority.holder_terminal_id.is_none() {
            authority.holder_terminal_id = Some(terminal);
            authority.instance_id = Some(instance);
            authority.generation += 1;
            authority.state = Phase::Active;
            authority.requested_terminal_id = None;
        } else if Some(terminal) != authority.holder_terminal_id
            && !self.pending_control
            && self.holder_supports_release()
        {
            self.request_release(terminal);
        }
    }

    fn outcome(&self, item: Observation, terminal: Uuid, now: DateTime<Utc>) -> Outcome {
        let a = self.authority;
        let held = a.holder_terminal_id == Some(terminal);
        let releasing = a.state == Phase::Releasing;
        Outcome {
            device_id: a.device_id,
            generation: a.generation,
            state: a.state,
            holder_terminal_id: a.holder_terminal_id,
            holder_instance_id: a.instance_id,
            input_granted: a.state == Phase::Active
                && held
                && a.instance_id == Some(item.instance_id)
                && choose(&self.paths, now, |path| path.terminal == terminal).is_some(),
            release_requested: releasing && held,
            blocked_reason: if self.pending_control {
                Some("outstanding_control")
            } else if releasing {
                Some("physical_release_required")
            } else {
                None
            },
        }
    }
}

fn choose(paths: &[Path], now: DateTime<Utc>, qualifies: impl Fn(&Path) -> bool) -> Option<&Path> {
    paths
        .iter()
        .filter(|path| {
            path.protocol == 1
                && path.control_ready
                && path.ready_count >= 2
                && (now - OBSERVATION_WINDOW..=now + FUTURE_TOLERANCE).contains(&path.observed)
                && (now - HEARTBEAT_WINDOW..=now + FUTURE_TOLERANCE).contains(&path.heartbeat)
                && qualifies(path)
        })
        .min_by_key(|p| (p.kind != Kind::Linux, p.terminal))
}

#[derive(Serialize)]
pub(crate) struct Outcome {
    device_id: Uuid,
    generation: i32,
    state: Phase,
    holder_terminal_id: Option<Uuid>,
    holder_instance_id: Option<Uuid>,
    input_granted: bool,
    release_requested: bool,
    blocked_reason: Option<&'static str>,
}

#[derive(Serialize)]
pub(crate) struct View {
    device_id: Uuid,
    holder_terminal_id: Option<Uuid>,
    state: Phase,
    generation: i32,
    policy: &'static str,
    paths: Vec<PathView>,
}

#[derive(Serialize)]
struct PathView {
    kind: Kind,
    terminal_id: Uuid,
    display_name: String,
    online: bool,
    control_ready: bool,
    observed_at: Option<DateTime<Utc>>,
    ready_count: i32,
    authority_protocol: i32,
}

#[derive(Clone)]
pub(crate) struct Store {
    pool: PgPool,
}

impl Store {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub(crate) async fn view(&self, device: Uuid) -> Result<View, Error> {
        let mut tx = self.pool.begin().await?;
        let result = repository::view(&mut tx, device, Utc::now()).await?;
        tx.commit().await?;
        Ok(result)
    }

    pub(crate) async fn request(
        &self,
        device: Uuid,
        target: Uuid,
        generation: i32,
    ) -> Result<View, Error> {
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let targets = repository::lock_targets(&mut tx, &[device]).await?;
        if targets.is_empty() {
            return Err(Error::Missing);
        }
        let mut states = repository::states(&mut tx, targets, now).await?;
        states
            .get_mut(&device)
            .expect("locked device state")
            .request(target, generation, now)?;
        repository::save(&mut tx, &states, None, now).await?;
        let result = repository::view(&mut tx, device, now).await?;
        tx.commit().await?;
        Ok(result)
    }

    pub(crate) async fn observe(
        &self,
        terminal: Uuid,
        items: Vec<Observation>,
    ) -> Result<Vec<Outcome>, Error> {
        let ids: Vec<Uuid> = items.iter().map(|item| item.device_id).collect();
        if !(1..=100).contains(&ids.len())
            || ids.iter().copied().collect::<BTreeSet<_>>().len() != ids.len()
        {
            return Err(Error::Conflict(
                "invalid_path_batch",
                "Unique device observations required",
            ));
        }
        let now = Utc::now();
        let mut tx = self.pool.begin().await?;
        let targets = repository::lock_targets(&mut tx, &ids).await?;
        repository::record_observations(&mut tx, terminal, &items, &ids, targets.len(), now)
            .await?;
        let mut states = repository::states(&mut tx, targets, now).await?;
        let mut result = Vec::with_capacity(items.len());
        for item in items {
            let state = states
                .get_mut(&item.device_id)
                .expect("associated device state");
            state.advance(item, terminal, now);
            result.push(state.outcome(item, terminal, now));
        }
        repository::save(&mut tx, &states, Some(terminal), now).await?;
        tx.commit().await?;
        Ok(result)
    }
}

pub(crate) async fn qualify(
    tx: &mut Transaction<'_, Postgres>,
    requirements: &BTreeMap<Uuid, BTreeSet<&str>>,
) -> Result<(), sqlx::Error> {
    if requirements.is_empty() {
        return Ok(());
    }
    let now = Utc::now();
    let ids: Vec<_> = requirements.keys().copied().collect();
    let targets = repository::lock_targets(tx, &ids).await?;
    let mut states = repository::states(tx, targets, now).await?;
    for (id, state) in &mut states {
        state.qualify(&requirements[id], now);
    }
    repository::save(tx, &states, None, now).await
}
