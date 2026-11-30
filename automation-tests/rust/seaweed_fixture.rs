use std::time::Duration;

use url::Url;

use crate::storage::Storage;

pub(crate) async fn seaweed_fixture(purpose: &str) -> Option<Storage> {
    let endpoint = match std::env::var("AL1S_TEST_SEAWEED_ENDPOINT") {
        Ok(endpoint) => endpoint,
        Err(std::env::VarError::NotPresent) => return None,
        Err(error) => panic!("invalid test endpoint: {error}"),
    };
    let parsed = Url::parse(&endpoint).unwrap();
    assert_eq!(parsed.scheme(), "http");
    assert_eq!(parsed.host_str(), Some("127.0.0.1"));
    assert!(
        parsed.port().is_some(),
        "requires an isolated published port"
    );
    let prefix = std::env::var("AL1S_TEST_SEAWEED_BUCKET_PREFIX").unwrap();
    assert!(prefix.starts_with("al1s-s3-test-"));
    let storage = Storage::new(
        &endpoint,
        format!("{prefix}-{purpose}"),
        std::env::var("AL1S_TEST_SEAWEED_ACCESS").unwrap(),
        std::env::var("AL1S_TEST_SEAWEED_SECRET").unwrap(),
        Duration::from_secs(6),
    )
    .unwrap();
    storage.ensure_bucket().await.unwrap();
    storage.ensure_bucket().await.unwrap();
    Some(storage)
}
