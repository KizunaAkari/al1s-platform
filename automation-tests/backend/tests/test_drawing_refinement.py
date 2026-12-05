import asyncio
import json
from types import SimpleNamespace
from unittest.mock import AsyncMock, MagicMock, Mock

import pytest

from al1s.adapters.postgres.bot_drawing_prompt import DrawingPromptRepository
from al1s.bot_ai.drawing_inference import explicit_stage_prompt, split_stage_prompt
from al1s.bot_drawing.contracts import InputBindings, OutputBinding, PortBinding
from al1s.bot_drawing.prompt_model import DrawingPromptModel
from al1s.bot_drawing.runner import DrawingTaskRunner
from al1s.bot_drawing.workflow import workflow_prompts


@pytest.mark.parametrize("text,expected", [
    ("保留瞳色/2加强纹理", ("保留瞳色", "加强纹理")),
    ("保留瞳色 /2加强纹理", ("保留瞳色", "加强纹理")),
    ("保留瞳色/2 加强纹理", ("保留瞳色", "加强纹理")),
    ("keep eyes /2 sharpen", ("keep eyes", "sharpen")),
    ("keep eyes/2sharpen", ("keep eyes", "sharpen")),
    ("保留瞳色\n/2\n加强纹理", ("保留瞳色", "加强纹理")),
    ("【编辑】保留瞳色/2加强纹理", ("保留瞳色", "加强纹理")),
    ("保留瞳色【补全】加强纹理", ("保留瞳色", "加强纹理")),
    ("/2加强纹理", ("", "加强纹理")),
    ("1/2、12/24、2026/2/3、/20、/2.5", None),
    ("https://example.org/a/2x?q=/2 路径 a/2/b.png", None),
    ("参考 x.com/2blue 和 example.org/art/2flowers", None),
    ("see www.example.org/a/2x /2sharpen", ("see www.example.org/a/2x", "sharpen")),
    ("保留图2 /2加强纹理", ("保留图2", "加强纹理")),
])
def test_refine_shortcut(text, expected):
    assert split_stage_prompt(text, allow_partial=True) == expected


@pytest.mark.parametrize("text", ["保留瞳色/2", "保留瞳色/2提亮/2锐化", "保留瞳色【补全】提亮/2锐化"])
def test_refine_shortcut_rejects_empty_or_duplicate_stage(text):
    with pytest.raises(ValueError, match="drawing_stage_invalid"):
        split_stage_prompt(text, allow_partial=True)


def test_shortcut_is_literal_outside_new_two_stage_input():
    for options in ({}, {"stored": True}):
        assert split_stage_prompt("keep/2sharpen", **options) is None


def test_only_connected_nonzero_optional_loader_can_supply_trigger_words():
    from al1s.bot_drawing.workflow import active_refinement_lora
    slot = "al1s_refine_lora"
    encoders = {"secondary_positive": {"node_id": "pos"}, "secondary_negative": {"node_id": "neg"}}
    loader = {"class_type": "LoraLoader", "inputs": {"lora_name": "ribbon.safetensors", "strength_model": 0, "strength_clip": 0.6}}
    graph = {slot: loader, "pos": {"class_type": "CLIPTextEncode", "inputs": {"clip": [slot, 1]}},
        "neg": {"class_type": "CLIPTextEncode", "inputs": {"clip": [slot, 1]}},
        "sampler": {"class_type": "KSampler", "inputs": {"positive": ["pos", 0], "negative": ["neg", 0], "model": [slot, 0]}}}
    assert active_refinement_lora(graph, encoders) == "ribbon.safetensors"
    loader["inputs"]["strength_clip"] = 0
    assert active_refinement_lora(graph, encoders) is None
    loader["inputs"]["strength_model"] = 0.6
    graph["sampler"]["inputs"]["model"] = ["base", 0]
    assert active_refinement_lora(graph, encoders) is None
    del graph[slot]
    assert active_refinement_lora(graph, encoders) is None


