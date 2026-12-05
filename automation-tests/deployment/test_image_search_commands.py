import asyncio
import copy
import sys
import threading
import time
from io import BytesIO
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock
from uuid import uuid4

import pytest
from PIL import Image

sys.path.insert(0, str(Path.cwd().parent / "backend/al1s-backend"))

from al1s.adapters.postgres.bot_image_search_repository import normalize_commands
from al1s.bot_image_search import service as module


def event(command, message=1):
    return {"post_type": "message", "message_type": "group", "self_id": 111111, "user_id": 222222,
            "group_id": 333333, "message_id": message, "time": int(time.time()),
            "message": [{"type": "text", "data": {"text": command}},
                        {"type": "image", "data": {"url": "https://example.test/image.png"}}]}


def settings():
    return {"enabled": True, "allow_private": False, "event_ws_url": "ws://bot.test:3001",
            "lens_enabled": False, "saucenao_enabled": True, "tracemoe_enabled": True,
            **{f"{name}_enabled": False for name in module.ENGINES[3:]},
            "strict_consensus": True, "max_results": 3, "cooldown_seconds": 0,
            "commands": {**{name: [] for name in module.ENGINES}, "lens": ["/photo"], "saucenao": ["/find"], "tracemoe": ["/find"]}}


class Repository:
    def __init__(self):
        self.row = SimpleNamespace(service_id=uuid4(), event_url="ws://bot.test:3001")
        self.value = settings()
        self.claimed = set()

    def qq_connections(self):
        return [self.row]

    def command_snapshots(self):
        return {self.row.service_id: frozenset(word for items in self.value["commands"].values() for word in items)}

    def allowed(self, _service, _source):
        return copy.deepcopy(self.value) if self.value["enabled"] else None

    def get_settings(self, _service):
        return copy.deepcopy(self.value)





    def claim(self, _service, source):
        if source.message_id in self.claimed:
            return False
        self.claimed.add(source.message_id)
        return True


class Client:
    def __init__(self):
        self.sent = []

    def post(self, action, _body):
        assert action == "get_login_info"
        return {"user_id": 111111}

    def send(self, source, message):
        self.sent.append((source, message))


def test_normalization_allows_shared_engines_and_fullwidth_commands():
    assert normalize_commands({"lens": [], "saucenao": ["／ＦＩＮＤ", "/find"], "tracemoe": ["/find"]}) == {
        "lens": [], "saucenao": ["/find"], "tracemoe": ["/find"]}


@pytest.mark.parametrize("words", [["find"], ["/two words"], ["/"], ["/a/b"], ["/" + "a" * 32], ["/find"] * 11])
def test_invalid_commands_are_rejected(words):
    with pytest.raises(ValueError, match="image_search_commands_invalid"):
        normalize_commands({"lens": words, "saucenao": [], "tracemoe": []})


@pytest.mark.parametrize("word", ["/wf", "/wf4", "/GPT7", "/pp", "/ＰＰ１０", "/p2p", "/p2p10", "/tag"])
def test_drawing_commands_cannot_be_reassigned(word):
    with pytest.raises(ValueError, match="image_search_command_conflict"):
        normalize_commands({"lens": [word], "saucenao": [], "tracemoe": []})


@pytest.mark.parametrize(("word", "number"), [
    ("/pp", None), ("/pp10", 10), ("／ＰＰ１０", 10), ("/p2p", None), ("/p2p10", 10),
])
def test_qq_dispatch_and_edit_parser_agree(word, number):
    from al1s.bot_drawing.commands import parse_drawing_event
    from al1s.meme_workshop.qq_worker import _is_drawing_command

    message = event(word + " 调亮背景")
    message["message"][1] = {"type": "reply", "data": {"id": "7"}}
    assert _is_drawing_command(message)
    result = parse_drawing_event(message, "111111")
    assert (result.operation, result.workflow_number, result.prompt, result.reference_message_id) == (
        "p2p", number, "调亮背景", "7")
    message["message"][0]["data"]["text"] = word + "x 调亮背景"
    assert not _is_drawing_command(message)
    assert parse_drawing_event(message, "111111") is None


