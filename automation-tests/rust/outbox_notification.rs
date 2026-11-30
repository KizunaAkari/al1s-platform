use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use serde_json::{Value, json};
use uuid::Uuid;

use super::{Event, project};

#[test]
fn outbox_projects_the_same_notifications_before_broker_publication() {
    let terminal = Uuid::from_u128(10);
    let parameters = [
        ("terminal", "terminal.offline.v1", json!({}), 1),
        (
            "terminal",
            "terminal.storage_low.v1",
            json!({"available_bytes":700,"total_bytes":4500}),
            1,
        ),
        (
            "terminal",
            "terminal.maintenance_failed.v1",
            json!({"reason":"不可访问"}),
            1,
        ),
        (
            "maa_import_batch",
            "maa.archive-import.failed.v1",
            json!({}),
            1,
        ),
        (
            "maa_import_batch",
            "maa.archive-import.failed.v1",
            json!({"error_code":"archive_import_cancelled"}),
            1,
        ),
        (
            "execution",
            "execution.conditional_skip.v1",
            json!({"mode":"numeric","operator":"gt","value":1.25,
         "module_number":2,"step_number":4,"target_step_number":7,"terminal_id":terminal,"private_details":"never projected"}),
            1,
        ),
        (
            "execution",
            "execution.ended.v1",
            json!({"result_kind":"success"}),
            1,
        ),
        (
            "execution",
            "execution.retry_queued.v1",
            json!({"result_kind":"failure","task_id":Uuid::from_u128(11)}),
            1,
        ),
        ("terminal", "terminal.offline.v1", json!({}), 2),
    ];
    let events: Vec<_> = parameters
        .into_iter()
        .enumerate()
        .map(|(i, (aggregate, kind, payload, version))| Event {
            id: Uuid::from_u128(i as u128 + 20),
            kind: kind.to_owned(),
            version,
            aggregate_type: aggregate.to_owned(),
            aggregate_id: Uuid::from_u128(i as u128 + 40),
            correlation: Uuid::from_u128(1),
            occurred_at: "2026-12-01T00:00:00.123456Z".parse().unwrap(),
            payload,
            row_version: 2,
        })
        .collect();
    let input: Vec<_> = events
        .iter()
        .map(|e| {
            json!({"event_id":e.id,"event_type":e.kind,
        "schema_version":e.version,"aggregate_type":e.aggregate_type,"aggregate_id":e.aggregate_id,
        "correlation_id":e.correlation,"occurred_at":e.occurred_at,"payload":e.payload})
        })
        .collect();
    let snippet = concat!(
        "import json,sys\n",
        "from types import SimpleNamespace\n",
        "sys.path.insert(0,sys.argv[1])\n",
        "from al1s.notifications.event_publisher import NotificationEventPublisher\n",
        "out=[]\n",
        "for e in json.load(sys.stdin):\n",
        "    captured=[]; order=[]\n",
        "    def notice(**item):\n",
        "        captured.append([item['notification_kind'],item['payload']]); order.append('notice')\n",
        "    def published(item): order.append('publish')\n",
        "    NotificationEventPublisher(SimpleNamespace(publish=published),SimpleNamespace(materialize_intent=notice)).publish(SimpleNamespace(**e))\n",
        "    assert order == (['notice','publish'] if captured else ['publish'])\n",
        "    out.append(captured[0] if captured else None)\n",
        "print(json.dumps(out))",
    );
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let backend = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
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
        .write_all(json!(input).to_string().as_bytes())
        .unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(
        result.status.success(),
        "{}",
        String::from_utf8_lossy(&result.stderr)
    );
    let expected: Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(
        json!(events.iter().map(project).collect::<Vec<_>>()),
        expected
    );

    let mut hint = events.into_iter().next().unwrap();
    hint.kind = "task_package.available.v1".to_owned();
    hint.payload = json!({"terminal_id":terminal,"package_id":Uuid::from_u128(12)});
    assert_eq!(
        hint.hint(),
        Some(format!("al1s/v1/terminals/{terminal}/hints"))
    );
    let wire: Value = serde_json::from_str(&hint.body()).unwrap();
    assert_eq!(wire["occurred_at"], "2026-12-01T00:00:00.123456+00:00");
    assert_eq!(wire["event_id"], json!(hint.id));
    assert!(wire.get("aggregate_type").is_none());
}
