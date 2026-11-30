use super::*;
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use chrono::{DateTime, Utc};

#[test]
fn cursors_keep_the_python_wire_shape_and_an_explicit_timezone() {
    let id = Uuid::from_u128(4);
    let at: DateTime<Utc> = "2026-11-29T22:15:10.002340Z".parse().unwrap();
    let expected = format!(r#"{{"v":1,"at":"2026-11-29T22:15:10.002340+00:00","id":"{id}"}}"#);
    let wire = URL_SAFE_NO_PAD.encode(expected);
    assert_eq!(time_token(at, id), wire);
    assert_eq!(timestamp_cursor(Some(&wire)).unwrap(), Some((at, id)));
    let invalid = URL_SAFE_NO_PAD.encode(format!(
        r#"{{"v":1,"at":"2026-11-29T22:15:10","id":"{id}"}}"#
    ));
    assert!(matches!(
        timestamp_cursor(Some(&invalid)),
        Err(Error::Invalid("invalid_page_cursor", _))
    ));
    assert_eq!(
        ordinal_cursor(Some(&ordinal_token(73, id))).unwrap(),
        Some((73, id))
    );
    assert!(matches!(
        ordinal_cursor(Some(&ordinal_token(0, id))),
        Err(Error::Invalid("invalid_page_cursor", _))
    ));
}

#[test]
fn history_keeps_batch_state_separate_from_the_latest_execution() {
    let (cancel, delete) = task_actions("batch", "active", Some("ended"));
    assert!(cancel.allowed);
    assert!(!delete.allowed);
    assert!(!task_actions("single", "active", Some("ended")).0.allowed);
    assert_eq!(
        batch_summary("active", 4, 2, 0, 1)["execution_status"],
        "queued"
    );
    assert_eq!(
        batch_summary("active", 4, 2, 1, 1)["execution_status"],
        "running"
    );
    assert_eq!(batch_summary("completed", 4, 4, 0, 0)["result"], "success");
    assert_eq!(batch_summary("completed", 4, 3, 0, 0)["result"], "failure");
    assert_eq!(
        batch_summary("cancelled", 4, 0, 0, 0)["result"],
        Value::Null
    );
    let (pause, resume, terminate, revise) = schedule_actions("paused", "timed");
    assert!(!pause.allowed && resume.allowed && terminate.allowed && revise.allowed);
}
