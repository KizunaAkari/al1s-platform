import json
import re
from typing import Annotated, Any, Literal, cast
from uuid import UUID

from fastapi import APIRouter, Header, HTTPException, Request
from pydantic import (
    BaseModel,
    ConfigDict,
    Field,
    StrictBool,
    ValidationError,
)
from starlette.concurrency import run_in_threadpool

router = APIRouter(prefix="/bots/ai/image-search/{service_id}")


class SettingsWrite(BaseModel):
    model_config = ConfigDict(extra="forbid")
    enabled: StrictBool
    allow_private: StrictBool
    event_ws_url: str | None = Field(default=None, max_length=1024)
    lens_enabled: StrictBool
    saucenao_enabled: StrictBool
    tracemoe_enabled: StrictBool
    iqdb_enabled: StrictBool | None = None
    baidu_enabled: StrictBool | None = None
    bing_enabled: StrictBool | None = None
    yandex_enabled: StrictBool | None = None
    google_enabled: StrictBool | None = None
    strict_consensus: StrictBool
    max_results: int = Field(strict=True, ge=1, le=10)
    cooldown_seconds: int = Field(strict=True, ge=0, le=3600)
    groups: list[str] = Field(max_length=100)
    commands: dict[str, list[str]] | None = None


def _version(value: str) -> int:
    if not re.fullmatch(r'(?:"[0-9]{1,10}"|[0-9]{1,10})', value):
        raise HTTPException(400, "image_search_version_invalid")
    result = int(value.strip('"'))
    if result > 2**31 - 1:
        raise HTTPException(400, "image_search_version_invalid")
    return result


def _error(error: ValueError) -> HTTPException:
    code = str(error)
    if code == "qq_bot_not_found":
        return HTTPException(404, code)
    if code in {"image_search_settings_conflict", "idempotency_conflict"}:
        return HTTPException(409, code)
    if code == "image_search_busy":
        return HTTPException(409, code)
    if code == "image_search_runtime_unavailable":
        return HTTPException(503, code)
    return HTTPException(
        422, code if re.fullmatch(r"[a-z0-9_]{1,80}", code) else "image_search_settings_invalid"
    )


@router.get("/settings")
async def settings(service_id: UUID, request: Request) -> dict[str, Any]:
    try:
        result = await run_in_threadpool(
            request.app.state.image_search_repository.get_settings, service_id
        )
        worker = request.app.state.image_search_worker
        result["connection"] = (
            "disabled"
            if not result["enabled"]
            else worker.drawing_connection_status(service_id, result["event_ws_url"])
            if worker is not None
            else "unavailable"
        )
        return cast(dict[str, Any], result)
    except ValueError as error:
        raise _error(error) from error


@router.post("/test/{engine}")
async def test_engine(
    service_id: UUID, engine: Literal["lens", "saucenao", "tracemoe", "iqdb", "baidu", "bing", "yandex", "google"], request: Request
) -> dict[str, Any]:
    body = bytearray()
    async for chunk in request.stream():
        if len(body) + len(chunk) > 8 * 1024 * 1024:
            raise HTTPException(413, "测试图片不能超过 8 MiB。")
        body.extend(chunk)
    worker = request.app.state.image_search_worker
    if worker is None:
        raise HTTPException(503, "image_search_runtime_unavailable")
    try:
        return cast(dict[str, Any], await worker.test_image_search(service_id, engine, bytes(body)))
    except ValueError as error:
        if error.args and error.args[0] in {"image_search_runner_failed", "image_search_output_invalid", "image_search_output_too_large"}:
            raise HTTPException(502, error.args[0]) from error
        raise _error(error) from error
    except TimeoutError as error:
        raise HTTPException(504, "image_search_timeout") from error
    except OSError as error:
        raise HTTPException(502, "image_search_runner_failed") from error


@router.put("/settings")
async def save_settings(
    service_id: UUID,
    request: Request,
    if_match: Annotated[str, Header(alias="If-Match", max_length=20)],
    operation: Annotated[str, Header(alias="Idempotency-Key", min_length=1, max_length=128)],
) -> dict[str, Any]:
    body = bytearray()
    async for chunk in request.stream():
        if len(body) + len(chunk) > 32768:
            raise HTTPException(413, "搜图设置超过大小限制。")
        body.extend(chunk)
    try:
        data = SettingsWrite.model_validate(json.loads(body))
    except (ValueError, TypeError, ValidationError):
        raise HTTPException(422, "搜图设置格式无效。") from None
    try:
        result = await run_in_threadpool(
            request.app.state.image_search_repository.save_settings,
            service_id,
            data.model_dump(exclude={name for name in ("commands", "iqdb_enabled", "baidu_enabled", "bing_enabled", "yandex_enabled", "google_enabled") if getattr(data, name) is None}),
            expected_version=_version(if_match),
            operation_id=operation,
        )
        worker = request.app.state.image_search_worker
        if worker is not None:
            await worker.refresh_image_search()
        return cast(dict[str, Any], result)
    except ValueError as error:
        raise _error(error) from error
