import asyncio
import hashlib
import inspect
import json
import logging
import re
import time
import unicodedata
from uuid import UUID

from al1s.bot_ai.drawing_inference import DrawingInputError, decode_wish
from al1s.bot_ai.model_provider import ModelProvider
from al1s.bot_ai.provider_clients import create_client


QWEN_EDIT_GUIDANCE = (
    "给 Qwen 图像编辑写简明的自然语言指令，沿用用户的语言。"
    "positive 必须独立说清要做的每个编辑动作、作用对象和保留项。"
    "去掉、擦除、替换、添加都是要执行的动作，完整写在 positive 里；"
    "把“不要改变某处”表达为“保持该处原样”。不要从这些指令推导 negative。"
    "negative 只填写用户另外明确指定的负向条件，否则返回空字符串。"
    '例如“移除桌上的花瓶，不要改变桌面颜色”应返回'
    '{"positive":"移除桌上的花瓶，保持桌面原有颜色","negative":""}。'
    "你只看到文字，不要猜测参考图内容。"
)

_HAN = re.compile(r"[\u3400-\u4dbf\u4e00-\u9fff\uf900-\ufaff\U00020000-\U0002ee5f\U00030000-\U000323af]")
_QUOTED = re.compile(r'''“[^”\n]+”|「[^」\n]+」|『[^』\n]+』|‘[^’\n]+’|"[^"\n]+"|(?<!\w)'[^'\n]+'(?!\w)''')
_QUALITY_TAG = re.compile(r"\b(?:masterpiece|best quality)\b", re.IGNORECASE)
_SAFE_LOG_TOKEN = re.compile(r"^[A-Za-z0-9_.:/-]{1,160}$")


def _safe_log_token(value, fallback="unknown"):
    value = str(value) if value is not None else ""
    return value if _SAFE_LOG_TOKEN.fullmatch(value) else fallback


def _safe_log_id(value):
    try:
        return str(UUID(str(value)))
    except (ValueError, TypeError, AttributeError):
        return "unknown"


def _prompt_event(task_id, stage, event, *, warning=False, **fields):
    record = {"event": event, "level": "warning" if warning else "info", "component": "prompt_api",
              "task_id": _safe_log_id(task_id),
              "stage": stage if stage in {"edit", "refine", "wish", "connection_test"} else "unknown", **fields}
    for field in ("request_id_present", "server_hint", "status_history", "queue_wait_ms", "profile_id",
                  "model_hash", "exception_chain", "content_present", "refusal_present", "finish_reason"):
        if len(json.dumps(record, ensure_ascii=True, separators=(",", ":"))) <= 480:
            break
        record.pop(field, None)
    logging.getLogger(__name__).log(logging.WARNING if warning else logging.INFO,
                                    json.dumps(record, ensure_ascii=True, separators=(",", ":")))


def _attach_http_trace(client, state):
    try:
        transport = getattr(client, "_client", None)
        hooks = getattr(transport, "event_hooks", None)
    except Exception:
        return
    if not isinstance(hooks, dict) or not isinstance(hooks.get("request"), list) or not isinstance(hooks.get("response"), list):
        return

    async def trace(name, _info):
        try:
            if isinstance(name, str) and re.fullmatch(r"[a-z0-9_.]{1,96}", name):
                if any(part in name for part in ("connect_tcp", "connect_unix_socket", "start_tls",
                        "send_request_headers", "send_request_body", "receive_response_headers", "receive_response_body")):
                    state["phase"] = name
        except Exception:
            pass

    async def request_hook(request):
        try:
            state["attempts"] += 1
            state["phase"] = "request_started"
            state["http_status"] = None
            state["server_hint"] = None
            state["request_id_present"] = False
            if request.extensions.get("trace") is None:
                request.extensions["trace"] = trace
        except Exception:
            pass

    async def response_hook(response):
        try:
            state["http_status"] = response.status_code if type(response.status_code) is int else None
            if state["http_status"] is not None and len(state["status_history"]) < 4:
                state["status_history"].append(state["http_status"])
            server = response.headers.get("server", "").casefold()
            state["server_hint"] = next((name for name in ("cloudflare", "nginx", "envoy") if name in server),
                                        "other" if server else None)
            state["request_id_present"] = bool(response.headers.get("x-request-id"))
            state["phase"] = "response_headers_received"
        except Exception:
            pass

    hooks["request"].append(request_hook)
    hooks["response"].append(response_hook)