@pytest.mark.parametrize("prefix", ["@YY ", " @YY\u2005", "＠ＹＹ\u3000", "@YY\u00a0", "@YY\u200b"])
def test_copied_yy_addresses_online_drawing_without_changing_the_prompt(prefix):
    from al1s.bot_drawing.commands import parse_drawing_event
    from al1s.meme_workshop.qq_worker import _is_drawing_command

    request = event("")
    prompt = "保留＠ＹＹ 字样，蓝色／红色"
    request["message"] = [{"type": "reply", "data": {"id": "75"}},
                          {"type": "text", "data": {"text": prefix}},
                          {"type": "text", "data": {"text": "／ＧＰＴ２ " + prompt}}]
    assert _is_drawing_command(request)
    cmd = parse_drawing_event(request, "111111")
    assert (cmd.operation, cmd.workflow_number, cmd.prompt, cmd.reference_message_id) == ("online_draw", 2, prompt, "75")
    assert not cmd.mentioned


@pytest.mark.parametrize("text", ["@别人 /gpt2 图", "@YY同学 /gpt2 图", "示例：@YY /gpt2 图",
                                  "@YY /gpt2x 图", "@YY /tag", "@YY 普通聊天"])
def test_non_addressed_text_does_not_start_drawing(text):
    from al1s.bot_drawing.commands import parse_drawing_event
    from al1s.meme_workshop.qq_worker import _is_drawing_command

    request = event(text)
    request["message"] = request["message"][:1]
    assert not _is_drawing_command(request)
    assert parse_drawing_event(request, "111111") is None


def test_copied_yy_gpt2_reaches_online_admission_once_and_keeps_group_permissions():
    from al1s.bot_drawing.service import DrawingService
    from al1s.meme_workshop.qq_worker import QqWorker

    repo = Mock()
    row = SimpleNamespace(service_id=uuid4(), event_url="ws://fixture")
    repo.get_settings.return_value = {"enabled": True, "applied_version": 1, "row_version": 1,
                                      "event_ws_url": row.event_url}
    repo.allowed.side_effect = [True, False]
    repo.find_source.return_value = repo.find_control.return_value = None
    drawing = DrawingService(repo, None, None, None, SimpleNamespace(wake=lambda: None))
    worker = QqWorker(None, None, drawing_adapter=drawing)
    req = event("@YY /gpt2 画一把蓝伞")
    req["message"] = req["message"][:1]
    client = Client()
    asyncio.run(worker.handle_event(row, client, req))
    asyncio.run(worker.handle_event(row, client, {**req, "message_id": 2}))
    assert repo.allowed.call_count == 2
    repo.admit_online.assert_called_once()
    receipt = repo.admit_online.call_args.kwargs
    assert receipt["preset_number"] == 2 and receipt["positive"] == "画一把蓝伞"
    assert receipt["source"].target_id == "333333" and receipt["source"].message_id == "1"
    assert not client.sent


def test_copied_yy_does_not_replace_real_mentions_or_change_private_message_parsing():
    from al1s.bot_drawing.commands import parse_drawing_event
    from al1s.meme_workshop.qq_worker import _is_drawing_command

    req = event("@YY /gpt2")
    req["message"] = req["message"][:1]
    assert _is_drawing_command(req)
    assert parse_drawing_event(req, "111111").prompt == ""
    private = {**req, "message_type": "private"}
    assert not _is_drawing_command(private)
    assert parse_drawing_event(private, "111111") is None
    req["message"] = [{"type": "at", "data": {"qq": "111111"}},
                      {"type": "text", "data": {"text": " /gpt 图里的 @YY"}}]
    cmd = parse_drawing_event(req, "111111")
    assert _is_drawing_command(req) and cmd.mentioned
    assert cmd.workflow_number is None and cmd.prompt == "图里的 @YY"


def test_event_uses_exact_normalized_command_and_preserves_source_checks():
    parsed = module.parse_event(event("／ＦＩＮＤ"), {"/find"})
    assert parsed is not None and parsed[-1] == "/find"
    assert module.parse_event(event("/find something"), {"/find"}) is None
    old = event("/find")
    old["time"] -= 301
    assert module.parse_event(old, {"/find"}) is None
    other_mention = event("/find")
    other_mention["message"].append({"type": "at", "data": {"qq": "999999"}})
    assert module.parse_event(other_mention, {"/find"}) is None


