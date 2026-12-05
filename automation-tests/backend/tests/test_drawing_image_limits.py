import asyncio
import base64
from datetime import UTC, datetime, timedelta
from io import BytesIO
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock
from uuid import uuid4

import pytest
from fastapi import HTTPException
from PIL import Image
from starlette.requests import Request

from al1s.adapters.postgres.bot_drawing_repository import _valid_input
from al1s.api.bot_drawing import _preview_form
from al1s.bot_ai.sender import AiSender
from al1s.bot_drawing.commands import resolve_reference
from al1s.bot_drawing.media import MAX_BYTES, MAX_PIXELS, DrawingMediaStore, _image_format, validate_image_data
from al1s.meme_workshop.images import decode_image
from al1s.meme_workshop.onebot import OneBotClient


@pytest.fixture(scope="module")
def large_png():
    output = BytesIO()
    Image.new("RGB", (2050, 1400), "white").save(output, format="PNG", compress_level=0)
    body = output.getvalue()
    assert 8 * 1024 * 1024 < len(body) < MAX_BYTES
    return body


@pytest.fixture(scope="module")
def large_pixel_jpeg():
    output = BytesIO()
    Image.new("RGB", (2765, 4096), "white").save(output, format="JPEG")
    return output.getvalue()


def test_reference_download_keeps_shared_default_and_accepts_larger_drawing(monkeypatch, large_png):
    from al1s.meme_workshop import media_fetch
    import al1s.bot_drawing.commands as commands

    class Response:
        def __enter__(self): return self
        def __exit__(self, *args): pass
        def read(self, limit): return large_png[:limit]

    monkeypatch.setattr(media_fetch, "build_opener", lambda *args: SimpleNamespace(open=lambda *a, **kw: Response()))
    url = "https://gchat.qpic.cn/example"
    with pytest.raises(ValueError, match="meme_media_size"):
        media_fetch.read_media(url)
    command = SimpleNamespace(image_reference=url, reference_message_id=None)
    assert asyncio.run(resolve_reference(command, None)) == large_png
    with pytest.raises(ValueError, match="meme_media_source_rejected"):
        asyncio.run(resolve_reference(SimpleNamespace(image_reference="https://example.com/a", reference_message_id=None), None))
    assert commands.MAX_BYTES == MAX_BYTES


def test_oversized_dimensions_have_distinct_error(monkeypatch):
    import al1s.bot_drawing.commands as commands
    output = BytesIO()
    Image.new("RGB", (4097, 64), "white").save(output, format="JPEG")
    monkeypatch.setattr(commands, "read_media", lambda *args, **kwargs: output.getvalue())
    command = SimpleNamespace(image_reference="https://gchat.qpic.cn/fixture", reference_message_id=None)
    with pytest.raises(ValueError, match="^drawing_image_dimensions_invalid$"):
        asyncio.run(resolve_reference(command, None))


def test_qq_explains_dimension_limit_without_sending_a_message(monkeypatch):
    import al1s.bot_drawing.commands as commands
    import al1s.bot_drawing.service as service
    output = BytesIO()
    Image.new("RGB", (4097, 64), "white").save(output, format="JPEG")
    monkeypatch.setattr(commands, "read_media", lambda *args, **kwargs: output.getvalue())
    command = SimpleNamespace(source=object(), self_id="99", operation="workflow_draw", prompt="test",
                              image_reference="https://gchat.qpic.cn/fixture", reference_message_id=None)
    monkeypatch.setattr(service, "parse_drawing_event", lambda *args: command)
    repo = Mock()
    repo.get_settings.return_value = {"enabled": True, "applied_version": 1, "row_version": 1, "event_ws_url": "ws"}
    repo.allowed.return_value = True
    repo.find_source.return_value = False
    repo.find_control.return_value = None
    bot = service.DrawingService(repo, None, None, None, None)
    bot._identity = AsyncMock(return_value="99")
    bot._control = AsyncMock()
    row = SimpleNamespace(service_id=uuid4(), event_url="ws")
    assert asyncio.run(bot.accept(row, None, {"self_id": "99"}))
    message = bot._control.await_args.args[-1]
    assert "4096" in message and "宽和高" in message
    assert "格式" not in message and "MiB" not in message