@pytest.mark.parametrize("refine", ["让伞面更蓝，线条更清楚", "blue umbrella, clean linework", "正面：蓝伞"])
def test_staged_expansion_generates_only_the_refinement(refine):
    edit = "只把伞面改成蓝色，保留服装、脸和姿势。"
    source = f"【编辑】{edit}【补全】{refine}【负面】水印"
    intent = explicit_stage_prompt(source, [])
    assert intent.mode == "wish"
    task = SimpleNamespace(positive=intent.positive, negative=intent.negative, wish_text=source,
        prompt_status="working", prompt_profile_id="profile", prompt_profile_revision=1,
        generation_status="queued", cancel_requested=False, endpoint_key="comfy-local-8188",
        service_id="service", prompt_workflow_name="Qwen → SDXL", row_version=1)
    repo = MagicMock()
    repo.sessions.begin.return_value.__enter__.return_value.get.return_value = task
    repo.begin_prompt_expansion.return_value = ("profile", 1)
    repo.task_for_worker.return_value = vars(task)
    repo.finish_prompt_expansion.side_effect = lambda *args: DrawingPromptRepository.finish_prompt_expansion(repo, *args)
    repo.prompt_credentials.return_value = (object(), "fixture")
    model = DrawingPromptModel(repo)
    generated = {"positive": "deep blue umbrella, clear outlines", "negative": "faded colors"}
    model._generate = AsyncMock(return_value={"text": json.dumps(generated)})
    runner = SimpleNamespace(repository=repo, prompt_model=model, _fail_unsubmitted=AsyncMock())
    asyncio.run(DrawingTaskRunner._expand_prompt(runner, "task"))
    runner._fail_unsubmitted.assert_not_awaited()
    model._generate.assert_awaited_once()
    _, _, system, messages = model._generate.await_args.args
    assert "SDXL" in system and "未知的细节不要编造" in system
    repo.get_workflow.assert_not_called()
    assert json.loads(messages[0]["content"])["text"] == refine
    assert edit not in messages[0]["content"]
    assert task.model_prompt_output == generated and task.prompt_status == "ready"
    port = PortBinding(node_id="1", input_name="text")
    bindings = InputBindings(positive=port, negative=port, secondary_positive=port, secondary_negative=port,
                             secondary_positive_prefix="style", output=OutputBinding(node_id="2"))
    stages = workflow_prompts(bindings, task.positive, task.negative,
                              refinement_negative=task.model_prompt_output["negative"])["stages"]
    assert stages == [{"positive": edit, "negative": "水印"},
                      {"positive": "style\n" + generated["positive"], "negative": "水印\nfaded colors"}]


def test_refinement_failure_stops_before_sampling():
    repo = Mock()
    repo.begin_prompt_expansion.return_value = ("profile", 2)
    repo.task_for_worker.return_value = dict(positive="【编辑】改伞面【补全】blue umbrella",
        wish_text="【编辑】改伞面【补全】blue umbrella", service_id="service", prompt_workflow_name="chain")
    model = SimpleNamespace(expand_drawing=AsyncMock(side_effect=ValueError("drawing_llm_timeout")))
    runner = SimpleNamespace(repository=repo, prompt_model=model, _fail_unsubmitted=AsyncMock())
    asyncio.run(DrawingTaskRunner._expand_prompt(runner, "task"))
    runner._fail_unsubmitted.assert_awaited_once_with("task", "drawing_llm_timeout")
    repo.finish_prompt_expansion.assert_not_called()


def test_prompt_generation_and_connection_check_use_separate_response_deadlines(monkeypatch):
    from al1s.bot_drawing.contracts import PromptIntent

    repo = Mock()
    repo.prompt_credentials.return_value = (SimpleNamespace(adapter_kind="fixture", model_id="fixture"), "fixture")
    repo.list_prompt_models.return_value = {"items": [{"id": "profile", "revision": 1}]}
    provider = SimpleNamespace(generate=AsyncMock(side_effect=[
        {"text": '{"positive":"blue scarf","negative":""}'}, {"text": "OK"}]))
    model = DrawingPromptModel(repo, client_factory=lambda *_: object(), provider_factory=lambda *_: provider)
    timer = AsyncMock(wraps=asyncio.wait_for)
    monkeypatch.setattr(asyncio, "wait_for", timer)
    asyncio.run(model.expand_drawing("service", "profile", 1, "蓝围巾", PromptIntent(mode="wish"),
                                     workflow_name="串联", aliases=[], refinement=True))
    assert asyncio.run(model.test_model("service", "profile"))["state"] == "success"
    assert [call.kwargs["timeout"] for call in timer.await_args_list] == [30, 15]
    assert provider.generate.await_count == 2


