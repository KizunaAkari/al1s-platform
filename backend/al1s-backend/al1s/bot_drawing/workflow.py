import hashlib
import json
import math
import re
import unicodedata
from copy import deepcopy
from dataclasses import asdict
from pathlib import PureWindowsPath
from uuid import UUID

from al1s.bot_ai.drawing_inference import split_stage_prompt

from .contracts import (
    AssetDependency, ExecutionGraph, InputBindings, InputCapability, OutputBinding,
    PortBinding, PresetDraft, ValidatedWorkflow, WorkflowCapabilities,
)
from .media import MAX_IMAGE_DATA, validate_image_data

MAX_GRAPH_BYTES = 256 * 1024
_PRIMITIVES = {"STRING", "INT", "FLOAT", "BOOLEAN"}
_NODE_ID = re.compile(r"^[A-Za-z0-9_-]{1,80}$")


def _encoded(value, *, limit: int) -> bytes:
    try:
        body = json.dumps(value, ensure_ascii=False, sort_keys=True, separators=(",", ":"),
                          allow_nan=False).encode("utf-8")
    except (ValueError, TypeError, UnicodeEncodeError) as error:
        raise ValueError("drawing_workflow_invalid") from error
    if len(body) > limit:
        raise ValueError("drawing_workflow_too_large")
    return body


def _hash(value, *, limit: int = MAX_GRAPH_BYTES) -> str:
    return hashlib.sha256(_encoded(value, limit=limit)).hexdigest()


def _asset_name(value: object) -> str:
    if not isinstance(value, str) or not value or len(value) > 512:
        raise ValueError("drawing_asset_invalid")
    windows = PureWindowsPath(value)
    segments = value.replace("\\", "/").split("/")
    if (windows.drive or value.startswith(("/", "\\")) or any(p in {"", ".", ".."} for p in segments)
            or any(ord(c) < 32 or c in ':*?"<>|' for c in value)):
        raise ValueError("drawing_asset_invalid")
    return value


def _literal(value: object, spec: InputCapability) -> None:
    if spec.kind == "STRING":
        valid = isinstance(value, str) and len(value) <= MAX_GRAPH_BYTES
    elif spec.kind == "BOOLEAN":
        valid = type(value) is bool
    elif spec.kind == "INT":
        valid = type(value) is int
    elif spec.kind == "FLOAT":
        valid = type(value) in {int, float} and math.isfinite(value)
    else:
        valid = False
    if not valid:
        raise ValueError("drawing_input_type_invalid")
    if spec.choices is not None and value not in spec.choices:
        raise ValueError("drawing_input_choice_invalid")
    if type(value) in {int, float}:
        if (spec.minimum is not None and value < spec.minimum) or (
                spec.maximum is not None and value > spec.maximum):
            raise ValueError("drawing_input_range_invalid")


def _link(value: object) -> tuple[str, int] | None:
    if not isinstance(value, list):
        return None
    if (len(value) != 2 or not isinstance(value[0], str) or type(value[1]) is not int
            or value[1] < 0):
        raise ValueError("drawing_link_invalid")
    return value[0], value[1]


def _binding(graph, capabilities, binding: PortBinding, role: str) -> None:
    node = graph.get(binding.node_id)
    if node is None:
        raise ValueError("drawing_binding_invalid")
    node_spec = capabilities.nodes[node["class_type"]]
    spec = node_spec.inputs.get(binding.input_name)
    expected = "text" if role in {"positive", "negative"} else role
    if (spec is None or spec.bind != expected or binding.input_name not in node["inputs"]
            or _link(node["inputs"][binding.input_name]) is not None):
        raise ValueError("drawing_binding_invalid")
    value = node["inputs"][binding.input_name]
    if role == "image" and value not in {"", "#DATA"}:
        raise ValueError("drawing_image_template_not_empty")


def _check_dag(dependencies: dict[str, set[str]], output: str) -> None:
    visiting, visited = set(), set()

    def visit(node_id: str) -> None:
        if node_id in visiting:
            raise ValueError("drawing_cycle")
        if node_id in visited:
            return
        visiting.add(node_id)
        for parent in dependencies[node_id]:
            visit(parent)
        visiting.remove(node_id)
        visited.add(node_id)

    for node_id in dependencies:
        visit(node_id)
    reachable = set()

    def collect(node_id: str) -> None:
        if node_id not in reachable:
            reachable.add(node_id)
            for parent in dependencies[node_id]:
                collect(parent)

    collect(output)
    if reachable != set(dependencies):
        raise ValueError("drawing_disconnected_node")