def test_drawing_image_base64_and_size_boundaries(large_png):
    assert _image_format(large_png) == "png"
    encoded = "data:image/png;base64," + base64.b64encode(large_png).decode("ascii")
    assert validate_image_data(encoded) == (2050, 1400)
    with pytest.raises(ValueError, match="图片须小于8MiB"):
        decode_image(large_png)
    assert decode_image(large_png, max_bytes=MAX_BYTES).size == (2050, 1400)
    padded = large_png + bytes(MAX_BYTES - len(large_png))
    assert _image_format(padded) == "png"
    encoded_boundary = "data:image/png;base64," + base64.b64encode(padded).decode("ascii")
    assert validate_image_data(encoded_boundary) == (2050, 1400)
    assert _valid_input(uuid4(), "invalid", "a" * 64, len(padded)) is False
    task_id = uuid4()
    reference = f"al1s-drawing/{task_id}/input.png"
    assert _valid_input(task_id, reference, "a" * 64, MAX_BYTES)
    assert not _valid_input(task_id, reference, "a" * 64, MAX_BYTES + 1)
    with pytest.raises(ValueError):
        _image_format(padded + b"x")


def test_high_resolution_drawing_reference_is_preserved(monkeypatch, tmp_path, large_pixel_jpeg):
    import al1s.bot_drawing.commands as commands
    monkeypatch.syspath_prepend(str(Path(__file__).resolve().parents[3] / "al1s-deployment" / "comfy-resources"))
    from al1s_resources.nodes import _inline_image

    monkeypatch.setattr(commands, "read_media", lambda *args, **kwargs: large_pixel_jpeg)
    command = SimpleNamespace(image_reference="https://gchat.qpic.cn/fixture", reference_message_id=None)
    assert asyncio.run(resolve_reference(command, None)) == large_pixel_jpeg
    assert _image_format(large_pixel_jpeg) == "jpeg"
    encoded = "data:image/jpeg;base64," + base64.b64encode(large_pixel_jpeg).decode("ascii")
    assert validate_image_data(encoded) == (2765, 4096)
    _inline_image(encoded)
    store = DrawingMediaStore(tmp_path)
    reference, checksum = store.put(uuid4(), "input", large_pixel_jpeg)
    assert store.read(reference, expected_sha256=checksum) == large_pixel_jpeg
    with pytest.raises(ValueError, match="800万像素"):
        decode_image(large_pixel_jpeg)
    assert decode_image(large_pixel_jpeg, max_pixels=MAX_PIXELS).size == (2765, 4096)


def test_drawing_accepts_4096_square_boundary():
    output = BytesIO()
    Image.new("RGB", (4096, 4096), "white").save(output, format="JPEG")
    body = output.getvalue()
    encoded = "data:image/jpeg;base64," + base64.b64encode(body).decode("ascii")
    assert validate_image_data(encoded) == (4096, 4096)


