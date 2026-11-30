use chrono::TimeDelta;

use super::*;

#[test]
fn a_revision_retains_materialized_and_matching_future_occurrences() {
    let now = Utc::now();
    let (past_materialized, planned, discarded) = (Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4());
    let (first, second, third, fourth) = (
        now + TimeDelta::days(1),
        now + TimeDelta::days(2),
        now + TimeDelta::days(3),
        now + TimeDelta::days(4),
    );
    let candidates = vec![
        (past_materialized, "materialized".to_owned(), first),
        (planned, "planned".to_owned(), second),
        (discarded, "planned".to_owned(), third),
    ];
    let (removed, retained, added) =
        reconcile(candidates.clone(), BTreeSet::from([first, second, fourth])).unwrap();
    assert_eq!(removed, vec![discarded]);
    assert_eq!(retained, 2);
    assert_eq!(added, vec![Some(fourth)]);
    assert!(matches!(
        reconcile(candidates, BTreeSet::from([second, fourth])),
        Err(Error::Conflict("materialized_occurrence_immutable", _))
    ));
}
