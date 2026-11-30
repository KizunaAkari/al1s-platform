import asyncio
import base64
import contextlib
import json
import os
import re
import shutil
import signal
import tempfile
import time
import unicodedata
from collections.abc import Collection
from io import BytesIO
from pathlib import Path
from typing import Any, cast
from uuid import UUID, uuid4

import structlog
from PIL import Image

from al1s.adapters.postgres.bot_image_search_repository import (
    DEFAULT_COMMANDS,
    ENGINES,
    BotImageSearchRepository,
)
from al1s.adapters.postgres.meme_settings import QqConnection
from al1s.meme_workshop.contracts import CommandSource
from al1s.meme_workshop.images import MAX_BYTES, MAX_PIXELS
from al1s.meme_workshop.media_fetch import read_media
from al1s.meme_workshop.onebot import OneBotClient, identity

COMMANDS = frozenset(DEFAULT_COMMANDS)
ENGINE_LABELS = {"lens": "Google Lens", "saucenao": "SauceNAO", "tracemoe": "trace.moe",
                 "iqdb": "IQDB", "baidu": "百度识图", "bing": "Bing", "yandex": "Yandex", "google": "Google 识图"}
RUNNER = Path(__file__).with_name("vendor") / "runner.mjs"
ERROR_REASONS = {
    "image_search_image_missing": "未收到图片",
    "image_search_reference_invalid": "引用消息不属于当前会话或不是单张图片",
    "image_search_image_invalid": "图片格式、大小或尺寸无效",
    "meme_media_source_rejected": "图片地址不属于允许的 QQ 来源",
    "meme_media_unavailable": "无法下载 QQ 图片",
    "meme_media_size": "图片为空或超过大小限制",
    "onebot_operation_unknown": "QQ 接口响应未知",
    "onebot_operation_rejected": "QQ 接口拒绝请求",
    "image_search_runtime_unavailable": "搜图运行环境不可用",
    "image_search_output_too_large": "搜图进程响应超过大小限制",
    "image_search_output_invalid": "搜图进程响应格式无效",
    "image_search_runner_failed": "搜图进程执行失败",
}


def _safe_runner_fields(data: object) -> dict[str, Any]:
    if not isinstance(data, dict):
        return {}
    result: dict[str, Any] = {}
    for source, target, pattern in (
        ("exception", "异常类型", r"[A-Za-z][A-Za-z0-9]{0,39}"),
        ("code", "底层错误码", r"[A-Za-z][A-Za-z0-9_]{0,39}"),
        ("frame", "代码位置", r"(?:runner|engine|safe-fetch)\.mjs:\d{1,5}:\d{1,5}"),
    ):
        value = data.get(source)
        if isinstance(value, str) and re.fullmatch(pattern, value):
            result[target] = value
    status = data.get("status")
    if type(status) is int and 100 <= status <= 599:
        result["HTTP状态"] = status
    message = data.get("message")
    if isinstance(message, str) and re.fullmatch(
        r"(?:Cannot read properties of (?:undefined|null) "
        r"\(reading '[A-Za-z_$][A-Za-z0-9_$]{0,39}'\)"
        r"|[A-Za-z_$][A-Za-z0-9_.$]{0,60} is not a function|fetch failed|Invalid URL"
        r"|The operation was aborted|Unexpected end of JSON input)",
        message,
    ):
        result["异常信息"] = message
    exit_code = data.get("exit_code")
    if type(exit_code) is int and -255 <= exit_code <= 255:
        result["退出码"] = exit_code
    return result


def _error_fields(error: BaseException) -> dict[str, Any]:
    code = error.args[0] if error.args and isinstance(error.args[0], str) else ""
    fields: dict[str, Any] = {"错误类型": type(error).__name__}
    if code in ERROR_REASONS:
        fields.update({"错误码": code, "原因": ERROR_REASONS[code]})
    elif isinstance(error, TimeoutError):
        fields.update({"错误码": "image_search_timeout", "原因": "等待超时"})
    else:
        fields.update({"错误码": "image_search_unexpected", "原因": "发生未分类异常"})
    if len(error.args) > 1:
        fields.update(_safe_runner_fields(error.args[1]))
    cause = error.__cause__
    if cause is not None:
        fields["底层异常类型"] = type(cause).__name__
        status = getattr(cause, "code", None)
        if type(status) is int and 100 <= status <= 599:
            fields["HTTP状态"] = status
    nested = getattr(cause, "reason", None)
    if isinstance(nested, BaseException):
        fields["网络异常类型"] = type(nested).__name__
    for candidate in (error, cause, nested):
        number = getattr(candidate, "errno", None)
        if type(number) is int:
            fields["系统错误号"] = number
            break
    return fields