def _bindings_snapshot(bindings: InputBindings) -> dict:
    value = bindings.model_dump(mode="json")
    for key in ("secondary_positive", "secondary_negative", "secondary_seed"):
        if value[key] is None:
            value.pop(key)
    for key in ("secondary_positive_prefix", "secondary_negative_prefix"):
        if not value[key]:
            value.pop(key)
    return value


def _snapshot(workflow: ValidatedWorkflow) -> dict:
    return {"kind": workflow.kind, "source_graph": workflow.source_graph, "graph": workflow.graph,
            "bindings": _bindings_snapshot(workflow.bindings),
            "source_bindings": _bindings_snapshot(workflow.source_bindings or workflow.bindings),
            "adapter_version": workflow.adapter_version,
            "output_prefix": workflow.output_prefix.model_dump(mode="json"),
            "manifest": [asdict(item) for item in workflow.manifest]}


def _adapt_inputs_and_output(source, draft):
    graph = deepcopy(source)
    bindings = draft.bindings
    image = bindings.image
    if image and image.node_id in graph and graph[image.node_id]["class_type"] == "LoadImage":
        node = graph[image.node_id]
        if draft.kind != "image_edit" or image.input_name != "image" or set(node["inputs"]) != {"image"}:
            raise ValueError("drawing_image_binding_invalid")
        _asset_name(node["inputs"]["image"])
        for item in graph.values():
            for value in item["inputs"].values():
                if _link(value) == (image.node_id, 1):
                    raise ValueError("drawing_image_mask_unsupported")
        graph[image.node_id] = {"class_type": "ImageReceiver", "inputs": {
            "image": "#DATA", "link_id": 0, "save_to_workflow": True,
            "image_data": "", "trigger_always": False}}
        bindings = bindings.model_copy(update={"image": PortBinding(node_id=image.node_id, input_name="image_data")})

    output = bindings.output.node_id
    if output in graph and graph[output]["class_type"] == "PreviewImage":
        inputs = graph[output]["inputs"]
        if set(inputs) != {"images"}:
            raise ValueError("drawing_output_invalid")
        graph[output] = {"class_type": "SaveImage", "inputs": {
            "images": deepcopy(inputs["images"]), "filename_prefix": "al1s-drawing/placeholder"}}
    return graph, bindings


