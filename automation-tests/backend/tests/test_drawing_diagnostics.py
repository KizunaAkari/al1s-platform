import asyncio
import json
import logging
import socket
import time
from datetime import UTC, datetime, timedelta
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock
from uuid import uuid4
from urllib.error import HTTPError, URLError

import httpx
import pytest

from al1s.bot_ai.contracts import AiEnvelope
from al1s.bot_ai.drawing_inference import DrawingInputError, decode_wish
from al1s.bot_ai.model_provider import ModelProvider
from al1s.bot_ai.sender import AiSender
from al1s.bot_drawing.comfy import DrawingComfyClient
from al1s.bot_drawing.contracts import PromptIntent
from al1s.bot_drawing.prompt_model import DrawingPromptModel, _prompt_event
from al1s.bot_drawing.runner import DrawingTaskRunner
from al1s.bot_drawing.workflow import _hash
from al1s.infrastructure.direct_http import DirectHttpError, post_json_direct
from al1s.meme_workshop.contracts import CommandSource
from al1s.meme_workshop.onebot import OneBotClient


def records(caplog):
    result = []
    for item in caplog.records:
        try:
            value = json.loads(item.getMessage())
        except ValueError:
            continue
        if isinstance(value, dict):
            result.append(value)
    return result


@pytest.mark.parametrize(("raw", "reason"), [
    ("secret-prompt-not-json", "invalid_json"),
    ('{"positive":"ok","negative":"","extra":1}', "field_mismatch"),
    ('{"positive":"","negative":""}', "positive_empty"),
    ('{"positive":"ok","negative":1}', "field_type"),
    ('{"positive":"<lora:secret:1>","negative":""}', "lora_in_response"),
])
def test_invalid_prompt_reason_preserves_public_error(raw, reason):
    with pytest.raises(DrawingInputError, match="^drawing_wish_invalid$") as error:
        decode_wish(raw)
    assert error.value.reason == reason


def test_prompt_diagnostics_keep_key_fields_within_retained_log_limit(caplog):
    task_id, profile_id = uuid4(), uuid4()
    _prompt_event(task_id, "refine", "drawing_prompt_api_failed", warning=True, profile_id=str(profile_id),
                  model_hash="0123456789ab", network="proxy", queue_wait_ms=25000,
                  phase="http11.receive_response_headers.started", attempts=3, http_status=503,
                  status_history=[503, 503, 503], server_hint="cloudflare", request_id_present=True,
                  finish_reason="content_filter", refusal_present=True, content_present=False,
                  reason="response_transport_failure", exception_chain=["APIConnectionError", "ConnectError", "ProxyError"],
                  elapsed_ms=30000)
    event = records(caplog)[-1]
    assert len(json.dumps(event, sort_keys=True, separators=(",", ":"))) <= 480
    assert event["task_id"] == str(task_id) and event["stage"] == "refine"
    assert event["reason"] == "response_transport_failure" and event["http_status"] == 503


class FakeClient:
    def __init__(self):
        self._client = SimpleNamespace(event_hooks={"request": [], "response": []})

    async def aclose(self):
        pass


def prompt_model(response):
    repo = Mock()
    repo.prompt_credentials.return_value = (SimpleNamespace(adapter_kind="test", model_id="model-1", network_mode="proxy"),
                                            "secret-api-key")
    client = FakeClient()

    class Provider:
        async def generate(self, *_args, **_kwargs):
            request = SimpleNamespace(extensions={})
            for hook in client._client.event_hooks["request"]:
                await hook(request)
            trace = request.extensions["trace"]
            await trace("connection.connect_tcp.complete", {})
            await trace("http11.receive_response_headers.started", {})
            if isinstance(response, Exception):
                raise response
            return response

    return DrawingPromptModel(repo, client_factory=lambda *_: client, provider_factory=lambda *_: Provider())


def test_prompt_timeout_logs_phase_without_user_content(caplog):
    caplog.set_level(logging.INFO)
    model = prompt_model(TimeoutError("secret-exception"))
    task_id = uuid4()
    with pytest.raises(ValueError, match="drawing_llm_timeout"):
        asyncio.run(model.expand_drawing("svc", "profile", 1, "secret-prompt", PromptIntent(mode="wish"),
                                       workflow_name="workflow", aliases=[], task_id=task_id, stage="edit"))
    event = next(x for x in records(caplog) if x.get("event") == "drawing_prompt_api_timeout")
    assert event["task_id"] == str(task_id) and event["stage"] == "edit"
    assert event["network"] == "proxy" and event["phase"] == "http11.receive_response_headers.started"
    assert event["attempts"] == 1 and event["reason"] == "overall_deadline"
    assert "secret" not in caplog.text