def test_only_matching_enabled_engines_receive_images_and_duplicates_do_not_repeat(monkeypatch):
    async def scenario():
        repository = Repository()
        service = module.ImageSearchService(repository)
        client = Client()
        image = AsyncMock(return_value=(b"synthetic", "image/png"))
        search = AsyncMock(return_value={"text": "🎯 **鱼鱼找鸡结果**", "accounts": [], "sources": [], "failures": []})
        monkeypatch.setattr(module, "image_bytes", image)
        monkeypatch.setattr(module, "run_search", search)
        await service.refresh()
        assert service.matches(repository.row.service_id, event("/find"))
        assert await service.accept(repository.row, client, event("/find"))
        assert [message for _, message in client.sent] == ["收到，开始找鸡", "🎯 **鱼鱼找鸡结果**"]
        sent = search.call_args.args[2]
        assert [name for name in module.ENGINES if sent[f"{name}_enabled"]] == ["saucenao", "tracemoe"]
        await service.accept(repository.row, client, event("/find"))
        assert search.await_count == 1
        await service.accept(repository.row, client, event("/photo", 2))
        assert search.await_count == 1 and image.await_count == 1
        repository.value["enabled"] = False
        await service.refresh()
        assert service.matches(repository.row.service_id, event("/find", 3))
        await service.accept(repository.row, client, event("/find", 3))
        assert search.await_count == 1
    asyncio.run(scenario())


def test_inflight_search_keeps_selection_while_next_search_uses_saved_mapping(monkeypatch):
    async def scenario():
        repository = Repository()
        repository.value["commands"]["tracemoe"] = ["/anime"]
        service = module.ImageSearchService(repository)
        client = Client()
        started, finish = asyncio.Event(), asyncio.Event()
        selected = []

        async def search(_data, _mime, snapshot, **_kwargs):
            selected.append([name for name in module.ENGINES if snapshot[f"{name}_enabled"]])
            if len(selected) == 1:
                started.set()
                await finish.wait()
            return {"text": "🎯 **鱼鱼找鸡结果**", "accounts": [], "sources": [], "failures": []}

        monkeypatch.setattr(module, "image_bytes", AsyncMock(return_value=(b"synthetic", "image/png")))
        monkeypatch.setattr(module, "run_search", search)
        await service.refresh()
        active = asyncio.create_task(service.accept(repository.row, client, event("/find")))
        await asyncio.wait_for(started.wait(), 2)
        repository.value["commands"]["saucenao"] = ["/illustration"]
        repository.value["commands"]["tracemoe"] = ["/find"]
        await asyncio.wait_for(service.refresh(), 2)
        finish.set()
        await asyncio.wait_for(active, 2)
        await service.accept(repository.row, client, event("/find", 2))
        assert selected == [["saucenao"], ["tracemoe"]]
    asyncio.run(scenario())


def test_concurrent_refresh_cannot_restore_an_older_command_snapshot():
    async def scenario():
        repository = Repository()
        entered, finish = threading.Event(), threading.Event()
        original = repository.command_snapshots
        calls = []

        def snapshot():
            result = original()
            calls.append(result)
            if len(calls) == 1:
                entered.set()
                assert finish.wait(3)
            return result

        repository.command_snapshots = snapshot
        service = module.ImageSearchService(repository)
        first = asyncio.create_task(service.refresh())
        try:
            assert await asyncio.to_thread(entered.wait, 2)
            repository.value["commands"] = {name: ["/new"] for name in module.ENGINES}
            second = asyncio.create_task(service.refresh())
            await asyncio.sleep(.01)
            assert len(calls) == 1
        finally:
            finish.set()
        await asyncio.wait_for(asyncio.gather(first, second), 2)
        assert service.matches(repository.row.service_id, event("/new"))
        assert not service.matches(repository.row.service_id, event("/find"))
    asyncio.run(scenario())