def parse_event(
    event: object,
    commands: Collection[str] = COMMANDS,
) -> tuple[CommandSource, str, str | None, str | None, str | None, str] | None:
    if not isinstance(event, dict) or event.get("post_type") != "message":
        return None
    kind, parts = event.get("message_type"), event.get("message")
    sender, own = identity(event.get("user_id")), identity(event.get("self_id"))
    target = identity(event.get("group_id")) if kind == "group" else sender
    message_id, timestamp = event.get("message_id"), event.get("time")
    now = int(time.time())
    if (
        kind not in {"group", "private"}
        or not sender
        or not own
        or sender == own
        or not target
        or isinstance(message_id, bool)
        or not isinstance(message_id, (int, str))
        or not re.fullmatch(r"-?[0-9]{1,64}", str(message_id))
        or type(timestamp) is not int
        or timestamp < now - 300
        or timestamp > now + 60
        or not isinstance(parts, list)
        or len(parts) > 128
    ):
        return None
    text, images, replies, mentions = [], [], [], []
    for part in parts:
        if not isinstance(part, dict) or not isinstance(part.get("data"), dict):
            return None
        data, kind_part = part["data"], part.get("type")
        if kind_part == "text":
            if not isinstance(data.get("text"), str) or len(data["text"]) > 16384:
                return None
            text.append(data["text"])
        elif kind_part == "image":
            images.append(data.get("url") or data.get("file"))
        elif kind_part == "reply":
            replies.append(data.get("id"))
        elif kind_part == "at":
            mentions.append(identity(data.get("qq")))
    command = unicodedata.normalize("NFKC", "".join(text)).strip().casefold()
    if command not in commands:
        return None
    if mentions and own not in mentions:
        return None
    source = CommandSource(
        message_id=str(message_id),
        scope_kind="qq_group" if kind == "group" else "qq_private",
        target_id=target,
        sender_id=sender,
    )
    if len(images) > 1 or len(replies) > 1:
        return source, own, None, None, "请只发送或引用一张图片。", command
    image = images[0] if images else None
    reply = replies[0] if replies and not image else None
    if image is not None and (not isinstance(image, str) or len(image) > 2048):
        return source, own, None, None, "无法读取这张图片。", command
    if reply is not None and (
        isinstance(reply, bool)
        or not isinstance(reply, (int, str))
        or not re.fullmatch(r"-?[0-9]{1,64}", str(reply))
    ):
        return source, own, None, None, "无法读取引用的图片。", command
    return source, own, image, str(reply) if reply is not None else None, None, command


async def image_bytes(
    client: OneBotClient, source: CommandSource, reference: str | None, reply_id: str | None
) -> tuple[bytes, str]:
    if reference is None and reply_id:
        message = await asyncio.wait_for(
            asyncio.to_thread(
                client.post,
                "get_msg",
                {
                    "message_id": int(reply_id),
                },
            ),
            timeout=6,
        )
        if not isinstance(message, dict):
            raise ValueError("image_search_reference_invalid")
        if source.scope_kind == "qq_group":
            same_scope = (
                message.get("message_type") == "group"
                and identity(message.get("group_id")) == source.target_id
            )
        else:
            same_scope = message.get("message_type") == "private" and source.target_id in {
                identity(message.get("user_id")),
                identity(message.get("target_id")),
                identity(message.get("peer_id")),
            }
        segments = message.get("message")
        if not same_scope or not isinstance(segments, list) or len(segments) > 128:
            raise ValueError("image_search_reference_invalid")
        images = [
            p
            for p in segments
            if isinstance(p, dict) and p.get("type") == "image" and isinstance(p.get("data"), dict)
        ]
        if len(images) != 1:
            raise ValueError("image_search_reference_invalid")
        reference = images[0]["data"].get("url") or images[0]["data"].get("file")
    if not isinstance(reference, str) or not reference or len(reference) > 2048:
        raise ValueError("image_search_image_missing")
    data = await asyncio.wait_for(asyncio.to_thread(read_media, reference), timeout=8)
    return normalize_search_image(data)