def test_high_resolution_moderation_and_delivery_use_drawing_limits(tmp_path, large_pixel_jpeg):
    import numpy as np
    from al1s.bot_drawing.comfy import _image
    from al1s.bot_drawing.moderation import WDAuditor

    auditor = WDAuditor(tmp_path)
    auditor._rating_indices = {"general": 0, "sensitive": 1, "questionable": 2, "explicit": 3}
    auditor._session = SimpleNamespace(get_inputs=lambda: [SimpleNamespace(shape=(1, 32, 32, 3), name="x")],
                                       run=lambda *args: [np.array([[0.9, 0.1, 0.0, 0.0]])])
    try:
        assert auditor._infer(large_pixel_jpeg)["general"] == 0.9
    finally:
        auditor.close()
    output = BytesIO()
    with Image.open(BytesIO(large_pixel_jpeg)) as image:
        image.save(output, format="PNG")
    png = _image(output.getvalue())
    with Image.open(BytesIO(png)) as image:
        assert image.size == (2765, 4096)
    task_id = uuid4()
    source = SimpleNamespace(scope_kind="qq_group", target_id="123", sender_id="456", message_id="7")
    request = SimpleNamespace(request_id=task_id, service_id=uuid4(), source=source, config_version=1,
                              deadline=datetime.now(UTC) + timedelta(seconds=60))
    directory = tmp_path / str(task_id)
    directory.mkdir()
    path = directory / "output.png"
    path.write_bytes(png)
    repository = Mock()
    repository.allowed.return_value = repository.start_send.return_value = repository.mark_transport_started.return_value = True
    sender = AiSender(repository, tmp_path, interval=0)
    client = OneBotClient("http://localhost:3000", None)
    client.post = Mock(return_value={"message_id": "77"})
    parts = [{"type": "image", "media_ref": str(path)}]
    with pytest.raises(ValueError):
        sender._prepare(request, parts)
    result = asyncio.run(sender.send(request, 0, parts, client, receipt_repository=repository,
        receipt_kind="result", image_max_bytes=MAX_BYTES, image_max_pixels=MAX_PIXELS))
    assert result["status"] == "sent" and client.post.call_count == 1


def test_high_resolution_waits_for_compatible_comfy_extension(large_pixel_jpeg):
    from al1s.bot_drawing.runner import DrawingTaskRunner
    task_id = uuid4()
    task = {"id": task_id, "generation_status": "queued", "resource_registration_state": "pending",
            "processing_stage": "preparing_resources", "service_id": uuid4(), "boot_id": None,
            "input_reference": "fixture", "input_sha256": "a" * 64, "input_bytes": len(large_pixel_jpeg)}
    repo = Mock()
    repo.task_for_worker.return_value = task
    client = SimpleNamespace(state=AsyncMock(return_value={"boot_id": "old", "image_bytes": MAX_BYTES}),
                             close=AsyncMock())
    config = SimpleNamespace(vision_ready=AsyncMock(return_value=True), client=AsyncMock(return_value=client))
    runner = SimpleNamespace(repository=repo, gpu_queue=None, configuration=config,
                             _audit_reference=AsyncMock(return_value=task),
                             _build_execution=AsyncMock(side_effect=ValueError("reached_build")),
                             media=SimpleNamespace(read=Mock(return_value=large_pixel_jpeg)))
    with pytest.raises(ValueError, match="^drawing_resources_unsupported$"):
        asyncio.run(DrawingTaskRunner.register(runner, task_id))
    runner._build_execution.assert_not_awaited()
    client.state.return_value = {"boot_id": "new", "image_bytes": MAX_BYTES, "image_pixels": MAX_PIXELS}
    with pytest.raises(ValueError, match="^reached_build$"):
        asyncio.run(DrawingTaskRunner.register(runner, task_id))
    runner._build_execution.assert_awaited_once()


def test_comfy_and_storage_accept_large_images(tmp_path, large_png, monkeypatch):
    monkeypatch.syspath_prepend(str(Path(__file__).resolve().parents[3] / "al1s-deployment" / "comfy-resources"))
    from al1s_resources.nodes import _inline_image
    from al1s_resources.safety import read_output, write_intermediate

    image_data = "data:image/png;base64," + base64.b64encode(large_png).decode("ascii")
    _inline_image(image_data)
    with pytest.raises(ValueError):
        _inline_image("data:image/png;base64," + base64.b64encode(bytes(MAX_BYTES + 1)).decode("ascii"))
    task_id = uuid4()
    store = DrawingMediaStore(tmp_path)
    for kind in ("input", "intermediate", "output"):
        reference, checksum = store.put(task_id, kind, large_png)
        assert store.read(reference, expected_sha256=checksum) == large_png

    output_root = tmp_path / "comfy"
    (output_root / "al1s-drawing" / str(task_id)).mkdir(parents=True)
    write_intermediate(output_root, str(task_id), large_png)
    assert read_output(output_root, str(task_id), "intermediate.png", max_bytes=MAX_BYTES) == large_png