def _provider_error(error, state):
    chain, seen, current, internal_reason = [], set(), error, None
    codes = {"ai_proxy_unavailable": "proxy_unavailable", "ai_proxy_credentials_unsupported": "proxy_config_invalid",
             "ai_provider_unconfigured": "provider_unconfigured", "ai_provider_network_invalid": "network_config_invalid",
             "ai_provider_adapter_invalid": "provider_adapter_invalid", "ai_model_response_invalid": "provider_response_invalid",
             "ai_model_tool_invalid": "provider_tool_response_invalid"}
    for _ in range(6):
        if current is None or id(current) in seen:
            break
        seen.add(id(current))
        chain.append(type(current).__name__)
        if isinstance(current, ValueError) and str(current) in codes:
            internal_reason = codes[str(current)]
        status = getattr(current, "status_code", None)
        if type(status) is int and 100 <= status <= 599:
            state["http_status"] = status
        current = getattr(current, "__cause__", None) or getattr(current, "__context__", None)
    names = set(chain)
    if internal_reason:
        reason = internal_reason
    elif "ProxyError" in names:
        reason = "proxy_error"
    elif names & {"ConnectTimeout", "ConnectError", "ConnectionRefusedError", "gaierror"}:
        reason = "connect_failure"
    elif names & {"ReadTimeout", "ReadError", "RemoteProtocolError", "ConnectionResetError"}:
        reason = "response_transport_failure"
    elif state.get("http_status") is not None:
        reason = "http_response"
    else:
        reason = "provider_or_transport_error"
    return reason, [_safe_log_token(name) for name in chain]


def _provider_metadata(provider):
    metadata = getattr(provider, "last_response_diagnostics", None)
    if not isinstance(metadata, dict):
        return {}
    result = {}
    finish = metadata.get("finish_reason")
    if isinstance(finish, str) and finish in {"stop", "length", "content_filter", "tool_calls", "function_call",
                                               "completed", "incomplete", "failed", "cancelled", "other"}:
        result["finish_reason"] = finish
    for name in ("refusal_present", "content_present"):
        value = metadata.get(name)
        if value is None or type(value) is bool:
            result[name] = value
    return result


def _comparison_key(text):
    return "".join(c for c in text.casefold() if c.isalnum())


def _descriptive_text(text, source):
    """Exclude user-supplied literal text and quoted names when checking the description."""
    text = unicodedata.normalize("NFKC", text)
    for match in _QUOTED.finditer(source):
        literal = match[0][1:-1]
        if _HAN.search(literal):
            text = text.replace(literal, " ")

    def keep_description(match):
        literal = match[0][1:-1].strip()
        if _HAN.search(literal) and literal in source and _comparison_key(literal) != _comparison_key(source):
            return " "
        return match[0]

    return _QUOTED.sub(keep_description, text)


def local_prompt_guidance(workflow):
    nodes = workflow.source_graph.values()
    if workflow.kind == "image_edit":
        if workflow.bindings.secondary_positive:
            return "本次未分段，两段共用正面词。用简洁的英文先写编辑动作，再描述改完后的可见状态，保留用户指定的不变部分。"
        return QWEN_EDIT_GUIDANCE
    if any(n["class_type"] == "CLIPLoader" and n["inputs"].get("type") in {"krea2", "moss_image"} for n in nodes):
        return "用紧凑的英文自然语言描述主体、属性归属、动作、空间关系和取景。优先写用户指定的细节；不要改写成标签堆或自行添加风格。"
    if any(n["class_type"] == "CheckpointLoaderSimple" for n in nodes):
        return "为 SDXL 写简洁的英文视觉标签，角色名和作品在前，其次是服装、动作、属性归属和构图。保留专有名词，不自行添加质量分数或 LoRA 触发词。"
    return ""