def normalize_search_image(data: bytes) -> tuple[bytes, str]:
    if not data or len(data) > MAX_BYTES:
        raise ValueError("image_search_image_invalid")
    try:
        with Image.open(BytesIO(data), formats=["PNG", "JPEG", "WEBP", "GIF"]) as image:
            width, height = image.size
            if min(width, height) < 1 or max(width, height) > 4096 or width * height > MAX_PIXELS:
                raise ValueError("image_search_image_invalid")
            image.seek(0)
            image.load()
            if image.format in {"PNG", "JPEG"} and getattr(image, "n_frames", 1) == 1:
                return data, "image/png" if image.format == "PNG" else "image/jpeg"
            output = BytesIO()
            image.convert("RGB").save(output, format="PNG")
            if output.tell() > MAX_BYTES:
                raise ValueError("image_search_image_invalid")
            return output.getvalue(), "image/png"
    except (OSError, SyntaxError, Image.DecompressionBombError) as error:
        raise ValueError("image_search_image_invalid") from error


def format_result(result: dict[str, Any]) -> str:
    text = result.get("text")
    if not isinstance(text, str) or not text:
        raise ValueError("image_search_output_invalid")
    return text


async def run_search(data: bytes, mime_type: str, settings: dict[str, Any]) -> dict[str, Any]:
    engines = [name for name in ENGINES if settings[f"{name}_enabled"]]
    browser_sources = {name for name in engines if name in {"lens", "google", "baidu", "bing", "yandex"}}
    request = json.dumps(
        {
            "image": base64.b64encode(data).decode("ascii"),
            "mime_type": mime_type,
            "engines": engines,
            "max_results": settings["max_results"],
            "strict_consensus": settings["strict_consensus"],
        }
    ).encode()
    temporary = tempfile.mkdtemp(prefix="al1s-image-search-")
    process = None
    try:
        options: dict[str, Any] = {"start_new_session": True} if os.name == "posix" else {}
        privilege_args: list[str] = []
        if os.name == "posix" and os.geteuid() == 0:
            import pwd

            account = pwd.getpwnam("nobody")
            os.chown(temporary, account.pw_uid, account.pw_gid)
            privilege_args = [
                "--reuid",
                str(account.pw_uid),
                "--regid",
                str(account.pw_gid),
                "--clear-groups",
            ]
        env = {
            "PATH": os.environ.get("PATH", "/usr/local/bin:/usr/bin:/bin"),
            "HOME": temporary,
            "TMPDIR": temporary,
            "NODE_USE_ENV_PROXY": "1",
            "NO_PROXY": "localhost,127.0.0.1,::1",
        }
        for name in ("HTTP_PROXY", "HTTPS_PROXY", "SSL_CERT_FILE", "NODE_EXTRA_CA_CERTS"):
            if os.environ.get(name):
                env[name] = os.environ[name]
        node = shutil.which("node")
        if not node or not RUNNER.is_file():
            raise ValueError("image_search_runtime_unavailable")
        command = [node, str(RUNNER)]
        if os.name == "posix":
            setpriv = shutil.which("setpriv")
            if not setpriv:
                raise ValueError("image_search_runtime_unavailable")
            command = [setpriv, *privilege_args, "--no-new-privs", *command]
        process = await asyncio.create_subprocess_exec(
            *command,
            stdin=asyncio.subprocess.PIPE,
            stdout=asyncio.subprocess.PIPE,
            stderr=asyncio.subprocess.DEVNULL,
            env=env,
            **options,
        )
        output, _ = await asyncio.wait_for(process.communicate(request), timeout=max(150, 45 * (len(browser_sources) + 1) + 30))
        if len(output) > 1024 * 1024:
            raise ValueError("image_search_output_too_large")
        try:
            result = json.loads(output)
        except (UnicodeDecodeError, json.JSONDecodeError) as error:
            raise ValueError(
                "image_search_output_invalid", {"exit_code": process.returncode}
            ) from error
        if not isinstance(result, dict):
            raise ValueError("image_search_output_invalid", {"exit_code": process.returncode})
        if process.returncode != 0 or result.get("error"):
            diagnostic = result.get("diagnostic")
            details = diagnostic if isinstance(diagnostic, dict) else {}
            raise ValueError(
                "image_search_runner_failed", {**details, "exit_code": process.returncode}
            )
        return cast(dict[str, Any], result)
    finally:
        try:
            if process is not None:
                if os.name == "posix":
                    with contextlib.suppress(ProcessLookupError):
                        os.killpg(process.pid, signal.SIGTERM)
                elif process.returncode is None:
                    with contextlib.suppress(ProcessLookupError):
                        process.terminate()
                try:
                    if process.returncode is None:
                        with contextlib.suppress(TimeoutError):
                            await asyncio.wait_for(process.wait(), timeout=2)
                finally:
                    if os.name == "posix":
                        with contextlib.suppress(ProcessLookupError):
                            os.killpg(process.pid, signal.SIGKILL)
                    elif process.returncode is None:
                        with contextlib.suppress(ProcessLookupError):
                            process.kill()
        finally:
            shutil.rmtree(temporary)