def test_worker_reserves_custom_search_from_ai_and_dispatches_once(monkeypatch):
    from al1s.meme_workshop.qq_worker import QqWorker

    async def scenario():
        repository = Repository()
        service = module.ImageSearchService(repository)
        await service.refresh()
        worker = object.__new__(QqWorker)
        worker._image_search_adapter = service
        worker._ai_adapter = SimpleNamespace(accept=AsyncMock(), reserved={})
        worker._keywords = set()
        worker._freqtrade_adapter = None
        worker._quant_ids = set()
        selected = event("/find")
        assert worker._reserve_ai_admission(repository.row.service_id, selected) is None
        accept = AsyncMock(return_value=True)
        monkeypatch.setattr(service, "accept", accept)
        await worker.handle_event(repository.row, Client(), selected)
        accept.assert_awaited_once()
        worker._ai_adapter.accept.assert_not_awaited()
    asyncio.run(scenario())


def test_settings_api_preserves_legacy_payload_and_refreshes_commands_after_save():
    from al1s.api.bot_image_search import router
    from fastapi import FastAPI
    from fastapi.testclient import TestClient

    async def refresh():
        order.append("refresh")

    def save(_service, value, **_kwargs):
        order.append("save")
        payloads.append(value)
        return {**value, "row_version": 2}

    app = FastAPI()
    order, payloads = [], []
    app.state.image_search_repository = SimpleNamespace(save_settings=save)
    app.state.image_search_worker = SimpleNamespace(refresh_image_search=refresh)
    app.include_router(router, prefix="/api/v1")
    value = {**settings(), "groups": ["333333"]}
    value.pop("commands")
    for name in module.ENGINES[3:]:
        value.pop(f"{name}_enabled")
    with TestClient(app) as client:
        response = client.put(f"/api/v1/bots/ai/image-search/{uuid4()}/settings", json=value,
                              headers={"If-Match": "1", "Idempotency-Key": "legacy-save"})
    assert response.status_code == 200
    assert "commands" not in payloads[0]
    assert all(f"{name}_enabled" not in payloads[0] for name in module.ENGINES[3:])
    assert order == ["save", "refresh"]


def fixture_image(format="PNG"):
    output = BytesIO()
    Image.new("RGB", (16, 16), "white").save(output, format=format)
    return output.getvalue()


def test_new_connection_has_no_configured_engines():
    from al1s.adapters.postgres.bot_image_search_repository import _record
    value = _record(None, [])
    assert not any(value[f"{engine}_enabled"] for engine in module.ENGINES)
    assert value["commands"] == {engine: [] for engine in module.ENGINES}


def test_admin_search_tests_one_disabled_engine_without_qq_side_effects(monkeypatch):
    async def scenario():
        repository = Repository()
        repository.value["enabled"] = False
        service = module.ImageSearchService(repository)
        result = {"accounts": [], "sources": [{"title": "result", "url": "https://example.test/result"}],
                  "failures": [], "completed": ["lens"]}
        search = AsyncMock(return_value=result)
        monkeypatch.setattr(module, "run_search", search)
        actual = await service.test_engine(repository.row.service_id, "lens", fixture_image())
        assert actual == result
        data, mime, selected = search.await_args.args
        assert mime == "image/png" and data
        assert [name for name in module.ENGINES if selected[f"{name}_enabled"]] == ["lens"]
        assert repository.claimed == set() and repository.value["lens_enabled"] is False
    asyncio.run(scenario())


def test_admin_search_records_provider_failure_details(monkeypatch):
    async def scenario():
        repository = Repository()
        service = module.ImageSearchService(repository)
        service.log = Mock()
        result = {"accounts": [], "sources": [], "completed": [], "failures": [{
            "engine": "lens", "reason": "服务商返回 HTTP 503", "status": 503,
            "code": "UPSTREAM_ERROR", "exception": "Error", "frame": "engine.mjs:123:4",
            "url": "https://example.test/private?secret=hidden",
        }]}
        monkeypatch.setattr(module, "run_search", AsyncMock(return_value=result))
        assert await service.test_engine(repository.row.service_id, "lens", fixture_image()) == result
        fields = service.log.warning.call_args.kwargs
        assert fields["引擎"] == "Google Lens" and fields["HTTP状态"] == 503
        assert fields["底层错误码"] == "UPSTREAM_ERROR" and fields["阶段"] == "引擎结果"
        assert fields["原因"] == "服务商返回 HTTP 503"
        assert "secret" not in str(fields) and not service._running.locked()
    asyncio.run(scenario())


