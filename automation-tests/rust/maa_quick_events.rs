use super::*;

#[test]
fn sequence_replay_retention_does_not_allow_rewriting_existing_events() {
    let now = Utc::now();
    let cutoff = now - TimeDelta::days(7);
    let event = |sequence, kind: &str, created_at| EventInput {
        sequence,
        kind: kind.to_owned(),
        step_number: None,
        code: None,
        created_at,
    };
    let stored = HashMap::from([(2, ("step_started".to_owned(), None, None))]);
    let valid = vec![
        event(1, "started", cutoff),
        event(2, "step_started", now),
        event(3, "log", now),
    ];
    let replay = unseen(valid, 2, cutoff, &stored).unwrap();
    assert_eq!(replay[0].sequence, 3);
    for (events, last, code) in [
        (
            vec![event(1, "log", now)],
            0,
            "quick_test_started_event_required",
        ),
        (
            vec![event(4, "log", now)],
            2,
            "quick_test_event_sequence_gap",
        ),
        (
            vec![event(2, "log", now)],
            2,
            "quick_test_event_replay_conflict",
        ),
        (
            vec![event(1, "started", now)],
            2,
            "quick_test_event_replay_conflict",
        ),
    ] {
        assert!(
            matches!(unseen(events,last,cutoff,&stored),Err(Error::Domain{code:found,..}) if found==code)
        );
    }
}

#[test]
fn rule_projection_uses_only_the_pinned_definition() {
    let definition = json!({"manifest":{"definitions":{"recovery:fixture":{"independent_rules":[
        {"name":"已冻结"},{"name":""}
    ]}}}});
    assert_eq!(
        rule(&definition, Some("maa_rule_started:recovery:fixture:0")).as_deref(),
        Some("已冻结")
    );
    assert_eq!(
        rule(&definition, Some("maa_rule_failed:recovery:fixture:1")).as_deref(),
        Some("独立规则 2")
    );
    assert!(rule(&definition, Some("maa_rule_failed:recovery:unknown:0")).is_none());
    assert!(rule(&definition, Some("maa_rule_succeeded:recovery:fixture:20")).is_none());
}