class DrawingPromptModel:
    def __init__(self, repository, *, client_factory=create_client, provider_factory=ModelProvider):
        self.repository = repository
        self.client_factory = client_factory
        self.provider_factory = provider_factory
        self._slots = asyncio.Semaphore(2)

    async def _generate(self, config, secret, system, messages, *, timeout, json_output=False,
                        task_id=None, stage="connection_test", profile_id=None):
        client = provider = None
        queued = time.monotonic()
        async with self._slots:
            started = time.monotonic()
            state = {"phase": "client_setup", "attempts": 0, "http_status": None, "status_history": [],
                     "server_hint": None, "request_id_present": False}
            model_id = getattr(config, "model_id", None)
            model_hash = hashlib.sha256(model_id.encode("utf8", "replace")).hexdigest()[:12] if isinstance(model_id, str) else "unknown"
            network = getattr(config, "network_mode", None)
            fields = {"profile_id": _safe_log_id(profile_id), "model_hash": model_hash,
                      "network": network if isinstance(network, str) and network in {"direct", "proxy"} else "unknown",
                      "queue_wait_ms": round((started - queued) * 1000)}
            try:
                client = self.client_factory(config, secret)
                _attach_http_trace(client, state)
                provider = self.provider_factory(config.adapter_kind, config.model_id, client)
                response = await asyncio.wait_for(provider.generate(system,
                    messages, (), json_output=json_output), timeout=timeout)
                _prompt_event(task_id, stage, "drawing_prompt_api_completed", **fields, **state, **_provider_metadata(provider),
                              elapsed_ms=round((time.monotonic() - started) * 1000))
            except TimeoutError as error:
                _prompt_event(task_id, stage, "drawing_prompt_api_timeout", warning=True, **fields, **state, **_provider_metadata(provider),
                              reason="overall_deadline", elapsed_ms=round((time.monotonic() - started) * 1000))
                raise ValueError("drawing_llm_timeout") from error
            except Exception as error:
                reason, chain = _provider_error(error, state)
                _prompt_event(task_id, stage, "drawing_prompt_api_failed", warning=True, **fields, **state, **_provider_metadata(provider),
                              reason=reason, exception_chain=chain,
                              elapsed_ms=round((time.monotonic() - started) * 1000))
                logging.getLogger(__name__).warning("drawing_llm_provider_failed:%s", type(error).__name__)
                raise ValueError("drawing_llm_provider_error") from error
            finally:
                if client is not None:
                    closer = getattr(client, "aclose", None) or getattr(client, "close", None)
                    if closer:
                        result = closer()
                        if inspect.isawaitable(result):
                            try:
                                await asyncio.wait_for(result, timeout=2)
                            except (TimeoutError, OSError):
                                logging.getLogger(__name__).warning("drawing_llm_close_failed")
        return response

    async def expand_drawing(self, service_id, profile_id, revision, user_text, intent, *, workflow_name, aliases,
                             refinement=False, guidance="", task_id=None, stage=None):
        stage = stage or ("refine" if refinement else "edit" if guidance else "wish")
        if intent.mode != "wish" or not isinstance(workflow_name, str) or len(workflow_name) > 32:
            raise ValueError("drawing_wish_invalid")
        config, secret = await asyncio.to_thread(self.repository.prompt_credentials, service_id, profile_id, revision)
        system = ("根据用户许愿整理适合当前已选工作流的正面和负面提示词。"
                  "positive 写用户想得到的画面和要求执行的动作；negative 写用户明确指定要避免的成图特征。"
                  "保留用户的条件。工作流已固定，不能选择或增加LoRA、模型或节点。"
                  '仅返回JSON：{"positive":"...","negative":"..."}，不要调用工具。')
        if refinement:
            system += ("本次只处理第二阶段的 SDXL 图生图补全。输入是用户的补全要求，也可能已经是标签。"
                       "将希望在最终画面看到的内容整理为简洁的英文 SDXL 提示词，保留明确指定的颜色、"
                       "主体、构图和已有标签。仅将用户明确排除的内容放入 negative；没有则留空。"
                       "视觉描述和负向标签都用英文。需要原样保留的中文专名或画面文字可加双引号。"
                       "不要虚构参考图的内容，不要输出阶段标记。")
        elif guidance:
            system += guidance
        if refinement or guidance:
            system += ("当请求涉及蔚蓝档案（Blue Archive）时，保留角色、学校、服装版本，以及给出的光环几何、"
                       "颜色、校徽图案和佩戴位置。未知的细节不要编造；图生图要求保留时以参考图为准。"
                       "其他题材不要主动添加光环或校徽。按原要求保留手势、抓握、遮挡、鞋袜和裁切；"
                       "只有可见的手足才需交代，不强行露手、赤脚或改成全身构图。")
        request = {"text": user_text, "workflow": workflow_name, "available_lora_aliases": aliases}
        messages = [{"role": "user", "content": json.dumps(request, ensure_ascii=False)}]
        for attempt in range(2):
            response = await self._generate(config, secret, system, messages, timeout=30, json_output=True,
                                            task_id=task_id, stage=stage, profile_id=profile_id)
            try:
                if not isinstance(response, dict):
                    raise DrawingInputError("drawing_wish_invalid", "response_not_object")
                if response.get("tool_calls"):
                    raise DrawingInputError("drawing_wish_invalid", "unexpected_tool_call")
                raw_positive, raw_negative = decode_wish(response.get("text"))
            except DrawingInputError as error:
                _prompt_event(task_id, stage, "drawing_prompt_response_invalid", warning=True,
                              reason=_safe_log_token(error.reason), attempt=attempt + 1)
                raise
            if not refinement:
                break
            source = unicodedata.normalize("NFKC", user_text)
            positive_prose = _QUALITY_TAG.sub(" ", _descriptive_text(raw_positive, source))
            negative_prose = _descriptive_text(raw_negative, source)
            if attempt == 1:
                if (_HAN.search(positive_prose + negative_prose)
                        or not re.search(r"[a-zA-Z]", positive_prose)):
                    _prompt_event(task_id, stage, "drawing_prompt_response_invalid", warning=True,
                                  reason="refinement_not_english", attempt=attempt + 1)
                    raise ValueError("drawing_refinement_not_english")
                break
            source_key = _comparison_key(_QUALITY_TAG.sub(" ", _descriptive_text(source, source)))
            if not _HAN.search(source_key) or source_key not in (
                    _comparison_key(positive_prose), _comparison_key(negative_prose)):
                break
            system += ("上一次直接照抄了中文描述。请将原始要求翻译成简洁的英文 SDXL 标签，"
                       "保留原意和属性归属。只有需要原样保留的专名或画面文字可以用双引号保留中文。"
                       "仍只返回含 positive 和 negative 的 JSON 对象。")
        try:
            positive, negative = decode_wish(response.get("text"), intent.negative)
        except DrawingInputError as error:
            _prompt_event(task_id, stage, "drawing_prompt_response_invalid", warning=True,
                          reason=_safe_log_token(error.reason), attempt=attempt + 1)
            raise
        return positive, negative, {"positive": raw_positive, "negative": raw_negative}

    async def test_model(self, service_id, profile_id):
        catalog = await asyncio.to_thread(self.repository.list_prompt_models, service_id)
        profile = next((item for item in catalog["items"] if item["id"] == str(profile_id)), None)
        if profile is None:
            raise ValueError("drawing_prompt_not_found")
        config, secret = await asyncio.to_thread(self.repository.prompt_credentials,
                                                  service_id, profile_id, profile["revision"])
        try:
            response = await self._generate(config, secret, "连接测试", [{"role": "user", "content": "请回复 OK"}],
                                            timeout=15)
        except ValueError:
            return {"state": "failed", "message": "连接测试失败，请检查模型配置和网络。"}
        success = isinstance(response, dict) and bool(response.get("text"))
        return {"state": "success" if success else "failed",
                "message": "连接测试通过。" if success else "模型未返回文本。"}
