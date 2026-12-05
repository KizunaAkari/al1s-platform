import asyncio
import base64
import hashlib
import json
from io import BytesIO
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, Mock
from uuid import uuid4

import pytest
from PIL import Image

from al1s.adapters.postgres.bot_drawing_models import BotDrawingGroupModeRow, BotDrawingPresetRow, BotDrawingTaskRow
from al1s.adapters.postgres.bot_drawing_repository import BotDrawingRepository, _preview_visible
from al1s.bot_drawing.moderation import AuditDecision, MODEL_REVISION, POLICY_VERSION
from al1s.bot_drawing.runner import DrawingTaskRunner


def digest(body):
    return hashlib.sha256(body).hexdigest()


def runner_fixture(mode):
    repo = MagicMock()
    for method in (repo.set_stage, repo.record_input_audit, repo.record_audit, repo.reserve_output,
                   repo.transition, repo.set_result_ready, repo.mark_cleanup):
        method.side_effect = lambda *args, expected_version, **kwargs: expected_version + 1
    media = SimpleNamespace(read=Mock(return_value=b"reference"),
        put=Mock(side_effect=lambda task, kind, body: (f"al1s-drawing/{task}/{kind}.png", digest(body))))
    auditor = SimpleNamespace(audit=AsyncMock(side_effect=lambda body: AuditDecision("allow", digest(body))))
    runner = DrawingTaskRunner(repo, None, media, auditor, None, None)
    runner._mode = AsyncMock(return_value=mode)
    return runner, repo, auditor


def reference_task():
    return {"id": uuid4(), "operation": "draw", "audit_mode": "r18", "input_reference": "reference.png",
            "input_sha256": digest(b"reference"), "input_audit_status": "pending", "row_version": 1}


def test_r18_reference_skips_and_reuses_the_result():
    runner, repo, auditor = runner_fixture("r18")
    first = asyncio.run(runner._audit_reference(reference_task()))
    second = asyncio.run(runner._audit_reference(first))
    assert second["input_audit_status"] == "not_required"
    assert second["input_audit_sha256"] == digest(b"reference")
    assert second["input_audit_model_revision"] is second["input_audit_policy_version"] is None
    auditor.audit.assert_not_awaited()
    runner.media.read.assert_called_once()
    repo.record_input_audit.assert_called_once()
    repo.set_stage.assert_not_called()


def test_reference_switching_to_green_is_actually_audited():
    runner, repo, auditor = runner_fixture("r18")
    runner._mode.side_effect = ["r18", "green"]
    result = asyncio.run(runner._audit_reference(reference_task()))
    assert result["input_audit_status"] == "allow"
    assert [c.kwargs["decision"].status for c in repo.record_input_audit.call_args_list] == ["not_required", "allow"]
    auditor.audit.assert_awaited_once_with(b"reference")
    repo.set_stage.assert_called_once()


@pytest.mark.parametrize("modes,kind", [(["r18", "green", "green"], "failure_notice"),
                                       (["green", "r18"], "image")])
def test_output_mode_change_during_audit_uses_current_mode(modes, kind):
    runner, repo, auditor = runner_fixture("r18")
    runner._mode.side_effect = modes
    auditor.audit.side_effect = lambda body: AuditDecision("block", digest(body))
    _, actual = asyncio.run(runner._audit_output({"id": uuid4()}, b"output", 1))
    assert actual == kind
    assert repo.record_audit.call_args.kwargs["decision"].status == "block"
    auditor.audit.assert_awaited_once_with(b"output")


@pytest.mark.parametrize("mode,expected,calls", [("r18", "not_required", 0), ("green", "allow", 2)])
def test_local_intermediate_and_output_follow_mode(mode, expected, calls):
    runner, repo, auditor = runner_fixture(mode)
    task = {"id": uuid4(), "operation": "draw", "generation_status": "running", "row_version": 1,
            "origin": "qq", "capture_intermediate": True, "prompt_id": uuid4(), "service_id": uuid4(),
            "execution_hash": "e" * 64}
    repo.task_for_worker.return_value = task
    client = SimpleNamespace(download=AsyncMock(return_value=b"output"),
                             download_intermediate=AsyncMock(return_value=b"intermediate"))
    runner._release = AsyncMock(side_effect=lambda task, client, version, **kw: (version, True))
    asyncio.run(runner.complete(task["id"], {"status": "completed"}, client, output_node="1"))
    assert auditor.audit.await_count == calls
    transition = repo.transition.call_args.kwargs
    assert transition["intermediate_audit_status"] == expected
    assert transition["intermediate_audit_sha256"] == digest(b"intermediate")
    decision = repo.record_audit.call_args.kwargs["decision"]
    assert decision.status == expected and decision.image_sha256 == digest(b"output")
    assert repo.set_result_ready.call_args.kwargs["reply_kind"] == "image"
    assert repo.set_stage.called is (mode == "green")


