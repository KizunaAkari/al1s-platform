import base64
import asyncio
from io import BytesIO
from types import SimpleNamespace
from unittest.mock import AsyncMock, Mock, call
from uuid import uuid4

import pytest
from PIL import Image

from al1s.bot_drawing.capabilities import _POLICIES, _V10, _V11, compatible_inspection
from al1s.bot_drawing.contracts import InputBindings, InputCapability, NodeCapability, OutputBinding, PortBinding, PresetDraft, WorkflowCapabilities
from al1s.bot_drawing.runner import DrawingTaskRunner, PreparedExecution
from al1s.bot_drawing.workflow import instantiate_workflow, managed_graph, validate_workflow


def candidate():
    return {
        "1": {"class_type": "LoadImage", "inputs": {"image": "input.png"}},
        "2": {"class_type": "UNETLoader", "inputs": {"unet_name": "qwen.safetensors", "weight_dtype": "default"}},
        "3": {"class_type": "CLIPLoader", "inputs": {"clip_name": "clip.safetensors", "type": "qwen_image"}},
        "4": {"class_type": "VAELoader", "inputs": {"vae_name": "vae.safetensors"}},
        "5": {"class_type": "TextEncodeQwenImage21", "inputs": {"clip": ["3", 0], "vae": ["4", 0],
             "prompt": "", "negative_prompt": "", "resolution": 0, "images.image_1": ["17", 0]}},
        "6": {"class_type": "KSampler", "inputs": {"model": ["2", 0], "seed": 1, "steps": 25, "cfg": 2.0,
             "sampler_name": "euler", "scheduler": "simple", "positive": ["5", 0], "negative": ["5", 1],
             "latent_image": ["5", 2], "denoise": 1.0}},
        "7": {"class_type": "VAEDecode", "inputs": {"samples": ["6", 0], "vae": ["4", 0]}},
        "8": {"class_type": "CheckpointLoaderSimple", "inputs": {"ckpt_name": "noob.safetensors"}},
        "10": {"class_type": "CLIPSetLastLayer", "inputs": {"clip": ["8", 1], "stop_at_clip_layer": -2}},
        "11": {"class_type": "CLIPTextEncode", "inputs": {"clip": ["10", 0], "text": ""}},
        "12": {"class_type": "CLIPTextEncode", "inputs": {"clip": ["10", 0], "text": ""}},
        "13": {"class_type": "VAEEncode", "inputs": {"pixels": ["7", 0], "vae": ["8", 2]}},
        "14": {"class_type": "KSampler", "inputs": {"model": ["8", 0], "seed": 2, "steps": 28, "cfg": 4.5,
              "sampler_name": "euler", "scheduler": "normal", "positive": ["11", 0], "negative": ["12", 0],
              "latent_image": ["13", 0], "denoise": 0.35}},
        "15": {"class_type": "VAEDecode", "inputs": {"samples": ["14", 0], "vae": ["8", 2]}},
        "16": {"class_type": "SaveImage", "inputs": {"images": ["18", 0], "filename_prefix": "output"}},
        "17": {"class_type": "AL1SRegionCrop", "inputs": {"image": ["1", 0]}},
        "18": {"class_type": "AL1SRegionStitch", "inputs": {"original": ["1", 0], "edited": ["15", 0], "region": ["17", 1]}},
    }


def capabilities(graph):
    kinds = {node["class_type"] for node in graph.values()} - {"LoadImage"} | {"ImageReceiver"}
    result = {}
    for name in kinds:
        _, outputs, fields = _POLICIES[name]
        inputs = {key: InputCapability(kind=kind, bind=bind, asset_kind=asset)
                  for key, (kind, bind, asset) in fields.items()}
        result[name] = NodeCapability(inputs=inputs, outputs=outputs, image_output=name == "SaveImage",
                                      owned_output_input="filename_prefix" if name == "SaveImage" else None)
    return WorkflowCapabilities(adapter_version=_V11, nodes=result)