def _check_qwen_edit(graph, draft, bindings):
    qwen = [(key, value) for key, value in graph.items() if value["class_type"] == "TextEncodeQwenImage21"]
    poses = [(key, value) for key, value in graph.items() if value["class_type"] == "AL1SPoseControl"]
    if not qwen:
        if poses:
            raise ValueError("drawing_qwen_edit_invalid")
        return
    samplers = [value for value in graph.values() if value["class_type"] == "KSampler"]
    if len(qwen) != 1 or draft.kind != "image_edit" or not bindings.image:
        raise ValueError("drawing_qwen_edit_invalid")
    node_id, node = qwen[0]
    values = node["inputs"]
    qwen_samplers = [(key, item["inputs"]) for key, item in graph.items()
                     if item["class_type"] == "KSampler"
                     and _link(item["inputs"].get("positive")) == (node_id, 0)
                     and _link(item["inputs"].get("negative")) == (node_id, 1)
                     and _link(item["inputs"].get("latent_image")) == (node_id, 2)]
    if len(qwen_samplers) != 1:
        raise ValueError("drawing_qwen_edit_invalid")
    qwen_sampler_id, sample = qwen_samplers[0]
    clip = _link(values["clip"])
    vae = _link(values["vae"])
    image_link = _link(values["images.image_1"])
    region = graph.get(image_link[0], {}) if image_link and image_link[1] == 0 else {}
    region_id = image_link[0] if region.get("class_type") == "AL1SRegionCrop" else None
    image_valid = (_link(region.get("inputs", {}).get("image")) == (bindings.image.node_id, 0)
                   if region_id else image_link == (bindings.image.node_id, 0))
    if not region_id and any(node["class_type"] in {"AL1SRegionCrop", "AL1SRegionStitch"} for node in graph.values()):
        raise ValueError("drawing_qwen_edit_invalid")
    if (bindings.positive != PortBinding(node_id=node_id, input_name="prompt")
            or bindings.negative != PortBinding(node_id=node_id, input_name="negative_prompt")
            or not image_valid
            or graph.get(bindings.image.node_id, {}).get("class_type") != "ImageReceiver"
            or clip is None or clip[1] != 0 or graph[clip[0]]["class_type"] != "CLIPLoader"
            or graph[clip[0]]["inputs"].get("type") != "qwen_image"
            or vae is None or vae[1] != 0 or graph[vae[0]]["class_type"] != "VAELoader"
            or values["resolution"] != 0 or type(values["resolution"]) is not int
            or _link(sample["positive"]) != (node_id, 0) or _link(sample["negative"]) != (node_id, 1)
            or _link(sample["latent_image"]) != (node_id, 2)
            or type(sample["cfg"]) not in {int, float} or sample["cfg"] < 1
            or sample["denoise"] != 1):
        raise ValueError("drawing_qwen_edit_invalid")
    if poses:
        if len(poses) != 1:
            raise ValueError("drawing_qwen_edit_invalid")
        pose_id, pose = poses[0]
        pose_inputs = pose["inputs"]
        model_link = _link(pose_inputs.get("model"))
        if (_link(sample.get("model")) != (pose_id, 0)
                or _link(pose_inputs.get("image")) != image_link
                or _link(pose_inputs.get("vae")) != vae
                or model_link is None or model_link[1] != 0
                or graph.get(model_link[0], {}).get("class_type") != "UNETLoader"):
            raise ValueError("drawing_qwen_edit_invalid")
    if bindings.secondary_positive is None:
        if len(samplers) != 1 or region_id:
            raise ValueError("drawing_qwen_edit_invalid")
        return
    if len(samplers) != 2 or bindings.secondary_negative is None:
        raise ValueError("drawing_qwen_edit_invalid")
    others = [(key, item["inputs"]) for key, item in graph.items()
              if item["class_type"] == "KSampler" and key != qwen_sampler_id]
    second_id, second = others[0]
    latent = _link(second.get("latent_image"))
    encoded = graph.get(latent[0], {}) if latent and latent[1] == 0 else {}
    pixels = _link(encoded.get("inputs", {}).get("pixels"))
    decoded = graph.get(pixels[0], {}) if pixels and pixels[1] == 0 else {}
    vae_input = _link(encoded.get("inputs", {}).get("vae"))
    if (graph.get(bindings.secondary_positive.node_id, {}).get("class_type") != "CLIPTextEncode"
            or bindings.secondary_positive.input_name != "text"
            or graph.get(bindings.secondary_negative.node_id, {}).get("class_type")
                != "CLIPTextEncode"
            or bindings.secondary_negative.input_name != "text"
            or _link(second.get("positive")) != (bindings.secondary_positive.node_id, 0)
            or _link(second.get("negative")) != (bindings.secondary_negative.node_id, 0)
            or encoded.get("class_type") != "VAEEncode" or decoded.get("class_type") != "VAEDecode"
            or _link(decoded["inputs"].get("samples")) != (qwen_sampler_id, 0)
            or _link(decoded["inputs"].get("vae")) != vae
            or vae_input is None or vae_input[1] != 2
            or graph.get(vae_input[0], {}).get("class_type") != "CheckpointLoaderSimple"
            or (bindings.secondary_seed is not None and
                bindings.secondary_seed != PortBinding(node_id=second_id, input_name="seed"))):
        raise ValueError("drawing_qwen_edit_invalid")
    if region_id:
        save = graph.get(bindings.output.node_id, {})
        stitched_link = _link(save.get("inputs", {}).get("images"))
        stitch = graph.get(stitched_link[0], {}) if stitched_link and stitched_link[1] == 0 else {}
        edited_link = _link(stitch.get("inputs", {}).get("edited"))
        final_decode = graph.get(edited_link[0], {}) if edited_link and edited_link[1] == 0 else {}
        if (sum(n["class_type"] == "AL1SRegionCrop" for n in graph.values()) != 1
                or sum(n["class_type"] == "AL1SRegionStitch" for n in graph.values()) != 1
                or stitch.get("class_type") != "AL1SRegionStitch"
                or _link(stitch["inputs"].get("original")) != (bindings.image.node_id, 0)
                or _link(stitch["inputs"].get("region")) != (region_id, 1)
                or final_decode.get("class_type") not in {"VAEDecode", "VAEDecodeTiled"}
                or _link(final_decode["inputs"].get("samples")) != (second_id, 0)
                or _link(final_decode["inputs"].get("vae")) != vae_input):
            raise ValueError("drawing_qwen_edit_invalid")


