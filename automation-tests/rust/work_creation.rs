use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use super::*;

#[test]
fn timestamps_for_timed_requests_reject_dst_gaps_and_folds() {
    for day in ["2026-03-08", "2026-11-01"] {
        let time = if day.ends_with("08") {
            "02:30"
        } else {
            "01:30"
        };
        let timed: Timed =
            serde_json::from_value(json!({"timezone":"America/New_York","start_date":day,
            "end_date":day,"daily_times":[time]}))
            .unwrap();
        assert!(matches!(
            timed.instants("count"),
            Err(Error::Invalid("ambiguous_timed_local_time", _))
        ));
    }
    let timed: Timed = serde_json::from_value(
        json!({"timezone":"America/New_York","start_date":"2026-03-07",
        "end_date":"2026-03-09","daily_times":["03:30","03:30:00"]}),
    )
    .unwrap();
    let timestamps = timed.instants("count").unwrap();
    assert_eq!(timestamps.len(), 3);
    assert_eq!(timestamps[0].to_rfc3339(), "2026-03-07T08:30:00+00:00");
    assert_eq!(timestamps[1].to_rfc3339(), "2026-03-08T07:30:00+00:00");
}

#[test]
fn hashes_match_persisted_python_requests_with_default_and_explicit_times() {
    let cases = [
        json!({"idempotency_key":" whitespace ","name":"测试 task","task_type":"single","source_module":"maa",
            "logical_content_id":"script:00000000-0000-0000-0000-000000000001"}),
        json!({"idempotency_key":"timed","name":"任务","task_type":"timed","source_module":"maa",
            "logical_content_id":"script:00000000-0000-0000-0000-000000000001",
            "parameters":{"test":["中文",0.0000005,-0.0,1,1.0]},
            "timed":{"timezone":"Asia/Shanghai","start_date":"2027-01-01","end_date":"2027-02-02",
                "daily_times":["08:30:00.200000","15:17","15:17"]}}),
        json!({"idempotency_key":"timed-aware","name":"timed","task_type":"timed","source_module":"maa",
            "logical_content_id":"script:00000000-0000-0000-0000-000000000001",
            "timed":{"timezone":"UTC","start_date":"2027-01-01","end_date":"2027-02-02",
                "daily_times":["05:00+0800",3600,"08:30:00Z"]}}),
    ];
    let expected: Vec<_> = cases
        .iter()
        .map(|input| {
            let model = serde_json::from_value::<CreateTask>(input.clone()).unwrap();
            assert!(model.shape_valid());
            model.request_hash()
        })
        .collect();
    let python = std::env::var_os("AL1S_REFERENCE_PYTHON").unwrap_or_else(|| "python".into());
    let mut child = Command::new(python)
        .current_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join("../.."))
        .args([
            "-c",
            r#"
import json, sys
from al1s.api.tasks import CreateTaskRequest
from al1s.execution.scheduling_helpers import _request_hash
from al1s.execution.scheduling_types import CreateTaskCommand, LoopScheduleSpec, TimedScheduleSpec
for item in json.loads(sys.stdin.buffer.read()):
    fields = CreateTaskRequest.model_validate(item).model_dump()
    if fields["loop"] is not None:
        fields["loop"] = LoopScheduleSpec(**fields["loop"])
    if fields["timed"] is not None:
        fields["timed"]["daily_times"] = tuple(fields["timed"]["daily_times"])
        fields["timed"] = TimedScheduleSpec(**fields["timed"])
    print(_request_hash(CreateTaskCommand(**fields)))
"#,
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(&serde_json::to_vec(&cases).unwrap())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert_eq!(
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .collect::<Vec<_>>(),
        expected
    );
}
