import base64
from io import BytesIO
from uuid import uuid4

import pytest
from PIL import Image

from al1s.bot_drawing.capabilities import _V11, _V12, compatible_inspection
from al1s.bot_drawing.contracts import PresetDraft
from al1s.bot_drawing.workflow import instantiate_workflow, managed_graph, validate_workflow
from .test_drawing_region import bindings, candidate, capabilities


def pose_graph():
    graph = candidate()
    graph["19"] = {"class_type": "AL1SPoseControl", "inputs": {
        "model": ["2", 0], "vae": ["4", 0], "image": ["17", 0],
        "control_model_name": "qwen_image_2.1_fun_controlnet_union_int8_convrot.safetensors", "strength": 0.65}}
    graph["6"]["inputs"]["model"] = ["19", 0]
    return graph


def test_pose_control_is_owned_and_uses_first_stage_crop():
    graph = pose_graph()
    caps = capabilities(graph).model_copy(update={"adapter_version": _V12})
    workflow = validate_workflow(PresetDraft(name="pose", kind="image_edit", graph=graph, bindings=bindings()), caps)
    assert [(item.kind, item.name) for item in workflow.manifest if item.kind == "model_patches"] == [
        ("model_patches", "qwen_image_2.1_fun_controlnet_union_int8_convrot.safetensors")]
    stream = BytesIO()
    Image.new("RGB", (64, 64), "white").save(stream, format="PNG")
    image = "data:image/png;base64," + base64.b64encode(stream.getvalue()).decode()
    identity = uuid4()
    execution = instantiate_workflow(workflow, "【编辑】keep pose【补全】blue dress", "",
                                     image_data=image, seed=123, prompt_id=identity)
    managed = managed_graph(execution.graph, identity, intermediate_source=["7", 0])
    assert managed.graph["19"]["class_type"] == "AL1SManagedPoseControl"
    assert managed.graph["19"]["inputs"]["image"] == ["17", 0]
    assert managed.graph["19"]["inputs"]["al1s_prompt_id"] == str(identity)
    assert managed.graph["6"]["inputs"]["model"] == ["19", 0]


def test_pose_control_cannot_use_a_different_reference_image():
    graph = pose_graph()
    graph["19"]["inputs"]["image"] = ["1", 0]
    caps = capabilities(graph).model_copy(update={"adapter_version": _V12})
    with pytest.raises(ValueError, match="drawing_qwen_edit_invalid"):
        validate_workflow(PresetDraft(name="pose", kind="image_edit", graph=graph, bindings=bindings()), caps)


def test_v12_retains_v11_workflows_but_pose_requires_v12():
    assert compatible_inspection({"adapter": _V12}, _V11, ["AL1SRegionCrop"])["adapter"] == _V11
    with pytest.raises(ValueError, match="drawing_dependency_changed"):
        compatible_inspection({"adapter": _V12}, _V11, ["AL1SPoseControl"])