def _pure_upscale(graph, bindings) -> bool:
    expected = {"ImageReceiver", "UpscaleModelLoader", "ImageUpscaleWithModel",
                "ImageScaleBy", "SaveImage"}
    if len(graph) != len(expected) or {node["class_type"] for node in graph.values()} != expected:
        return False
    nodes = {node["class_type"]: (key, node["inputs"]) for key, node in graph.items()}
    receiver, loader = nodes["ImageReceiver"], nodes["UpscaleModelLoader"]
    upscale, scale = nodes["ImageUpscaleWithModel"], nodes["ImageScaleBy"]
    output = nodes["SaveImage"]
    return bool(bindings.image and bindings.image.node_id == receiver[0]
                and bindings.output.node_id == output[0]
                and loader[1].get("model_name") == "RealESRGAN_x4plus_anime_6B.pth"
                and _link(upscale[1].get("upscale_model")) == (loader[0], 0)
                and _link(upscale[1].get("image")) == (receiver[0], 0)
                and _link(scale[1].get("image")) == (upscale[0], 0)
                and _link(output[1].get("images")) == (scale[0], 0))


def _check_upscale_graph(graph, draft, bindings):
    pure = _pure_upscale(graph, bindings)
    for node in graph.values():
        kind, inputs = node["class_type"], node["inputs"]
        if kind == "ImageScaleBy" and not pure:
            raise ValueError("drawing_upscale_invalid")
        if kind == "LatentUpscaleBy":
            link = _link(inputs.get("samples"))
            sampler = graph.get(link[0], {}) if link and link[1] == 0 else {}
            latent = _link(sampler.get("inputs", {}).get("latent_image"))
            initial = graph.get(latent[0], {}) if latent and latent[1] == 0 else {}
            size = initial.get("inputs", {})
            if (sampler.get("class_type") != "KSampler"
                    or initial.get("class_type") not in {"EmptyLatentImage",
                                                          "EmptyFlux2LatentImage"}
                    or type(size.get("width")) is not int or type(size.get("height")) is not int
                    or type(inputs.get("scale_by")) not in {int, float}):
                raise ValueError("drawing_upscale_invalid")
            width = math.ceil(size["width"] * inputs["scale_by"])
            height = math.ceil(size["height"] * inputs["scale_by"])
            if max(width, height) > 4096 or width * height > 8_000_000:
                raise ValueError("drawing_dimensions_invalid")
        if (kind == "UltimateSDUpscale" and (draft.kind != "image_edit" or not bindings.image
                or _link(inputs.get("image")) != (bindings.image.node_id, 0))):
            raise ValueError("drawing_upscale_invalid")
    return pure