def test_invalid_model_response_logs_reason_not_content(caplog):
    caplog.set_level(logging.INFO)
    model = prompt_model({"text": "secret-prompt-not-json", "tool_calls": []})
    with pytest.raises(ValueError, match="drawing_wish_invalid"):
        asyncio.run(model.expand_drawing("svc", "profile", 1, "secret-prompt", PromptIntent(mode="wish"),
                                       workflow_name="workflow", aliases=[], task_id=uuid4(), stage="refine"))
    event = next(x for x in records(caplog) if x.get("event") == "drawing_prompt_response_invalid")
    assert event["reason"] == "invalid_json" and event["stage"] == "refine"
    assert "secret" not in caplog.text


def test_api_http_failure_records_status_not_body(caplog):
    caplog.set_level(logging.INFO)
    client = FakeClient()

    class ApiError(Exception):
        status_code = 503

    class Provider:
        async def generate(self, *_args, **_kwargs):
            request = SimpleNamespace(extensions={})
            for hook in client._client.event_hooks["request"]:
                await hook(request)
            response = SimpleNamespace(status_code=503, headers={"server": "cloudflare", "x-request-id": "secret-id"})
            for hook in client._client.event_hooks["response"]:
                await hook(response)
            raise ApiError("secret-response")

    repo = Mock()
    repo.prompt_credentials.return_value = (SimpleNamespace(adapter_kind="test", model_id="model-1", network_mode="proxy"),
                                            "secret-api-key")
    model = DrawingPromptModel(repo, client_factory=lambda *_: client, provider_factory=lambda *_: Provider())
    with pytest.raises(ValueError, match="drawing_llm_provider_error"):
        asyncio.run(model.expand_drawing("svc", "profile", 1, "secret-prompt", PromptIntent(mode="wish"),
                                       workflow_name="workflow", aliases=[], task_id=uuid4()))
    event = next(x for x in records(caplog) if x.get("event") == "drawing_prompt_api_failed")
    assert event["reason"] == "http_response" and event["http_status"] == 503
    assert event["server_hint"] == "cloudflare" and event["request_id_present"] is True
    assert "secret" not in caplog.text


def test_provider_refusal_metadata_does_not_record_refusal_text(caplog):
    caplog.set_level(logging.INFO)
    response = {"choices": [{"finish_reason": "content_filter", "message": {
        "content": None, "refusal": "secret-refusal"}}]}
    client = SimpleNamespace(chat=SimpleNamespace(completions=SimpleNamespace(create=AsyncMock(return_value=response))),
                             aclose=AsyncMock())
    repo = Mock()
    repo.prompt_credentials.return_value = (SimpleNamespace(adapter_kind="openai_chat_completion", model_id="model-1",
                                                             network_mode="direct"), "secret-api-key")
    model = DrawingPromptModel(repo, client_factory=lambda *_: client, provider_factory=ModelProvider)
    with pytest.raises(ValueError, match="drawing_wish_invalid"):
        asyncio.run(model.expand_drawing("svc", "profile", 1, "secret-prompt", PromptIntent(mode="wish"),
                                       workflow_name="workflow", aliases=[], task_id=uuid4()))
    event = next(x for x in records(caplog) if x.get("event") == "drawing_prompt_api_completed")
    assert event["finish_reason"] == "content_filter" and event["refusal_present"] is True
    assert event["content_present"] is False and "secret" not in caplog.text


@pytest.mark.parametrize(("error", "status", "network_reason"), [
    (HTTPError("https://secret.invalid", 502, "secret-response", None, None), 502, None),
    (URLError(socket.gaierror(1, "secret-host")), None, "dns"),
])
def test_direct_transport_preserves_safe_error_classification(monkeypatch, error, status, network_reason):
    opener = Mock()
    opener.open.side_effect = error
    monkeypatch.setattr("al1s.infrastructure.direct_http.build_opener", lambda *_: opener)
    with pytest.raises(DirectHttpError) as result:
        post_json_direct("https://example.invalid", "secret-token", {"text": "secret-message"})
    assert result.value.http_status == status and result.value.network_reason == network_reason


def envelope():
    return AiEnvelope(request_id=uuid4(), service_id=uuid4(),
        source=CommandSource(message_id="1", scope_kind="qq_group", target_id="123", sender_id="456"),
        self_id="789", sender_name="user", parts=[{"type": "text", "text": "fixture"}],
        config_version=1, deadline=datetime.now(UTC) + timedelta(seconds=10))


def repository():
    repo = Mock()
    repo.allowed.return_value = True
    repo.start_send.return_value = True
    repo.mark_transport_started.return_value = True
    return repo