@pytest.mark.parametrize("engine", module.ENGINES[3:])
def test_added_engine_test_does_not_invoke_other_enabled_engines(monkeypatch, engine):
    async def scenario():
        repository = Repository()
        repository.value["commands"][engine] = ["/extra"]
        repository.value["enabled"] = False
        search = AsyncMock(return_value={"sources": [], "accounts": [], "completed": [engine], "failures": []})
        monkeypatch.setattr(module, "run_search", search)
        service = module.ImageSearchService(repository)
        await service.test_engine(repository.row.service_id, engine, fixture_image())
        selected = search.await_args.args[2]
        assert [name for name in module.ENGINES if selected[f"{name}_enabled"]] == [engine]
        assert not repository.value[f"{engine}_enabled"] and repository.claimed == set()
    asyncio.run(scenario())


@pytest.mark.parametrize("engine", module.ENGINES)
def test_all_engine_ids_reach_the_test_api(engine):
    from al1s.api.bot_image_search import router
    from fastapi import FastAPI
    from fastapi.testclient import TestClient
    app = FastAPI()
    worker = SimpleNamespace(test_image_search=AsyncMock(return_value={"completed": [engine], "sources": [], "accounts": [], "failures": []}))
    app.state.image_search_worker = worker
    app.include_router(router, prefix="/api/v1")
    service = uuid4()
    with TestClient(app) as client:
        response = client.post(f"/api/v1/bots/ai/image-search/{service}/test/{engine}", content=fixture_image())
    assert response.status_code == 200
    worker.test_image_search.assert_awaited_once_with(service, engine, fixture_image())


def test_admin_search_shares_qq_capacity_and_releases_it_after_cancellation(monkeypatch):
    async def scenario():
        repository = Repository()
        service = module.ImageSearchService(repository)
        entered, finish = asyncio.Event(), asyncio.Event()
        async def search(*_, **_kwargs):
            entered.set()
            await finish.wait()
            return {"accounts": [], "sources": [], "failures": [], "completed": ["lens"]}
        monkeypatch.setattr(module, "run_search", search)
        active = asyncio.create_task(service.test_engine(repository.row.service_id, "lens", fixture_image()))
        await asyncio.wait_for(entered.wait(), 2)
        with pytest.raises(ValueError, match="image_search_busy"):
            await service.test_engine(repository.row.service_id, "saucenao", fixture_image())
        client = Client()
        await service.refresh()
        await service.accept(repository.row, client, event("/find"))
        assert [message for _, message in client.sent] == ["正在处理其他搜图请求，请稍后再试。"]
        active.cancel()
        with pytest.raises(asyncio.CancelledError):
            await active
        assert not service._running.locked()
        finish.set()
        await service.test_engine(repository.row.service_id, "lens", fixture_image())
    asyncio.run(scenario())


@pytest.mark.parametrize("data", [b"", b"not an image", b"x" * (8 * 1024 * 1024 + 1)], ids=["empty", "invalid", "oversized"])
def test_test_image_rejects_invalid_or_oversized_data(data):
    with pytest.raises(ValueError, match="image_search_image_invalid"):
        module.normalize_search_image(data)


def test_test_image_decodes_gif_and_enforces_pixel_limit():
    output, mime = module.normalize_search_image(fixture_image("GIF"))
    assert mime == "image/png" and output.startswith(b"\x89PNG")
    oversized = BytesIO()
    Image.new("RGB", (4097, 1)).save(oversized, format="PNG")
    with pytest.raises(ValueError, match="image_search_image_invalid"):
        module.normalize_search_image(oversized.getvalue())


def test_admin_test_rejects_removed_engine_before_search(monkeypatch):
    async def scenario():
        repository = Repository()
        repository.value["commands"]["lens"] = []
        search = AsyncMock()
        monkeypatch.setattr(module, "run_search", search)
        service = module.ImageSearchService(repository)
        with pytest.raises(ValueError, match="image_search_engine_unconfigured"):
            await service.test_engine(repository.row.service_id, "lens", fixture_image())
        search.assert_not_called()
        assert not service._running.locked()
    asyncio.run(scenario())