def validate_workflow(draft: PresetDraft, capabilities: WorkflowCapabilities) -> ValidatedWorkflow:
    _encoded(draft.graph, limit=MAX_GRAPH_BYTES)
    if not 1 <= len(draft.graph) <= 100:
        raise ValueError("drawing_workflow_invalid")
    source_graph = {}
    for node_id, node in draft.graph.items():
        if (not isinstance(node_id, str) or not _NODE_ID.fullmatch(node_id)
                or not isinstance(node, dict) or set(node) - {"class_type", "inputs", "_meta"}
                or not isinstance(node.get("class_type"), str) or not isinstance(node.get("inputs"), dict)):
            raise ValueError("drawing_workflow_invalid")
        source_graph[node_id] = {"class_type": node["class_type"], "inputs": deepcopy(node["inputs"])}

    graph, bindings = _adapt_inputs_and_output(source_graph, draft)
    for node_id, node in graph.items():
        if node["class_type"] not in capabilities.nodes:
            raise ValueError("drawing_node_unsupported")
        if node["class_type"] == "ImageReceiver":
            inputs = node["inputs"]
            if (draft.kind != "image_edit" or bindings.image != PortBinding(node_id=node_id, input_name="image_data")
                    or set(inputs) != {"image", "link_id", "save_to_workflow", "image_data", "trigger_always"}
                    or inputs["image"] != "#DATA" or type(inputs["link_id"]) is not int
                    or inputs["link_id"] != 0 or inputs["save_to_workflow"] is not True
                    or inputs["image_data"] != "" or inputs["trigger_always"] is not False):
                raise ValueError("drawing_image_binding_invalid")
            if any(_link(value) == (node_id, 1) for item in graph.values() for value in item["inputs"].values()):
                raise ValueError("drawing_image_mask_unsupported")

    dependencies = {node_id: set() for node_id in graph}
    manifest = []
    output_nodes = []
    for node_id, node in graph.items():
        node_spec = capabilities.nodes[node["class_type"]]
        inputs = node["inputs"]
        if set(inputs) - set(node_spec.inputs):
            raise ValueError("drawing_input_unknown")
        if any(spec.required and name not in inputs for name, spec in node_spec.inputs.items()):
            raise ValueError("drawing_input_missing")
        if node_spec.image_output:
            output_nodes.append(node_id)
        for name, value in inputs.items():
            spec = node_spec.inputs[name]
            link = _link(value)
            if link is not None:
                source, index = link
                if source not in graph:
                    raise ValueError("drawing_link_missing")
                outputs = capabilities.nodes[graph[source]["class_type"]].outputs
                if index >= len(outputs) or outputs[index] != spec.kind:
                    raise ValueError("drawing_link_type_invalid")
                dependencies[node_id].add(source)
            else:
                _literal(value, spec)
                if spec.asset_kind:
                    manifest.append(AssetDependency(node_id, name, spec.asset_kind, _asset_name(value)))
            if name == "batch_size" and value != 1:
                raise ValueError("drawing_batch_invalid")
        if node["class_type"] in {"EmptyLatentImage", "EmptyFlux2LatentImage", "ImageScale"}:
            width, height = inputs.get("width"), inputs.get("height")
            minimum = 1 if node["class_type"] != "ImageScale" else 0
            if (type(width) is not int or type(height) is not int or min(width, height) < minimum
                    or max(width, height) > 4096 or width * height > 8_000_000
                    or node["class_type"] == "EmptyFlux2LatentImage" and (width % 16 or height % 16)):
                raise ValueError("drawing_dimensions_invalid")

    pure_upscale = _check_upscale_graph(graph, draft, bindings)
    _check_qwen_edit(graph, draft, bindings)
    output = bindings.output.node_id
    if output_nodes != [output] or output not in graph:
        raise ValueError("drawing_output_invalid")
    output_spec = capabilities.nodes[graph[output]["class_type"]]
    prefix_name = output_spec.owned_output_input
    if (not prefix_name or prefix_name not in graph[output]["inputs"]
            or prefix_name not in output_spec.inputs or output_spec.inputs[prefix_name].kind != "STRING"
            or _link(graph[output]["inputs"][prefix_name]) is not None):
        raise ValueError("drawing_output_invalid")
    _check_dag(dependencies, output)
    if bindings.positive:
        _binding(graph, capabilities, bindings.positive, "positive")
    elif (not pure_upscale or draft.kind != "image_edit" or bindings.negative
          or bindings.positive_prefix or bindings.negative_prefix):
        raise ValueError("drawing_upscale_invalid")
    if bindings.negative:
        _binding(graph, capabilities, bindings.negative, "negative")
        if bindings.negative == bindings.positive:
            raise ValueError("drawing_binding_invalid")
    elif bindings.negative_prefix:
        raise ValueError("drawing_negative_unsupported")
    secondary = (bindings.secondary_positive, bindings.secondary_negative, bindings.secondary_seed)
    has_qwen = any(node["class_type"] == "TextEncodeQwenImage21" for node in graph.values())
    if any(secondary) and (not bindings.secondary_positive or not bindings.secondary_negative
                           or not has_qwen):
        raise ValueError("drawing_qwen_edit_invalid")
    if not bindings.secondary_positive and (bindings.secondary_positive_prefix
                                            or bindings.secondary_negative_prefix):
        raise ValueError("drawing_qwen_edit_invalid")
    if bindings.secondary_positive:
        _binding(graph, capabilities, bindings.secondary_positive, "positive")
        _binding(graph, capabilities, bindings.secondary_negative, "negative")
        text_bindings = {bindings.positive, bindings.negative,
                         bindings.secondary_positive, bindings.secondary_negative}
        if len(text_bindings) != 4:
            raise ValueError("drawing_binding_invalid")
    if bindings.secondary_seed:
        _binding(graph, capabilities, bindings.secondary_seed, "seed")
        if bindings.secondary_seed == bindings.seed:
            raise ValueError("drawing_binding_invalid")
    if bindings.seed:
        _binding(graph, capabilities, bindings.seed, "seed")
    if (draft.kind == "image_edit") != bool(bindings.image):
        raise ValueError("drawing_image_binding_invalid")
    if bindings.image:
        _binding(graph, capabilities, bindings.image, "image")
    output_prefix = PortBinding(node_id=output, input_name=prefix_name)
    if output_prefix in (bindings.positive, bindings.negative, bindings.seed, bindings.image,
                         bindings.secondary_positive, bindings.secondary_negative,
                         bindings.secondary_seed):
        raise ValueError("drawing_binding_invalid")
    result = ValidatedWorkflow(draft.kind, source_graph, graph, bindings, _hash(source_graph), _hash(graph),
                               capabilities.adapter_version, tuple(manifest), output_prefix, "", draft.bindings)
    return ValidatedWorkflow(result.kind, result.source_graph, result.graph, result.bindings,
                             result.graph_hash, result.execution_template_hash, result.adapter_version,
                             result.manifest, result.output_prefix, _hash(_snapshot(result), limit=MAX_GRAPH_BYTES * 3),
                             result.source_bindings)


