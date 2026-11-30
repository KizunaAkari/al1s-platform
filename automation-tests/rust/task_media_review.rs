use super::*;

#[test]
fn confirmation_requires_download_or_explicit_expiry_for_every_reference() {
    let direct = Uuid::new_v4();
    let alias = Uuid::new_v4();
    let local = Uuid::new_v4();
    let required = HashSet::from([direct, alias]);
    assert!(matches!(
        require_downloads(&required, &[]),
        Err(Error::Conflict("screenshot_download_required", _))
    ));
    let mut artifacts = vec![
        (direct, "fixture-a".into(), "ready".into(), Some(Utc::now())),
        (local, alias.to_string(), "pending".into(), None),
    ];
    assert!(matches!(
        require_downloads(&required, &artifacts),
        Err(Error::Conflict("screenshot_download_required", _))
    ));
    artifacts[1].2 = "expired".into();
    assert!(require_downloads(&required, &artifacts).is_ok());
    artifacts[0].1 = alias.to_string();
    assert!(matches!(
        require_downloads(&required, &artifacts),
        Err(Error::Conflict("screenshot_download_required", _))
    ));
}