@pytest.mark.parametrize("mode,expected,calls", [("r18", "not_required", 0), ("green", "allow", 1)])
def test_online_result_follows_local_mode_without_calling_a_real_provider(monkeypatch, mode, expected, calls):
    runner, repo, auditor = runner_fixture(mode)
    task = {"id": uuid4(), "service_id": uuid4(), "preset_id": uuid4(), "preset_revision": 1,
            "operation": "draw", "prompt_status": "ready", "row_version": 1, "positive": "a blue umbrella",
            "negative": "", "wish_text": None, "input_reference": None}
    repo.task_for_worker.return_value = task
    repo.online_task_allowed.return_value = repo.online_state.return_value = True
    repo.online_credentials.return_value = ({"network_mode": "direct", "model_id": "fixture",
        "size": "auto", "quality": "auto", "base_url": "https://example.invalid/v1"}, "fixture")
    runner._audit_reference = AsyncMock(return_value=task)
    image = BytesIO()
    Image.new("RGB", (4, 4), "white").save(image, format="PNG")
    payload = json.dumps({"data": [{"b64_json": base64.b64encode(image.getvalue()).decode()}]}).encode()

    async def chunks():
        yield payload

    response = SimpleNamespace(is_success=True, aiter_bytes=chunks, raise_for_status=Mock())
    stream = MagicMock()
    stream.__aenter__ = AsyncMock(return_value=response)
    stream.__aexit__ = AsyncMock(return_value=False)
    client = MagicMock()
    client.stream.return_value = stream
    client.__aenter__ = AsyncMock(return_value=client)
    client.__aexit__ = AsyncMock(return_value=False)
    monkeypatch.setattr("al1s.bot_drawing.runner.httpx.AsyncClient", lambda **kwargs: client)
    asyncio.run(runner._execute_online(task["id"]))
    repo.fail_online.assert_not_called()
    assert auditor.audit.await_count == calls
    assert repo.record_audit.call_args.kwargs["decision"].status == expected
    assert repo.set_result_ready.call_args.kwargs["reply_kind"] == "image"


def test_skipped_records_are_honest_and_intermediate_is_saved():
    sessions = MagicMock()
    repo = BotDrawingRepository(sessions)
    session = sessions.begin.return_value.__enter__.return_value
    identity, output, intermediate = uuid4(), b"output", b"intermediate"
    task = SimpleNamespace(id=identity, row_version=1, operation="draw", generation_status="running", processing_stage="waiting_native",
        input_sha256=digest(b"reference"), output_sha256=digest(output), output_bytes=len(output), output_reference=None,
        capture_intermediate=True, intermediate_sha256=digest(intermediate), intermediate_bytes=len(intermediate))
    session.get.return_value = task
    assert repo.record_input_audit(identity, expected_version=1,
        decision=AuditDecision("not_required", task.input_sha256, None, None)) == 2
    assert repo.record_audit(identity, expected_version=2,
        decision=AuditDecision("not_required", task.output_sha256, None, None)) == 3
    assert task.input_audit_status == task.audit_status == "not_required"
    assert task.audit_model_revision is task.audit_policy_version is None
    with pytest.raises(ValueError, match="drawing_audit_invalid"):
        repo.record_audit(identity, expected_version=3, decision=AuditDecision("not_required", task.output_sha256))
    assert repo.transition(identity, "running", "succeeded", expected_version=3,
        output_reference=f"al1s-drawing/{identity}/output.png", output_sha256=digest(output), output_bytes=len(output),
        intermediate_reference=f"al1s-drawing/{identity}/intermediate.png", intermediate_audit_status="not_required",
        intermediate_audit_sha256=digest(intermediate), intermediate_audit_model_revision=None,
        intermediate_audit_policy_version=None) == 4
    assert task.intermediate_audit_status == "not_required"


def test_green_delivery_and_visibility_reject_skipped_audit():
    sessions = MagicMock()
    repo = BotDrawingRepository(sessions)
    repo.lock = Mock()
    repo._allowed = Mock()
    session = sessions.begin.return_value.__enter__.return_value
    service, identity, preset = uuid4(), uuid4(), uuid4()
    checksum = digest(b"output")
    task = SimpleNamespace(id=identity, service_id=service, origin="qq", deletion_state="visible",
        send_status="sending", result_transport_started=False, source_message_id="1", scope_kind="qq_group",
        target_id="2", sender_id="3", reply_kind="image", cancel_requested=False, preset_id=preset,
        endpoint_key="comfy-local-8188", generation_status="succeeded", output_sha256=checksum,
        audit_status="not_required", audit_sha256=checksum, audit_model_revision=None, audit_policy_version=None,
        row_version=1)
    group = SimpleNamespace(mode="green")
    session.get.side_effect = lambda model, key, **kwargs: {
        BotDrawingTaskRow: task, BotDrawingGroupModeRow: group,
        BotDrawingPresetRow: SimpleNamespace(service_id=service, enabled=True)}[model]
    assert not repo.mark_transport_started(identity, "result", checksum)
    assert not _preview_visible("qq", "image.png", None, "green", "not_required", checksum, checksum, None, None)
    group.mode = "r18"
    assert repo.mark_transport_started(identity, "result", checksum)
    assert _preview_visible("qq", "image.png", None, "r18", "not_required", checksum, checksum, None, None)
    task.result_transport_started = False
    task.audit_status, task.audit_model_revision, task.audit_policy_version = "allow", MODEL_REVISION, POLICY_VERSION
    group.mode = "green"
    assert repo.mark_transport_started(identity, "result", checksum)