def bindings():
    return InputBindings(positive=PortBinding(node_id="5", input_name="prompt"),
        negative=PortBinding(node_id="5", input_name="negative_prompt"),
        image=PortBinding(node_id="1", input_name="image"), seed=PortBinding(node_id="6", input_name="seed"),
        output=OutputBinding(node_id="16"), secondary_positive=PortBinding(node_id="11", input_name="text"),
        secondary_negative=PortBinding(node_id="12", input_name="text"),
        secondary_seed=PortBinding(node_id="14", input_name="seed"))


def test_region_graph_keeps_two_stage_prompts_and_saves_full_intermediate():
    graph = candidate()
    workflow = validate_workflow(PresetDraft(name="region", kind="image_edit", graph=graph, bindings=bindings()), capabilities(graph))
    stream = BytesIO()
    Image.new("RGB", (64, 64), "white").save(stream, format="PNG")
    image = "data:image/png;base64," + base64.b64encode(stream.getvalue()).decode()
    identity = uuid4()
    execution = instantiate_workflow(workflow, "【编辑】change umbrella【补全】blue umbrella", "",
                                     image_data=image, seed=123, prompt_id=identity)
    managed = managed_graph(execution.graph, identity, intermediate_source=["7", 0])
    assert managed.graph["5"]["inputs"]["prompt"] == "change umbrella"
    assert managed.graph["11"]["inputs"]["text"] == "blue umbrella"
    assert managed.graph["17"]["class_type"] == "AL1SManagedRegionCrop"
    assert managed.graph["18"]["class_type"] == "AL1SManagedRegionStitch"
    assert all(managed.graph[node]["inputs"]["region_ready"] == ["17", 1] for node in ("2", "3", "4", "8"))
    intermediate = managed.graph["al1s_region_intermediate"]
    assert intermediate["inputs"]["edited"] == ["7", 0]
    assert intermediate["inputs"]["region"] == ["17", 1]
    assert managed.graph["16"]["inputs"]["intermediate_image"] == ["al1s_region_intermediate", 0]


def test_region_cannot_paste_to_a_different_original():
    graph = candidate()
    graph["18"]["inputs"]["original"] = ["7", 0]
    with pytest.raises(ValueError, match="drawing_qwen_edit_invalid"):
        validate_workflow(PresetDraft(name="region", kind="image_edit", graph=graph, bindings=bindings()), capabilities(graph))


def test_v11_preserves_v10_dependencies_but_not_new_nodes_as_v10():
    assert compatible_inspection({"adapter": _V11}, _V10, ["KSampler"])["adapter"] == _V10
    with pytest.raises(ValueError, match="drawing_dependency_changed"):
        compatible_inspection({"adapter": _V11}, _V10, ["AL1SRegionCrop"])


def test_region_job_reclaims_prior_drawing_models_before_submitting():
    task_id, service_id, preset_id, prompt_id = uuid4(), uuid4(), uuid4(), uuid4()
    task = {"id": task_id, "service_id": service_id, "preset_id": preset_id, "preset_revision": 1,
            "prompt_id": prompt_id, "operation": "draw", "generation_status": "submitting",
            "prompt_transport_started": False, "row_version": 1, "boot_id": "boot", "execution_hash": "a" * 64}
    repo = Mock()
    repo.task_for_worker.return_value = task
    repo.begin_submit.return_value = 2
    client = SimpleNamespace(state=AsyncMock(return_value={"boot_id": "boot"}), switch=AsyncMock(return_value="ready"),
                             submit=AsyncMock(return_value="accepted"), close=AsyncMock())
    runner = DrawingTaskRunner(repo, SimpleNamespace(client=AsyncMock(return_value=client)), None, None, None, None,
                               gpu_queue=SimpleNamespace(active=str(task_id)))
    runner._audit_reference = AsyncMock(return_value=task)
    runner._build_execution = AsyncMock(return_value=PreparedExecution({}, "a" * 64, ["AL1SRegionCrop"], []))
    runner._start_progress = AsyncMock()
    assert asyncio.run(runner.advance(task_id)) == "running"
    assert client.switch.await_args_list == [call("vision", None), call("draw", f"{preset_id}:1")]
    client.submit.assert_awaited_once()
