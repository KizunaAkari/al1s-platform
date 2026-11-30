use std::io::Cursor;

use super::*;
use crate::{
    maa_archive::{
        imports,
        input::Intake,
        prepare::Selection,
        wire::{Script, encode},
    },
    maa_catalog::isolated_catalog_pool,
};

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test database"]
async fn import_admission_requires_exact_targets_and_fences_retries_and_replay() {
    let pool = isolated_catalog_pool().await;
    let [app, other, script, version] = std::array::from_fn(|_| Uuid::new_v4());
    let package = format!("com.example.admission{}", app.simple());
    let now = Utc::now();
    let document = json!({"version":2,"script_type":"module_process","target":{"application_package":package},
        "cleanup_on_finish":false,"steps":[{"action":"wait","seconds":1}]});
    let zip = encode(
        vec![Script {
            id: Uuid::new_v4(),
            name: "Duplicate".into(),
            package: package.clone(),
            display_name: "Admission fixture".into(),
            document: document.clone(),
        }],
        None,
        now,
    )
    .unwrap();
    let prepared =
        PreparedArchive::open(Cursor::new(&zip[..]), Intake::Upload, Selection::default()).unwrap();
    assert!(matches!(
        start(&pool, &prepared).await,
        Err(Error::Detailed {
            code: "archive_application_selection_required",
            ..
        })
    ));

    sqlx::query("INSERT INTO maa_applications(id,package_name,display_name,created_at,updated_at,row_version)
        VALUES ($1,$3,'Selected',now(),now(),1),($2,$3,'Other device',now(),now(),1)")
        .bind(app).bind(other).bind(&package).execute(&pool).await.unwrap();
    let ambiguous = match start(&pool, &prepared).await {
        Err(Error::Detailed {
            code: "archive_application_selection_required",
            context,
            ..
        }) => context,
        _ => panic!("the package matches two categories"),
    };
    let mut choices = [app, other];
    choices.sort_unstable();
    assert_eq!(ambiguous["application_ids"], json!(choices));
    sqlx::query("INSERT INTO maa_scripts(id,application_id,name,normalized_name,script_type,status,created_at,updated_at,row_version)
        VALUES ($1,$2,'Duplicate','duplicate','module_process','active',now(),now(),4)").bind(script).bind(app).execute(&pool).await.unwrap();
    sqlx::query("INSERT INTO maa_script_versions(id,script_id,revision,schema_version,manifest_hash,manifest,created_at)
        VALUES ($1,$2,1,2,$3,$4,now())").bind(version).bind(script).bind(al1s_maa::manifest_hash(&document)).bind(document)
        .execute(&pool).await.unwrap();
    sqlx::query("UPDATE maa_scripts SET current_version_id=$1 WHERE id=$2")
        .bind(version)
        .bind(script)
        .execute(&pool)
        .await
        .unwrap();
    let options = |expected: Option<i64>| Selection {
        target_applications: BTreeMap::from([(package.clone(), app)]),
        confirmed_overwrites: expected
            .into_iter()
            .map(|version| (script, version))
            .collect(),
    };
    let no_confirmation =
        PreparedArchive::open(Cursor::new(&zip[..]), Intake::Upload, options(None)).unwrap();
    let required = match start(&pool, &no_confirmation).await {
        Err(Error::Detailed {
            code: "archive_overwrite_confirmation_required",
            context,
            ..
        }) => context,
        _ => panic!("a saved version must be confirmed"),
    };
    assert_eq!(
        required["overwrites"],
        json!([{"script_id":script,"row_version":4,"application_id":app,
        "target_name":"Duplicate","incoming_name":"Duplicate","script_type":"module_process"}])
    );

    let confirmed =
        PreparedArchive::open(Cursor::new(&zip[..]), Intake::Upload, options(Some(4))).unwrap();
    let mut check = pool.begin().await.unwrap();
    let slots = resolve(&mut check, &confirmed).await.unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0].application, app);
    assert_eq!(slots[0].normalized_name, "duplicate");
    let existing = slots[0].existing.as_ref().unwrap();
    assert_eq!((existing.id, existing.row_version), (script, 4));
    let stored = sqlx::query_as::<_, (Uuid, String, String, Option<Uuid>)>(
        "SELECT application_id,name,script_type,current_version_id FROM maa_scripts WHERE id=$1",
    )
    .bind(existing.id)
    .fetch_one(&mut *check)
    .await
    .unwrap();
    assert_eq!(
        stored,
        (
            app,
            "Duplicate".to_owned(),
            "module_process".to_owned(),
            Some(version)
        )
    );
    check.commit().await.unwrap();

    let first = start(&pool, &confirmed).await.unwrap();
    assert_eq!(first.row_version, 1);
    assert!(!first.replayed);
    assert!(matches!(
        start(&pool, &confirmed).await,
        Err(Error::Detailed {
            code: "archive_import_in_progress",
            ..
        })
    ));
    sqlx::query("UPDATE maa_import_batches SET created_at=now()-interval '31 minutes' WHERE id=$1")
        .bind(first.id)
        .execute(&pool)
        .await
        .unwrap();
    let retry = start(&pool, &confirmed).await.unwrap();
    assert_eq!(retry.id, first.id);
    assert_eq!(retry.row_version, 3);
    assert!(!retry.replayed);
    assert!(matches!(
        imports::cancel(&pool, first.id, 1).await,
        Err(Error::Domain {
            code: "import_not_cancellable",
            ..
        })
    ));

    let mut completed = pool.begin().await.unwrap();
    sqlx::query("INSERT INTO maa_import_items(id,batch_id,archive_ordinal,script_name,script_id,script_version_id,status,created_at)
        VALUES (gen_random_uuid(),$1,1,'Duplicate',$2,$3,'imported',now())").bind(first.id).bind(script).bind(version).execute(&mut *completed).await.unwrap();
    sqlx::query("UPDATE maa_import_batches SET status='completed',completed_at=now(),row_version=4 WHERE id=$1 AND row_version=3")
        .bind(first.id).execute(&mut *completed).await.unwrap();
    completed.commit().await.unwrap();
    let replay = start(&pool, &confirmed).await.unwrap();
    assert!(replay.replayed);
    assert_eq!((replay.id, replay.row_version), (first.id, 4));
}