def test_comfy_executor_accepts_large_signed_graph(large_png, monkeypatch):
    import hashlib
    import json
    monkeypatch.syspath_prepend(str(Path(__file__).resolve().parents[3] / "al1s-deployment" / "comfy-resources"))
    from al1s_resources.guard import JobContext, install_executor_guard

    image = large_png + bytes(10 * 1024 * 1024 - len(large_png))
    graph = {"1": {"class_type": "AL1SImageReceiver", "inputs": {
        "image": "data:image/png;base64," + base64.b64encode(image).decode("ascii")}}}
    encoded = json.dumps(graph, ensure_ascii=False, sort_keys=True, separators=(",", ":"), allow_nan=False).encode()
    assert len(encoded) > 12 * 1024 * 1024
    digest = hashlib.sha256(encoded).hexdigest()
    seen = []
    class Executor:
        caches = SimpleNamespace(outputs={})
        def execute(self, prompt, *args): seen.append(prompt)
    registry = SimpleNamespace(get=lambda _: {"state": "started", "execution_hash": digest, "owner": "owner"})
    cache = SimpleNamespace(capture=lambda *args: None, mark_unsafe=lambda *args: None)
    install_executor_guard(SimpleNamespace(PromptExecutor=Executor), registry, cache, JobContext())
    Executor().execute(graph, "id", {"client_id": "owner"}, ["1"])
    assert seen == [graph]
    Executor().execute(graph, "id", {"client_id": "wrong-owner"}, ["1"])
    assert seen[-1]["0"]["class_type"] == "AL1SInvalidRequest"


def multipart(image):
    boundary = "al1s-boundary"
    data = (b"--al1s-boundary\r\nContent-Disposition: form-data; name=\"positive\"\r\n\r\ntest\r\n"
            b"--al1s-boundary\r\nContent-Disposition: form-data; name=\"image\"; filename=\"test.png\"\r\n"
            b"Content-Type: image/png\r\n\r\n" + image + b"\r\n--al1s-boundary--\r\n")
    scope = {"type": "http", "method": "POST", "path": "/", "query_string": b"",
             "headers": [(b"content-type", f"multipart/form-data; boundary={boundary}".encode())]}
    sent = False
    async def receive():
        nonlocal sent
        if sent:
            return {"type": "http.request", "body": b"", "more_body": False}
        sent = True
        return {"type": "http.request", "body": data, "more_body": False}
    return Request(scope, receive)


def test_admin_preview_accepts_large_and_rejects_over_limit(large_png):
    assert asyncio.run(_preview_form(multipart(large_png)))["image"] == large_png
    with pytest.raises(HTTPException) as error:
        asyncio.run(_preview_form(multipart(bytes(MAX_BYTES + 1))))
    assert error.value.status_code == 413


def test_large_drawing_delivery_is_receipted_without_changing_generic_limit(tmp_path, large_png):
    task_id = uuid4()
    source = SimpleNamespace(scope_kind="qq_group", target_id="123", sender_id="456", message_id="7")
    request = SimpleNamespace(request_id=task_id, service_id=uuid4(), source=source, config_version=1,
                              deadline=datetime.now(UTC) + timedelta(seconds=60))
    directory = tmp_path / str(task_id)
    directory.mkdir()
    path = directory / "output.png"
    path.write_bytes(large_png)
    repository = Mock()
    repository.allowed.return_value = repository.start_send.return_value = repository.mark_transport_started.return_value = True
    sender = AiSender(repository, tmp_path, interval=0)
    client = OneBotClient("http://localhost:3000", None)
    client.post = Mock(return_value={"message_id": "77"})
    parts = [{"type": "image", "media_ref": str(path)}]
    with pytest.raises(ValueError):
        sender._prepare(request, parts)
    result = asyncio.run(sender.send(request, 0, parts, client, receipt_repository=repository,
                                    receipt_kind="result", image_max_bytes=MAX_BYTES))
    assert result["status"] == "sent"
    assert client.post.call_count == 1
    payload = client.post.call_args.args[1]
    file = next(x for x in payload["message"] if x["type"] == "image")["data"]["file"]
    assert base64.b64decode(file.removeprefix("base64://")) == large_png
    assert repository.finish_send.call_args.args[-1] == "77"
