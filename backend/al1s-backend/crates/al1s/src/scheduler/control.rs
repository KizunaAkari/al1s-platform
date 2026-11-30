use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sqlx::PgPool;
use uuid::Uuid;

mod creation;
mod execution_actions;
mod queries;
mod schedules;
mod task_lifecycle;
mod writes;
pub(crate) use creation::CreateTask;
pub(crate) use creation::{add_occurrences, create_lineup_single};
pub(crate) use execution_actions::Retry;
pub(crate) use schedules::{Revision, ScheduleAction};
pub(crate) use writes::admit as admit_work;

#[derive(Debug)]
pub(crate) enum Error {
    Invalid(&'static str, &'static str),
    Missing(&'static str, &'static str),
    Conflict(&'static str, &'static str),
    ConflictDetail(&'static str, String),
    Database(sqlx::Error),
}

impl From<sqlx::Error> for Error {
    fn from(value: sqlx::Error) -> Self {
        Self::Database(value)
    }
}

const TASK_MISSING: Error = Error::Missing("task_not_found", "Task not found");
const SCHEDULE_MISSING: Error =
    Error::Missing("task_schedule_not_found", "Task Schedule not found");
const EXECUTION_MISSING: Error = Error::Missing("execution_not_found", "Execution not found");
const CURSOR_INVALID: Error = Error::Invalid("invalid_page_cursor", "Page cursor is invalid");

#[derive(Clone)]
pub(crate) struct Store {
    pool: PgPool,
}

impl Store {
    pub(crate) fn new(pool: PgPool) -> Self {
        Self { pool }
    }
}

#[derive(Serialize)]
pub(crate) struct Page {
    items: Vec<Value>,
    next_cursor: Option<String>,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Sort {
    #[default]
    Asc,
    Desc,
}

#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Scope {
    #[default]
    Current,
    History,
}

#[derive(Clone, Copy, Serialize)]
struct Action {
    allowed: bool,
    refusal_code: Option<&'static str>,
    refusal_message: Option<&'static str>,
}

impl Action {
    const fn allow() -> Self {
        Self {
            allowed: true,
            refusal_code: None,
            refusal_message: None,
        }
    }
    const fn refuse(code: &'static str, message: &'static str) -> Self {
        Self {
            allowed: false,
            refusal_code: Some(code),
            refusal_message: Some(message),
        }
    }
}

type TimestampCursor = Option<(DateTime<Utc>, Uuid)>;
type OrdinalCursor = Option<(i64, Uuid)>;

#[cfg(test)]
#[path = "../../../../../../automation-tests/rust/work_postgres.rs"]
mod postgres_tests;