def ensure_workflow_intact(workflow: ValidatedWorkflow) -> None:
    if (_hash(workflow.source_graph) != workflow.graph_hash
            or _hash(workflow.graph) != workflow.execution_template_hash
            or _hash(_snapshot(workflow), limit=MAX_GRAPH_BYTES * 3) != workflow.snapshot_hash):
        raise ValueError("drawing_snapshot_changed")


def active_refinement_lora(graph: dict, bindings: dict) -> str | None:
    key = "al1s_refine_lora"
    node = graph.get(key, {})
    inputs = node.get("inputs", {})
    if node.get("class_type") != "LoraLoader" or not (inputs.get("strength_model") or inputs.get("strength_clip")):
        return None
    pos = (bindings.get("secondary_positive") or {}).get("node_id")
    neg = (bindings.get("secondary_negative") or {}).get("node_id")
    if not pos or not neg or any(graph.get(n, {}).get("inputs", {}).get("clip") != [key, 1] for n in (pos, neg)):
        return None
    if any(n["class_type"] == "KSampler" and n["inputs"].get("model") == [key, 0]
           and n["inputs"].get("positive") == [pos, 0] and n["inputs"].get("negative") == [neg, 0]
           for n in graph.values()):
        return inputs["lora_name"]
    return None


def _append_trigger_words(positive: str, words: str) -> str:
    def normalized(value):
        return " ".join(unicodedata.normalize("NFKC", value).casefold().replace("_", " ").split())
    existing = normalized(positive)
    extra = []
    for word in re.split("[,，]", words):
        tag = normalized(word)
        if tag and not re.search(r"(?<!\w)" + re.escape(tag) + r"(?!\w)", existing):
            extra.append(word.strip())
            existing += ", " + tag
    return "\n".join(part for part in (positive, ", ".join(extra)) if part)


def workflow_prompts(bindings: InputBindings, positive: str, negative: str = "", *,
                     mode: str | None = None, refinement_negative: str = "", stage_prompts: dict | None = None) -> dict:
    if (not isinstance(positive, str) or not isinstance(negative, str)
            or not (positive.strip() or negative.strip()) or len(positive) + len(negative) > 2000):
        raise ValueError("drawing_prompt_invalid")
    promptless = bindings.positive is None
    if promptless and negative.strip():
        raise ValueError("drawing_upscale_prompt_unsupported")
    if negative.strip() and not bindings.negative:
        raise ValueError("drawing_negative_unsupported")
    if mode not in {None, "green", "r18"}:
        raise ValueError("drawing_mode_invalid")
    stages = None if stage_prompts is not None else split_stage_prompt(positive, stored=True)
    if stages and not bindings.secondary_positive:
        raise ValueError("drawing_stage_unsupported")
    primary = stages[0] if stages else positive
    secondary = stages[1] if stages else positive
    edit_negative = ""
    if stage_prompts is not None:
        if not bindings.secondary_positive:
            raise ValueError("drawing_stage_unsupported")
        edit, refine = stage_prompts["edit"], stage_prompts["refine"]
        primary, secondary = edit["positive"], refine["positive"]
        if primary is None or secondary is None:
            raise ValueError("drawing_prompt_invalid")
        edit_negative, refinement_negative = edit["negative"], refine["negative"]
    if mode == "green" and not promptless:
        if not bindings.negative:
            raise ValueError("drawing_negative_unsupported")
        primary = "\n".join(value for value in (primary, "sfw") if value.strip())
        secondary = "\n".join(value for value in (secondary, "sfw") if value.strip())
        negative = "\n".join(value for value in (negative, "nsfw") if value.strip())
    if promptless:
        return {"engine": "comfy", "stages": []}
    formatted = [{
        "positive": "\n".join(
            value for value in (bindings.positive_prefix, primary) if value.strip()),
        "negative": (
            "\n".join(value for value in (bindings.negative_prefix, negative, edit_negative) if value.strip())
            if bindings.negative else None),
    }]
    if bindings.secondary_positive:
        secondary_negative = negative
        if (stages or stage_prompts is not None) and refinement_negative and refinement_negative not in negative:
            secondary_negative = "\n".join(value for value in (negative, refinement_negative) if value.strip())
        submitted_positive = "\n".join(value for value in (bindings.secondary_positive_prefix, secondary) if value.strip())
        if stage_prompts and stage_prompts["refine"].get("trigger_words"):
            submitted_positive = _append_trigger_words(submitted_positive, stage_prompts["refine"]["trigger_words"])
        formatted.append({
            "positive": submitted_positive,
            "negative": (
                "\n".join(value for value in (bindings.secondary_negative_prefix, secondary_negative)
                          if value.strip())
                if bindings.secondary_negative else None),
        })
    return {"engine": "comfy", "stages": formatted}