class ImageSearchService:
    def __init__(self, repository: BotImageSearchRepository) -> None:
        self.repository = repository
        self.log = structlog.get_logger()
        self._identities: dict[UUID, tuple[OneBotClient, str]] = {}
        self._cooldowns: dict[tuple[UUID, str, str, str], float] = {}
        self._running = asyncio.Semaphore(1)
        self._refresh_lock = asyncio.Lock()
        self._commands: dict[UUID, frozenset[str]] = {}

    async def refresh(self) -> list[QqConnection]:
        async with self._refresh_lock:
            rows = await asyncio.to_thread(self.repository.qq_connections)
            commands = await asyncio.to_thread(self.repository.command_snapshots)
            self._commands = commands
            return rows

    def matches(self, service_id: UUID, event: object) -> bool:
        return parse_event(event, self._commands.get(service_id, COMMANDS)) is not None


    async def test_engine(self, service_id: UUID, engine: str, data: bytes) -> dict[str, Any]:
        if engine not in ENGINES:
            raise ValueError("image_search_engine_invalid")
        if self._running.locked():
            raise ValueError("image_search_busy")
        async with self._running:
            settings = await asyncio.to_thread(self.repository.get_settings, service_id)
            if not settings["commands"][engine]:
                raise ValueError("image_search_engine_unconfigured")
            image, mime_type = await asyncio.to_thread(normalize_search_image, data)
            selected = {**settings, **{f"{name}_enabled": name == engine for name in ENGINES}}
            request_id = uuid4().hex[:12]
            self.log.info("AI 搜图测试开始", 调试编号=request_id, 引擎=ENGINE_LABELS[engine])
            try:
                result = await run_search(image, mime_type, selected)
            except asyncio.CancelledError:
                raise
            except Exception as error:
                self.log.warning("AI 搜图测试失败", 调试编号=request_id,
                                 引擎=ENGINE_LABELS[engine], **_error_fields(error))
                raise
            self._log_failures(result, request_id)
            self.log.info("AI 搜图测试完成", 调试编号=request_id, 引擎=ENGINE_LABELS[engine])
            return result


    def _log_failures(self, result: dict[str, Any], request_id: str, *, stage="引擎结果") -> None:
        for failure in result.get("failures", [])[:8]:
            engine = failure.get("engine")
            if engine not in ENGINE_LABELS:
                continue
            reason = str(failure.get("reason", "请求失败"))
            known_reasons = {
                "需要服务商验证", "服务商限流", "请求超时", "浏览器启动失败",
                "连接失败", "请求失败", "服务商排队中", "图片超出服务商限制",
                "未找到图片上传入口",
                "空结果",
            }
            self.log.warning(
                "AI 搜图引擎失败", 调试编号=request_id, 阶段=stage,
                引擎=ENGINE_LABELS[engine],
                原因=reason
                if reason in known_reasons or re.fullmatch(r"服务商返回 HTTP [1-5]\d{2}", reason)
                else "请求失败",
                **_safe_runner_fields(failure),
            )

    async def _identity(
        self, service_id: UUID, client: OneBotClient, request_id: str
    ) -> str | None:
        cached = self._identities.get(service_id)
        if cached is not None and cached[0] is client:
            return cached[1]
        try:
            result = await asyncio.wait_for(
                asyncio.to_thread(client.post, "get_login_info", {}), timeout=6
            )
            own = identity(result.get("user_id"))
        except (OSError, ValueError, TimeoutError) as error:
            self.log.warning(
                "AI 搜图失败", 调试编号=request_id, 阶段="QQ身份校验", **_error_fields(error)
            )
            return None
        if own:
            self._identities[service_id] = (client, own)
        else:
            self.log.warning(
                "AI 搜图失败",
                调试编号=request_id,
                阶段="QQ身份校验",
                错误码="image_search_identity_unavailable",
                原因="QQ 未返回有效身份",
            )
        return own

    async def _reply(
        self, client: OneBotClient, source: CommandSource, text: str, request_id: str
    ) -> None:
        try:
            await asyncio.wait_for(asyncio.to_thread(client.send, source, text), timeout=7)
        except (OSError, ValueError, TimeoutError) as error:
            self.log.warning(
                "AI 搜图 QQ 回复结果未知",
                调试编号=request_id,
                阶段="QQ回复",
                **_error_fields(error),
            )

    async def accept(self, row: QqConnection, client: OneBotClient, event: object) -> bool:
        parsed = parse_event(event, self._commands.get(row.service_id, COMMANDS))
        if parsed is None:
            return False
        source, own, reference, reply_id, input_error, command = parsed
        request_id = uuid4().hex[:12]
        try:
            settings = await asyncio.to_thread(self.repository.allowed, row.service_id, source)
        except Exception as error:
            self.log.error(
                "AI 搜图异常", 调试编号=request_id, 阶段="权限检查", **_error_fields(error)
            )
            raise
        if not settings or settings["event_ws_url"] != row.event_url:
            return True
        selected = {engine for engine in ENGINES
                    if settings[f"{engine}_enabled"] and command in settings["commands"][engine]}
        if not selected:
            return True
        settings = {**settings, **{f"{engine}_enabled": engine in selected for engine in ENGINES}}
        current_identity = await self._identity(row.service_id, client, request_id)
        if current_identity != own:
            if current_identity is not None:
                self.log.warning(
                    "AI 搜图失败",
                    调试编号=request_id,
                    阶段="QQ身份校验",
                    错误码="image_search_identity_mismatch",
                    原因="QQ 连接身份不一致",
                )
            return True
        try:
            claimed = await asyncio.to_thread(self.repository.claim, row.service_id, source)
        except Exception as error:
            self.log.error(
                "AI 搜图异常", 调试编号=request_id, 阶段="重复检查", **_error_fields(error)
            )
            raise
        if not claimed:
            return True
        if input_error:
            self.log.warning(
                "AI 搜图失败",
                调试编号=request_id,
                阶段="输入校验",
                错误码="image_search_input_invalid",
                原因=input_error,
            )
            await self._reply(client, source, input_error, request_id)
            return True
        if not reference and not reply_id:
            self.log.warning(
                "AI 搜图失败",
                调试编号=request_id,
                阶段="输入校验",
                错误码="image_search_image_missing",
                原因=ERROR_REASONS["image_search_image_missing"],
            )
            await self._reply(client, source, "请引用或同时发送一张图片。", request_id)
            return True
        key = (row.service_id, source.scope_kind, source.target_id, source.sender_id)
        now = time.monotonic()
        remaining = settings["cooldown_seconds"] - (now - self._cooldowns.get(key, 0))
        if key in self._cooldowns and remaining > 0:
            await self._reply(client, source, f"请在 {int(remaining) + 1} 秒后再试。", request_id)
            return True
        if self._running.locked():
            await self._reply(client, source, "正在处理其他搜图请求，请稍后再试。", request_id)
            return True
        if len(self._cooldowns) >= 2048:
            self._cooldowns.pop(min(self._cooldowns, key=lambda item: self._cooldowns[item]), None)
        self._cooldowns[key] = now
        async with self._running:
            stage = "图片读取"
            self.log.info("AI 搜图开始", 调试编号=request_id, 阶段=stage)
            try:
                data, mime_type = await image_bytes(client, source, reference, reply_id)
                stage = "权限复核"
                latest = await asyncio.to_thread(self.repository.allowed, row.service_id, source)
                if not latest or latest["event_ws_url"] != row.event_url:
                    return True
                await self._reply(client, source, "收到，开始找鸡", request_id)
                stage = "搜索进程"
                self.log.info("AI 搜图图片读取完成", 调试编号=request_id, 阶段=stage)
                result = await run_search(data, mime_type, settings)
                stage = "引擎结果"
                self._log_failures(result, request_id)
                stage = "权限复核"
                latest = await asyncio.to_thread(self.repository.allowed, row.service_id, source)
                if latest and latest["event_ws_url"] == row.event_url:
                    stage = "结果处理"
                    text = format_result(result)
                    self.log.info("AI 搜图搜索完成", 调试编号=request_id, 阶段=stage)
                    await self._reply(client, source, text, request_id)
            except asyncio.CancelledError:
                raise
            except (OSError, ValueError, TimeoutError, json.JSONDecodeError) as error:
                self.log.warning(
                    "AI 搜图失败", 调试编号=request_id, 阶段=stage, **_error_fields(error)
                )
                latest = await asyncio.to_thread(self.repository.allowed, row.service_id, source)
                if latest and latest["event_ws_url"] == row.event_url:
                    await self._reply(
                        client, source, "搜图失败，请检查图片或稍后重试。", request_id
                    )
            except Exception as error:
                self.log.error(
                    "AI 搜图异常", 调试编号=request_id, 阶段=stage, **_error_fields(error)
                )
                raise
        return True