@pytest.mark.parametrize("shared_negative", ["", "模糊"])
def test_edit_expansion_requests_actions_and_preservation_in_positive(shared_negative):
    from al1s.bot_drawing.contracts import PromptIntent
    from al1s.bot_drawing.prompt_model import QWEN_EDIT_GUIDANCE, local_prompt_guidance

    repo = Mock()
    repo.prompt_credentials.return_value = (object(), "fixture")
    model = DrawingPromptModel(repo)
    edit = "去掉水印，保留背景"
    generated = {"positive": edit, "negative": ""}
    model._generate = AsyncMock(return_value={"text": json.dumps(generated)})
    single_edit = SimpleNamespace(kind="image_edit", source_graph={}, bindings=SimpleNamespace(secondary_positive=None))
    assert local_prompt_guidance(single_edit) == QWEN_EDIT_GUIDANCE
    result = asyncio.run(model.expand_drawing("service", "profile", 1, edit,
        PromptIntent(mode="wish", negative=shared_negative), workflow_name="参考图编辑",
        aliases=[], guidance=QWEN_EDIT_GUIDANCE))
    _, _, system, messages = model._generate.await_args.args
    assert "完整写在 positive" in system and "否则返回空字符串" in system
    assert "明确不要或排除的条件放入负面" not in system
    assert json.loads(messages[0]["content"])["text"] == edit
    assert result == (edit, shared_negative, generated)


@pytest.mark.parametrize(("kind", "node", "encoder", "second", "hint"), [
    ("image_edit", "TextEncodeQwenImage21", "", True, "两段共用"),
    ("image_edit", "TextEncodeQwenImage21", "", False, "给 Qwen 图像编辑"),
    ("txt2img", "CLIPLoader", "krea2", False, "英文自然语言"),
    ("txt2img", "CLIPLoader", "moss_image", False, "英文自然语言"),
    ("txt2img", "CheckpointLoaderSimple", "", False, "英文视觉标签"),
    ("online", "", "", False, ""),
])
def test_plain_wish_uses_the_pinned_workflow_and_expands_once(kind, node, encoder, second, hint):
    repo = Mock()
    repo.begin_prompt_expansion.return_value = ("profile", 2)
    repo.task_for_worker.return_value = dict(positive="", wish_text="暖色夕照", service_id="service",
                                             prompt_workflow_name="renamed preset", preset_id="preset", preset_revision=2,
                                             endpoint_key="openai-images" if kind == "online" else "comfy-local-8188")
    repo.get_workflow.return_value = SimpleNamespace(kind=kind, bindings=SimpleNamespace(secondary_positive=second),
        source_graph={"1": {"class_type": node, "inputs": {"type": encoder}}})
    model = SimpleNamespace(expand_drawing=AsyncMock(return_value=("warm sunset", "", None)))
    runner = SimpleNamespace(repository=repo, prompt_model=model, _fail_unsubmitted=AsyncMock(), endpoint_key="comfy-local-8188")
    asyncio.run(DrawingTaskRunner._expand_prompt(runner, "task"))
    assert model.expand_drawing.await_args.args[3] == "暖色夕照"
    assert model.expand_drawing.await_args.kwargs["refinement"] is False
    if kind == "online":
        assert not model.expand_drawing.await_args.kwargs["guidance"]
        repo.get_workflow.assert_not_called()
    else:
        assert hint in model.expand_drawing.await_args.kwargs["guidance"]
        repo.get_workflow.assert_called_once_with("service", "preset", 2)
    repo.finish_prompt_expansion.assert_called_once_with("task", "profile", 2, "warm sunset", "", None)