def instantiate_workflow(workflow: ValidatedWorkflow, positive: str, negative: str = "", *,
                         image_data: str | None, seed: int, prompt_id: UUID,
                         mode: str | None = None, refinement_negative: str = "", stage_prompts: dict | None = None) -> ExecutionGraph:
    ensure_workflow_intact(workflow)
    prompts = workflow_prompts(workflow.bindings, positive, negative, mode=mode, refinement_negative=refinement_negative,
                               stage_prompts=stage_prompts)
    if type(seed) is not int or not 0 <= seed < 2 ** 63 or not isinstance(prompt_id, UUID):
        raise ValueError("drawing_request_invalid")
    if workflow.kind == "image_edit" and not image_data:
        raise ValueError("drawing_image_required")
    if workflow.kind == "txt2img" and image_data is not None:
        raise ValueError("drawing_image_unexpected")
    size = validate_image_data(image_data) if image_data is not None else None
    if size:
        for node in workflow.graph.values():
            inputs = node["inputs"]
            if node["class_type"] == "ImageScaleBy":
                factor = 4 * inputs["scale_by"]
            elif node["class_type"] == "UltimateSDUpscale":
                factor = inputs["upscale_by"]
            else:
                continue
            width, height = math.ceil(size[0] * factor), math.ceil(size[1] * factor)
            if max(width, height) > 4096 or width * height > 8_000_000:
                raise ValueError("drawing_dimensions_invalid")

    graph = deepcopy(workflow.graph)
    binding = workflow.bindings.positive
    if binding:
        graph[binding.node_id]["inputs"][binding.input_name] = prompts["stages"][0]["positive"]
    if workflow.bindings.negative:
        binding = workflow.bindings.negative
        graph[binding.node_id]["inputs"][binding.input_name] = prompts["stages"][0]["negative"]
    if workflow.bindings.seed:
        graph[workflow.bindings.seed.node_id]["inputs"][workflow.bindings.seed.input_name] = seed
    if workflow.bindings.secondary_positive:
        binding = workflow.bindings.secondary_positive
        graph[binding.node_id]["inputs"][binding.input_name] = prompts["stages"][1]["positive"]
    if workflow.bindings.secondary_negative:
        binding = workflow.bindings.secondary_negative
        graph[binding.node_id]["inputs"][binding.input_name] = prompts["stages"][1]["negative"]
    if workflow.bindings.secondary_seed:
        binding = workflow.bindings.secondary_seed
        graph[binding.node_id]["inputs"][binding.input_name] = seed
    if workflow.bindings.image:
        graph[workflow.bindings.image.node_id]["inputs"][workflow.bindings.image.input_name] = image_data
    graph[workflow.output_prefix.node_id]["inputs"][workflow.output_prefix.input_name] = (
        f"al1s-drawing/{prompt_id}/output")
    return ExecutionGraph(graph, _hash(graph, limit=MAX_GRAPH_BYTES + MAX_IMAGE_DATA),
                          workflow.bindings.output)


