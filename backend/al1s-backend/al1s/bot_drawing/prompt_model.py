import asyncio
import inspect
import json
import logging

from al1s.bot_ai.drawing_inference import decode_wish
from al1s.bot_ai.model_provider import ModelProvider
from al1s.bot_ai.provider_clients import create_client


QWEN_EDIT_GUIDANCE = "给 Qwen 图像编辑写简明的自然语言指令，沿用用户的语言。明确改哪里、改成什么以及保留什么；你只看到文字，不要猜测参考图内容。"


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

    async def _generate(self, config, secret, system, messages, *, json_output=False):
        client = None
        async with self._slots:
            try:
                client = self.client_factory(config, secret)
                provider = self.provider_factory(config.adapter_kind, config.model_id, client)
                response = await asyncio.wait_for(provider.generate(system,
                    messages, (), json_output=json_output), timeout=15)
            except TimeoutError as error:
                raise ValueError("drawing_llm_timeout") from error
            except Exception as error:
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
                             refinement=False, guidance=""):
        if intent.mode != "wish" or not isinstance(workflow_name, str) or len(workflow_name) > 32:
            raise ValueError("drawing_wish_invalid")
        config, secret = await asyncio.to_thread(self.repository.prompt_credentials, service_id, profile_id, revision)
        system = ("根据用户许愿整理适合当前已选工作流的正面和负面提示词；保留用户的条件，"
                  "明确不要或排除的条件放入负面。工作流已固定，不能选择或增加LoRA、模型或节点。"
                  '仅返回JSON：{"positive":"...","negative":"..."}，不要调用工具。')
        if refinement:
            system += ("本次只处理第二阶段的 SDXL 图生图补全。输入是用户的补全要求，也可能已经是标签。"
                       "将希望在最终画面看到的内容整理为简洁的英文 SDXL 提示词，保留明确指定的颜色、"
                       "主体、构图和已有标签。仅将用户明确排除的内容放入 negative；没有则留空。"
                       "不要虚构参考图的内容，不要输出阶段标记。")
        elif guidance:
            system += guidance
        if refinement or guidance:
            system += ("当请求涉及蔚蓝档案（Blue Archive）时，保留角色、学校、服装版本，以及给出的光环几何、"
                       "颜色、校徽图案和佩戴位置。未知的细节不要编造；图生图要求保留时以参考图为准。"
                       "其他题材不要主动添加光环或校徽。按原要求保留手势、抓握、遮挡、鞋袜和裁切；"
                       "只有可见的手足才需交代，不强行露手、赤脚或改成全身构图。")
        request = {"text": user_text, "workflow": workflow_name, "available_lora_aliases": aliases}
        response = await self._generate(config, secret, system,
            [{"role": "user", "content": json.dumps(request, ensure_ascii=False)}], json_output=True)
        if not isinstance(response, dict) or response.get("tool_calls"):
            raise ValueError("drawing_wish_invalid")
        raw_positive, raw_negative = decode_wish(response.get("text"))
        positive, negative = decode_wish(response.get("text"), intent.negative)
        return positive, negative, {"positive": raw_positive, "negative": raw_negative}

    async def test_model(self, service_id, profile_id):
        catalog = await asyncio.to_thread(self.repository.list_prompt_models, service_id)
        profile = next((item for item in catalog["items"] if item["id"] == str(profile_id)), None)
        if profile is None:
            raise ValueError("drawing_prompt_not_found")
        config, secret = await asyncio.to_thread(self.repository.prompt_credentials,
                                                  service_id, profile_id, profile["revision"])
        try:
            response = await self._generate(config, secret, "连接测试", [{"role": "user", "content": "请回复 OK"}])
        except ValueError:
            return {"state": "failed", "message": "连接测试失败，请检查模型配置和网络。"}
        success = isinstance(response, dict) and bool(response.get("text"))
        return {"state": "success" if success else "failed",
                "message": "连接测试通过。" if success else "模型未返回文本。"}
