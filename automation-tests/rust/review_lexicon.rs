use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::{Lexicon, Normalizer};

#[tokio::test]
async fn lexicon_fetch_pins_the_revision_and_rejects_redirects_and_oversized_documents() {
    use super::{SOURCE_PATH, download, download_client, fetch};
    use axum::{Router, response::Redirect, routing::get};
    let commit = "a".repeat(40);
    let raw = r#"{"words":["fixture"]}"#;
    let metadata = json!({"sha":commit}).to_string();
    let app = Router::new()
        .route(
            "/commits/main",
            get(move || std::future::ready(metadata.clone())),
        )
        .route(
            &format!("/{commit}/LICENSE"),
            get(|| async { "MIT License fixture" }),
        )
        .route(
            &format!("/{commit}/{SOURCE_PATH}"),
            get(move || async move { raw }),
        )
        .route("/large", get(|| async { "x".repeat(128) }))
        .route("/bad-commit", get(|| async { r#"{"sha":"../../wrong"}"# }))
        .route(
            "/redirect",
            get(|| async { Redirect::temporary("/commits/main") }),
        );
    let socket = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let base = format!("http://{}", socket.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
    let client = download_client().unwrap();
    let candidate = fetch(&client, &format!("{base}/commits/main"), &base)
        .await
        .unwrap();
    assert_eq!(candidate.commit, commit);
    assert_eq!(candidate.raw, raw);
    assert_eq!(
        candidate.hash,
        format!("{:x}", Sha256::digest(raw.as_bytes()))
    );
    assert!(
        fetch(&client, &format!("{base}/redirect"), &base)
            .await
            .is_err()
    );
    assert!(
        fetch(&client, &format!("{base}/bad-commit"), &base)
            .await
            .is_err()
    );
    assert!(
        download(&client, &format!("{base}/large"), 127)
            .await
            .is_err()
    );
    server.abort();
}

#[tokio::test]
#[ignore = "requires the isolated Alembic-migrated al1s_execution_test PostgreSQL database"]
async fn lexicon_activation_keeps_valid_versions_and_rejects_changed_hashes() {
    use super::{Candidate, Engine, REVISION, Service};
    use sqlx::Row;
    use tokio::sync::Mutex;
    use uuid::Uuid;
    let pool = crate::maa_catalog::isolated_catalog_pool().await;
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let paths=Command::new(python).args(["-I","-B","-X","utf8","-c",
        "import json,os,opencc,pathlib; b=pathlib.Path(opencc.__file__).parent/'clib'; print(json.dumps([str(b/'bin'/('opencc.exe' if os.name=='nt' else 'opencc')),str(b/'share'/'opencc'/'t2s.json')]))"])
        .output().unwrap();
    assert!(
        paths.status.success(),
        "{}",
        String::from_utf8_lossy(&paths.stderr)
    );
    let [program, config]: [PathBuf; 2] = serde_json::from_slice(&paths.stdout).unwrap();
    let service = Service(Mutex::new(Engine {
        normalizer: Normalizer { program, config },
        cache: None,
    }));
    let make = |commit: String, raw: &str, license: &str| Candidate {
        commit,
        hash: format!("{:x}", Sha256::digest(raw.as_bytes())),
        raw: raw.to_owned(),
        license: license.to_owned(),
    };
    let first = make(
        format!("{}00000000", Uuid::new_v4().simple()),
        r#"{"words":["臺灣","台湾","市場"]}"#,
        "MIT License",
    );
    let second = make(
        format!("{}00000000", Uuid::new_v4().simple()),
        r#"{"words":["新版本"]}"#,
        "MIT License",
    );
    let saved =
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM information_lexicon_versions WHERE active")
            .fetch_optional(&pool)
            .await
            .unwrap();

    let now = service
        .validate_and_activate(
            &pool,
            make(first.commit.clone(), &first.raw, &first.license),
        )
        .await
        .unwrap();
    assert!(now);
    let current = service.current(&pool).await.unwrap();
    assert_eq!(current["word_count"], 2);
    assert_eq!(current["commit"], first.commit);
    assert_eq!(current["normalization_version"], REVISION);
    assert!(current["updated_at"].is_string());
    let actual = service.classify(&pool, "臺灣市場").await.unwrap();
    assert_eq!(actual.matches, ["台湾", "市场"]);
    assert_eq!(actual.commit, first.commit);
    assert!(
        !service
            .validate_and_activate(
                &pool,
                make(first.commit.clone(), &first.raw, &first.license)
            )
            .await
            .unwrap()
    );
    assert!(
        service
            .validate_and_activate(
                &pool,
                make(
                    first.commit.clone(),
                    r#"{"words":["replacement"]}"#,
                    "MIT License"
                )
            )
            .await
            .is_err()
    );
    assert!(
        service
            .validate_and_activate(
                &pool,
                make(second.commit.clone(), &second.raw, "different license")
            )
            .await
            .is_err()
    );
    assert_eq!(service.current(&pool).await.unwrap(), current);
    assert!(
        service
            .validate_and_activate(
                &pool,
                make(second.commit.clone(), &second.raw, &second.license)
            )
            .await
            .unwrap()
    );
    let replacement = service.current(&pool).await.unwrap();
    assert_eq!(replacement["commit"], second.commit);
    assert_eq!(replacement["word_count"], 1);
    assert!(
        service
            .validate_and_activate(
                &pool,
                make(first.commit.clone(), &first.raw, &first.license)
            )
            .await
            .unwrap()
    );
    assert_eq!(service.current(&pool).await.unwrap(), current);
    let count =
        sqlx::query("SELECT count(*) AS count FROM information_lexicon_versions WHERE active")
            .fetch_one(&pool)
            .await
            .unwrap()
            .try_get::<i64, _>("count")
            .unwrap();
    assert_eq!(count, 1);
    let mut tx = pool.begin().await.unwrap();
    sqlx::query(r#"DELETE FROM information_lexicon_versions WHERE "commit"=ANY($1)"#)
        .bind(&[first.commit, second.commit])
        .execute(&mut *tx)
        .await
        .unwrap();
    if let Some(saved) = saved {
        sqlx::query("UPDATE information_lexicon_versions SET active=true WHERE id=$1")
            .bind(saved)
            .execute(&mut *tx)
            .await
            .unwrap();
    }
    tx.commit().await.unwrap();
}

#[tokio::test]
async fn exact_opencc_unicode_pipeline_and_keyword_matches_follow_the_python_baseline() {
    let messages = [
        "臺灣訓練 軟體",
        "Ｓtraße／İ/ﬃ",
        "乙\r\n甲\n繁體字",
        "包 肯定",
        "說：市場",
        "ＡＢＣ",
    ];
    let raw = json!({"words":["ＡＢＣ","乙","  臺灣  ","市場","繁體","ＡＢＣ","straße","甲"]})
        .to_string();
    let key = "b".repeat(40);
    let input = json!({"messages":messages,"raw":raw,"commit":key.clone()});
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let backend = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let program = concat!(
        "import json,sys,pathlib,opencc,os\n",
        "sys.path.insert(0,sys.argv[1])\n",
        "from al1s.notifications.lexicon import TextNormalizer,parse_lexicon\n",
        "base=pathlib.Path(opencc.__file__).parent/'clib'; d=json.load(sys.stdin); n=TextNormalizer()\n",
        "lex=parse_lexicon(d['raw'].encode(),d['commit'],'MIT License',n)\n",
        "print(json.dumps([str(base/'bin'/('opencc.exe' if os.name=='nt' else 'opencc')),",
        "str(base/'share'/'opencc'/'t2s.json'),[n.normalize(s) for s in d['messages']],",
        "[lex.match(s,n) for s in d['messages']]]))",
    );
    let mut child = Command::new(python)
        .args(["-I", "-B", "-X", "utf8", "-c", program])
        .arg(backend)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected: Value = serde_json::from_slice(&output.stdout).unwrap();
    let normalizer = Normalizer {
        program: PathBuf::from(expected[0].as_str().unwrap()),
        config: PathBuf::from(expected[1].as_str().unwrap()),
    };
    let normalized = normalizer.normalize(&messages).await.unwrap();
    assert_eq!(json!(normalized), expected[2]);
    let hash = format!("{:x}", Sha256::digest(raw.as_bytes()));
    let lexicon = Lexicon::parse(&normalizer, key.clone(), hash, &raw, "MIT License")
        .await
        .unwrap();
    assert_eq!(
        json!(
            normalized
                .iter()
                .map(|value| lexicon.matches(value))
                .collect::<Vec<_>>()
        ),
        expected[3]
    );
    assert!(
        Lexicon::parse(&normalizer, key, "0".repeat(64), &raw, "MIT License")
            .await
            .is_err()
    );
    assert!(normalizer.normalize(&["繁體\0市場"]).await.is_err());
}