_MANAGED_CLASSES = {
    "AL1SRegionCrop": "AL1SManagedRegionCrop",
    "AL1SRegionStitch": "AL1SManagedRegionStitch",
    "AL1SPoseControl": "AL1SManagedPoseControl",
    "CheckpointLoaderSimple": "AL1SCheckpointLoader",
    "UNETLoader": "AL1SUNETLoader",
    "CLIPLoader": "AL1SCLIPLoader",
    "VAELoader": "AL1SVAELoader",
    "LoraLoaderModelOnly": "AL1SLoraLoaderModelOnly",
    "SkipLayerGuidanceDiTSimple": "AL1SSkipLayerGuidanceDiTSimple",
    "TemporalScoreRescaling": "AL1STemporalScoreRescaling",
    "LoraLoader": "AL1SLoraLoader",
    "CLIPSetLastLayer": "AL1SCLIPSetLastLayer",
    "UpscaleModelLoader": "AL1SUpscaleModelLoader",
    "ImageReceiver": "AL1SImageReceiver",
    "SaveImage": "AL1SSaveImage",
    "WD14Tagger|pysssss": "AL1SWD14Tagger",
}


def managed_graph(graph: dict, prompt_id: UUID, *, intermediate_source=None) -> ExecutionGraph:
    from .capabilities import _POLICIES

    if not isinstance(graph, dict) or not isinstance(prompt_id, UUID) or not 1 <= len(graph) <= 100:
        raise ValueError("drawing_workflow_invalid")
    result, outputs = deepcopy(graph), []
    for node_id, node in result.items():
        if (not isinstance(node_id, str) or not _NODE_ID.fullmatch(node_id) or not isinstance(node, dict)
                or set(node) != {"class_type", "inputs"} or not isinstance(node["inputs"], dict)):
            raise ValueError("drawing_workflow_invalid")
        kind = node["class_type"]
        if kind not in _POLICIES and kind != "WD14Tagger|pysssss":
            raise ValueError("drawing_node_unsupported")
        if kind in _POLICIES:
            for name, (input_type, _, _) in _POLICIES[kind][2].items():
                if input_type == "FLOAT" and type(node["inputs"].get(name)) is int:
                    node["inputs"][name] = float(node["inputs"][name])
        if kind in {"SaveImage", "WD14Tagger|pysssss"}:
            outputs.append(node_id)
        if kind == "SaveImage" and node["inputs"].get("filename_prefix") != f"al1s-drawing/{prompt_id}/output":
            raise ValueError("drawing_output_invalid")
        if kind in _MANAGED_CLASSES:
            if "al1s_prompt_id" in node["inputs"]:
                raise ValueError("drawing_input_unknown")
            node["class_type"] = _MANAGED_CLASSES[kind]
            node["inputs"]["al1s_prompt_id"] = str(prompt_id)
    if len(outputs) != 1:
        raise ValueError("drawing_output_invalid")
    regions = [node_id for node_id, node in result.items() if node["class_type"] == "AL1SManagedRegionCrop"]
    if regions:
        if len(regions) != 1:
            raise ValueError("drawing_workflow_invalid")
        for node in result.values():
            if node["class_type"] in {"AL1SUNETLoader", "AL1SCLIPLoader", "AL1SVAELoader", "AL1SCheckpointLoader"}:
                node["inputs"]["region_ready"] = [regions[0], 1]
    if intermediate_source is not None:
        link = _link(intermediate_source)
        if (not link or link[1] != 0 or result.get(link[0], {}).get("class_type") != "VAEDecode"
                or result[outputs[0]]["class_type"] != "AL1SSaveImage"):
            raise ValueError("drawing_output_invalid")
        final_link = _link(result[outputs[0]]["inputs"].get("images"))
        stitch = result.get(final_link[0], {}) if final_link and final_link[1] == 0 else {}
        if stitch.get("class_type") == "AL1SManagedRegionStitch":
            node_id = "al1s_region_intermediate"
            if node_id in result or len(result) >= 100:
                raise ValueError("drawing_workflow_invalid")
            result[node_id] = {"class_type": "AL1SManagedRegionStitch", "inputs": {
                "original": deepcopy(stitch["inputs"]["original"]), "edited": list(link),
                "region": deepcopy(stitch["inputs"]["region"]), "al1s_prompt_id": str(prompt_id)}}
            link = (node_id, 0)
        result[outputs[0]]["inputs"]["intermediate_image"] = list(link)
    return ExecutionGraph(result, _hash(result, limit=MAX_GRAPH_BYTES + MAX_IMAGE_DATA),
                          OutputBinding(node_id=outputs[0]))
