use serde_json::json;

use super::*;

#[test]
fn setup_claim_generation_and_durable_report_match_the_python_contract() {
    let input = json!({
        "secure_lock":false,"provider_ready":true,"battery_exempt":true,
        "notifications_allowed":true,"wireless_recovery_enabled":false,
    });
    let facts: Facts = serde_json::from_value(input.clone()).unwrap();
    let expected = "8a31469f721eadca3f95f10466c6448c62b70d9410104f5e8a4c8403cebf0b82";
    assert_eq!(facts.digest(), expected);
    let mut invalid = input;
    invalid["provider_ready"] = json!(1);
    assert!(serde_json::from_value::<Facts>(invalid).is_err());
    let now = Utc::now();
    let (owner, replacement) = (Uuid::new_v4(), Uuid::new_v4());
    let mut check = Record {
        request_id: Uuid::new_v4(),
        terminal_id: Uuid::new_v4(),
        status: "claimed".into(),
        source: "manual".into(),
        requested_at: now,
        claimed_at: Some(now),
        instance_id: Some(owner),
        completed_at: None,
        facts: None,
        hash: None,
    };
    assert!(matches!(
        check.check_claim(replacement, now + TimeDelta::seconds(59)),
        Err(Error::Conflict("setup_check_busy", _))
    ));
    assert!(
        check
            .check_claim(replacement, now + TimeDelta::seconds(60))
            .is_ok()
    );
    assert!(check.check_report(owner, expected).unwrap());
    assert!(matches!(
        check.check_report(replacement, expected),
        Err(Error::Conflict("setup_check_instance_changed", _))
    ));
    check.status = "completed".into();
    check.hash = Some(expected.to_owned());
    assert!(!check.check_report(owner, expected).unwrap());
    assert!(matches!(
        check.check_report(owner, "changed"),
        Err(Error::Conflict("setup_check_report_conflict", _))
    ));
}