@pytest.fixture
def refine_model():
    from al1s.bot_drawing.contracts import PromptIntent
    from al1s.bot_drawing.prompt_model import QWEN_EDIT_GUIDANCE

    repo = Mock()
    repo.prompt_credentials.return_value = (object(), "fixture")
    model = DrawingPromptModel(repo)
    def run(source, outputs, *, refinement=True, negative=""):
        model._generate = AsyncMock(side_effect=[
            {"text": json.dumps({"positive": pos, "negative": neg}, ensure_ascii=False)} for pos, neg in outputs])
        return asyncio.run(model.expand_drawing("svc", "profile", 1, source,
            PromptIntent(mode="wish", negative=negative), workflow_name="chain", aliases=[],
            refinement=refinement, guidance="" if refinement else QWEN_EDIT_GUIDANCE))
    return model, run


@pytest.mark.parametrize("echo", [" 把围巾换成蓝色, 保留瞳色。", "masterpiece, best quality, 把围巾换成蓝色，保留瞳色"])
def test_second_stage_chinese_echo_gets_one_correction_before_assembly(refine_model, echo):
    model, run = refine_model
    source = "把围巾换成蓝色，保留瞳色"
    translated = "blue scarf, original eye color"
    assert run(source, [(echo, ""), (translated, "")], negative="水印") == (
        translated, "水印", {"positive": translated, "negative": ""})
    first, retry = model._generate.await_args_list
    assert "直接照抄" not in first.args[2] and "直接照抄" in retry.args[2]
    assert first.args[3] == retry.args[3] and json.loads(retry.args[3][0]["content"])["text"] == source
    assert first.kwargs == retry.kwargs == {"timeout": 30, "json_output": True}


@pytest.mark.parametrize("correction", [
    ("将围巾染成蓝色", ""), ("masterpiece, best quality, 把围巾改蓝", ""),
    ('"把围巾改蓝"', ""), ("blue scarf", "不要改变原来的颜色"),
])
def test_failed_english_correction_cannot_reach_sampling(refine_model, correction):
    _, run = refine_model
    with pytest.raises(ValueError, match="^drawing_refinement_not_english$"):
        run("把围巾改蓝", [("把围巾改蓝", ""), correction])


@pytest.mark.parametrize(("source", "output", "is_refine"), [
    ("保留原图颜色", "保留原图颜色", False),
    ("blue scarf, winter light", "blue scarf, winter light", True),
    ("画砂狼白子站在车站", "砂狼白子, standing at a station", True),
    ('让招牌写上“春日市集”', 'a sign reading "春日市集"', True),
    ('“春日市集”', '“春日市集”', True),
])
def test_no_correction_for_edit_english_or_preserved_text(refine_model, source, output, is_refine):
    model, run = refine_model
    assert run(source, [(output, "")], refinement=is_refine)[0] == output
    model._generate.assert_awaited_once()


def test_correction_accepts_supplied_name_and_literal(refine_model):
    model, run = refine_model
    source = '砂狼白子举着写有“欢迎光临”的牌子'
    corrected = '"砂狼白子" holding a sign reading "欢迎光临"'
    assert run(source, [(source, ""), (corrected, "")])[0] == corrected
    assert model._generate.await_count == 2


def test_routed_failure_keeps_ready_first_stage_and_does_not_store_chinese_refinement(refine_model):
    model, _ = refine_model
    repo = model.repository
    repo.begin_prompt_expansion.return_value = {"edit": {"positive": "保留背景"},
                                               "refine": {"input": "改成蓝色", "positive": None}}
    repo.task_for_worker.return_value = dict(service_id="svc", prompt_workflow_name="chain",
        prompt_profile_id="profile", prompt_profile_revision=1)
    model._generate = AsyncMock(return_value={"text": '{"positive":"改成蓝色","negative":""}'})
    runner = SimpleNamespace(repository=repo, prompt_model=model, _fail_unsubmitted=AsyncMock())
    asyncio.run(DrawingTaskRunner._expand_prompt(runner, "task"))
    assert model._generate.await_count == 2
    repo.finish_stage_prompt.assert_not_called()
    runner._fail_unsubmitted.assert_awaited_once_with("task", "drawing_refinement_not_english")
