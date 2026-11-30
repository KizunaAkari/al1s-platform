use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use uuid::Uuid;

use super::{Session, SessionConfig, digest};

#[test]
fn terminal_session_password_matches_python_without_persisting_the_password() {
    let terminal = Uuid::from_u128(2);
    let session = Session {
        id: Uuid::from_u128(1),
        client: "fixture-terminal".to_owned(),
        user: "fixture-user".to_owned(),
        role: "fixture-role".to_owned(),
        topic: format!("al1s/v1/terminals/{terminal}/hints"),
        digest: String::new(),
        status: "pending".to_owned(),
        version: 1,
        issued: "2026-12-01T01:02:03.123456Z".parse().unwrap(),
        expires: "2026-12-01T02:02:03.123456Z".parse().unwrap(),
    };
    let key = "mqtt-fixture-key-with-more-than-32-bytes";
    let input = json!({"key":key,"session_id":session.id,"terminal_id":terminal,"client_id":session.client,
        "username":session.user,"role_name":session.role,"topic":session.topic,
        "issued_at":session.issued,"expires_at":session.expires});
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let backend = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let snippet = concat!(
        "import json,sys\n",
        "from datetime import datetime\n",
        "from types import SimpleNamespace\n",
        "sys.path.insert(0,sys.argv[1])\n",
        "from al1s.execution.mqtt_sessions import MqttSessionPasswordSigner\n",
        "d=json.load(sys.stdin); s=MqttSessionPasswordSigner(d.pop('key'))\n",
        "d['issued_at']=datetime.fromisoformat(d['issued_at']); d['expires_at']=datetime.fromisoformat(d['expires_at'])\n",
        "p=s.password(SimpleNamespace(**d)); print(json.dumps([p,s.digest(p)]))",
    );
    let mut child = Command::new(python)
        .args(["-I", "-B", "-X", "utf8", "-c", snippet])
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
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let expected: Value = serde_json::from_slice(&result.stdout).unwrap();
    let config = SessionConfig::new(
        " mqtt.example ".to_owned(),
        8883,
        true,
        key.to_owned(),
        3600,
    )
    .unwrap();
    let password = config.password(terminal, &session);
    assert_eq!(password.len(), 43);
    assert_eq!(json!([password, digest(&password)]), expected);
    assert_ne!(password, digest(&password));
    assert_eq!(config.host, "mqtt.example");
}
