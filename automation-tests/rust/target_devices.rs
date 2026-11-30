use super::*;

#[test]
fn target_availability_keeps_stale_and_unknown_observations_distinct() {
    let now = Utc::now();
    for (mode, service, signal, age, status, reason) in [
        (
            Mode::Unassigned,
            Some("online"),
            Some("device"),
            Some(1),
            "unknown",
            Some("not_mounted"),
        ),
        (
            Mode::Standalone,
            Some("offline"),
            Some("device"),
            Some(1),
            "unknown",
            Some("terminal_offline"),
        ),
        (
            Mode::Standalone,
            Some("online"),
            None,
            None,
            "unknown",
            Some("not_observed"),
        ),
        (
            Mode::Mounted,
            Some("online"),
            Some("device"),
            Some(31),
            "unknown",
            Some("adb_observation_stale"),
        ),
        (
            Mode::Mounted,
            Some("online"),
            Some("device"),
            Some(30),
            "connected",
            None,
        ),
        (
            Mode::Mounted,
            Some("online"),
            Some("unauthorized"),
            Some(1),
            "unauthorized",
            Some("adb_unauthorized"),
        ),
        (
            Mode::Standalone,
            Some("online"),
            Some("offline"),
            Some(1),
            "disconnected",
            Some("adb_offline"),
        ),
        (
            Mode::Mounted,
            Some("online"),
            Some("other"),
            Some(1),
            "unknown",
            Some("adb_state_unknown"),
        ),
    ] {
        let observed = age.map(|age| now - TimeDelta::seconds(age));
        let availability = Availability::from_observation(mode, service, signal, observed, now);
        assert_eq!(availability.availability, status);
        assert_eq!(availability.availability_reason, reason);
        if mode == Mode::Unassigned || service != Some("online") {
            assert!(availability.availability_observed_at.is_none());
        } else {
            assert_eq!(availability.availability_observed_at, observed);
        }
    }
}

#[test]
fn external_identifier_digest_and_unicode_hint_match_python() {
    let (digest, hint) = protected_identifier("adb_serial", " fixture控制权-0123456789 ").unwrap();
    assert_eq!(
        digest,
        "3c96f785e5567106522e9ba7892c6122fd21c26c5eaa1e4b6817c73ce5110eb0"
    );
    assert_eq!(hint, "…23456789");
    assert_eq!(
        protected_identifier("adb_serial", " 设备 ").unwrap().1,
        "设备"
    );
    assert_ne!(
        protected_identifier("android_id", "fixture控制权-0123456789")
            .unwrap()
            .0,
        digest
    );
    assert!(matches!(
        protected_identifier("adb_serial", " \u{3000} "),
        Err(Error::Invalid("empty_device_identifier", _))
    ));
}