def test_admin_test_api_limits_body_and_preserves_safe_error_codes():
    from al1s.api.bot_image_search import router
    from fastapi import FastAPI
    from fastapi.testclient import TestClient
    app = FastAPI()
    worker = SimpleNamespace(test_image_search=AsyncMock(return_value={"sources": [], "accounts": [], "failures": [], "completed": ["lens"]}))
    app.state.image_search_worker = worker
    app.include_router(router, prefix="/api/v1")
    service = uuid4()
    route = f"/api/v1/bots/ai/image-search/{service}/test/lens"
    with TestClient(app) as client:
        assert client.post(route, content=fixture_image()).status_code == 200
        worker.test_image_search.assert_awaited_once_with(service, "lens", fixture_image())
        worker.test_image_search.reset_mock()
        assert client.post(route, content=b"x" * (8 * 1024 * 1024 + 1)).status_code == 413
        assert client.post(route.replace('/lens', '/unknown'), content=b'x').status_code == 422
        worker.test_image_search.assert_not_called()
        worker.test_image_search.side_effect = ValueError("image_search_runner_failed", {"unsafe": "secret"})
        response = client.post(route, content=fixture_image())
        assert response.status_code == 502 and response.json() == {"detail": "image_search_runner_failed"}
        worker.test_image_search.side_effect = ValueError("image_search_busy")
        assert client.post(route, content=fixture_image()).status_code == 409


def test_admin_test_proxy_requires_login_csrf_and_bounds_the_single_attempt():
    from al1s.api.meme_proxy import router
    from al1s.app.admin_auth import COOKIE, install_admin_auth
    from al1s.meme_workshop.transport import BackendResponse
    from fastapi import FastAPI
    from fastapi.testclient import TestClient
    from pydantic import SecretStr
    app = FastAPI()
    config = SimpleNamespace(admin_password=SecretStr("synthetic-test-password"), cors_origin_list=[], admin_cookie_secure=False)
    app.state.settings = config
    backend = SimpleNamespace(forward=Mock(return_value=BackendResponse(200, b'{"sources":[]}', 'application/json')))
    app.state.services = SimpleNamespace(meme_backends={"qq": backend})
    install_admin_auth(app, config)
    app.include_router(router, prefix="/api/v1")
    service = uuid4()
    route = f"/api/v1/bots/ai/image-search/{service}/test/saucenao"
    with TestClient(app) as client:
        ai_root = f"/api/v1/bots/ai/image-search/{service}"
        for suffix in ("ai-model/test", "supplement"):
            assert client.post(ai_root + '/' + suffix, json={}).status_code == 403
            assert client.post(ai_root + '/' + suffix, json={}, headers={"x-al1s-csrf": "1"}).status_code == 401
        assert client.get(ai_root + '/ai-model').status_code == 401
        assert client.delete(ai_root + '/browser-cookies').status_code == 403
        assert client.delete(ai_root + '/browser-cookies', headers={"x-al1s-csrf": "1"}).status_code == 401
        assert client.post(route, content=b"image").status_code == 403
        assert client.post(route, content=b"image", headers={"x-al1s-csrf": "1"}).status_code == 401
        backend.forward.assert_not_called()
        status, token = app.state.admin_sessions.login("synthetic-test-password", "test")
        assert status == 200
        client.cookies.set(COOKIE, token)
        response = client.post(route, content=b"image", headers={"x-al1s-csrf": "1", "content-type": "image/png"})
        assert response.status_code == 200
        backend.forward.assert_called_once_with("POST", route, b"image", {"content-type": "image/png"}, timeout=180)
        backend.forward.reset_mock()
        for suffix in ("ai-model/test", "supplement"):
            response = client.post(ai_root + '/' + suffix, json={"sources": [], "accounts": []}, headers={"x-al1s-csrf": "1"})
            assert response.status_code == 404
            backend.forward.assert_not_called()
        backend.forward.reset_mock()
        response = client.delete(ai_root + '/browser-cookies', headers={"x-al1s-csrf": "1"})
        assert response.status_code == 404
        backend.forward.assert_not_called()