@pytest.mark.parametrize(("result", "expected_layer", "expected_value"), [
    ({"status": "failed", "retcode": 1403, "message": "secret-response"}, "qq_response", 1403),
    (DirectHttpError("http_error", True, http_status=502), "qq_gateway", 502),
])
def test_qq_response_and_gateway_errors_are_distinguished(monkeypatch, caplog, result, expected_layer, expected_value):
    caplog.set_level(logging.INFO)
    def post(*_args, **_kwargs):
        if isinstance(result, Exception):
            raise result
        return result
    monkeypatch.setattr("al1s.meme_workshop.onebot.post_json_direct", post)
    repo = repository()
    sender = AiSender(repo, Path.cwd(), interval=0)
    request = envelope()
    response = asyncio.run(sender.send(request, 0, [{"type": "text", "text": "secret-message"}],
        OneBotClient("http://127.0.0.1:3000", "secret-token"), receipt_repository=repo, receipt_kind="result"))
    assert response["status"] == "unknown"
    event = next(x for x in records(caplog) if x.get("event") == "drawing_qq_send_finished")
    assert event["task_id"] == str(request.request_id) and event["layer"] == expected_layer
    assert event["retcode" if expected_layer == "qq_response" else "http_status"] == expected_value
    assert "secret" not in caplog.text


def test_late_qq_receipt_is_logged_without_changing_unknown_status(caplog):
    caplog.set_level(logging.INFO)
    repo = repository()
    sender = AiSender(repo, Path.cwd(), interval=0, send_timeout=0.02, queue_timeout=1)
    request = envelope()
    client = SimpleNamespace(send_segments=Mock(side_effect=lambda *_a, **_k: (time.sleep(0.08), "receipt-secret")[1]))

    async def run():
        result = await sender.send(request, 0, [{"type": "text", "text": "secret-message"}], client,
                                   receipt_repository=repo, receipt_kind="result")
        await asyncio.sleep(0.15)
        return result

    result = asyncio.run(run())
    assert result["status"] == "unknown"
    assert any(x.get("event") == "drawing_qq_late_result" and x.get("outcome") == "receipt_received" for x in records(caplog))
    repo.finish_send.assert_called_once_with(request.request_id, "result", "unknown", 0, None)
    assert "secret" not in caplog.text


def test_comfy_transport_failure_is_logged_without_exception_text(caplog):
    caplog.set_level(logging.INFO)
    client = DrawingComfyClient("http://127.0.0.1:8188", "test", "secret-token", client=object())
    client._registration = AsyncMock(return_value={"state": "registered"})
    client._json = AsyncMock(side_effect=[{"started": True}, httpx.ReadTimeout("secret-exception")])
    graph = {"1": {"class_type": "test", "inputs": {}}}
    prompt_id = uuid4()
    result = asyncio.run(client.submit(prompt_id, uuid4(), "draw", _hash(graph), graph))
    assert result == "unknown"
    event = next(x for x in records(caplog) if x.get("event") == "drawing_comfy_submit_failed")
    assert event["prompt_id"] == str(prompt_id) and event["phase"] == "submit"
    assert event["exception"] == "ReadTimeout" and "secret" not in caplog.text


def test_comfy_node_failure_logs_node_type_not_error_payload(monkeypatch, caplog):
    caplog.set_level(logging.INFO)
    identity, prompt = uuid4(), uuid4()
    event = {"type": "execution_error", "data": {"prompt_id": str(prompt), "node_id": "19",
        "exception_type": "torch.OutOfMemoryError", "exception_message": "secret-prompt"}}

    class Socket:
        async def __aenter__(self):
            return self

        async def __aexit__(self, *_args):
            return False

        def __aiter__(self):
            return self

        async def __anext__(self):
            if getattr(self, "delivered", False):
                raise asyncio.CancelledError
            self.delivered = True
            return json.dumps(event)

    monkeypatch.setattr("al1s.bot_drawing.runner.connect", lambda *_a, **_k: Socket())
    runner = SimpleNamespace(_progress_data={})
    with pytest.raises(asyncio.CancelledError):
        asyncio.run(DrawingTaskRunner._watch_progress(runner, {"id": identity, "prompt_id": prompt},
            "http://127.0.0.1:8188", "owner", {"19": {"class_type": "AL1SPoseControl"}}, asyncio.Event()))
    captured = next(x for x in records(caplog) if x.get("event") == "drawing_comfy_node_failed")
    assert captured["node_id"] == "19" and captured["node_type"] == "AL1SPoseControl"
    assert captured["exception"] == "torch.OutOfMemoryError" and "secret" not in caplog.text
