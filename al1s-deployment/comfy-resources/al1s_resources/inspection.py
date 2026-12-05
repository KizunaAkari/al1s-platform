import hashlib
import inspect
import os
import stat
import threading
from pathlib import Path, PureWindowsPath

from .safety import _not_link

ASSET_KINDS = {"checkpoints", "loras", "vae", "text_encoders", "diffusion_models",
               "upscale_models", "controlnet", "clip_vision", "model_patches"}
_CORE_NODES = {"CheckpointLoaderSimple", "UNETLoader", "CLIPLoader", "VAELoader", "LoraLoaderModelOnly",
               "LoraLoader", "CLIPSetLastLayer", "CLIPTextEncode",
               "EmptyLatentImage", "KSampler", "VAEDecode", "VAEDecodeTiled", "VAEEncode",
               "VAEEncodeTiled", "ImageScale", "ImageScaleBy", "LatentUpscaleBy", "SaveImage"}
_EXTRA_NODES = {"UpscaleModelLoader": "comfy_extras/nodes_upscale_model.py",
                "ImageUpscaleWithModel": "comfy_extras/nodes_upscale_model.py",
                "EmptyFlux2LatentImage": "comfy_extras/nodes_flux.py",
                "TextEncodeQwenImage21": "comfy_extras/nodes_qwen.py",
                "SkipLayerGuidanceDiTSimple": "comfy_extras/nodes_slg.py",
                "TemporalScoreRescaling": "comfy_extras/nodes_eps.py"}
_CUSTOM_NODES = {
    "AL1SPoseControl": ("custom_nodes/al1s_resources/pose_nodes.py",
        "08efb218aeaaa3a58fd80750256876d0f1c9f651b589f44b70cd0c8821bbdb5d"),
    "AL1SRegionCrop": ("custom_nodes/al1s_resources/nodes.py",
        "e7897e86669c43c2906600f5426547f8314bab8e8e8d05e7594089bbbdaa41d4"),
    "AL1SRegionStitch": ("custom_nodes/al1s_resources/nodes.py",
        "e7897e86669c43c2906600f5426547f8314bab8e8e8d05e7594089bbbdaa41d4"),
    "ImageReceiver": ("custom_nodes/ComfyUI-Impact-Pack/modules/impact/impact_pack.py",
        "53552ac51c53275738e6e06b1fce1bc54434a048feec75a54676593ca5d59623"),
    "WD14Tagger|pysssss": ("custom_nodes/comfyui-wd14-tagger/wd14tagger.py",
        "de0d5502f6ae11a32fbcabd447fb9c9d2e3b0d3c5d18a96715648614075d92f7"),
    "AILab_QwenVL_Advanced": ("custom_nodes/ComfyUI-QwenVL/py/AILab_QwenVL.py",
        "b7b00977c6b8780f58b82bd1f4dc9675cf2a0e7516ac743023ff44cce1b1578f"),
    "ShowText|pysssss": ("custom_nodes/ComfyUI-Custom-Scripts/py/show_text.py",
        "6d1a3164c7a11458e8d1a8eb99cdbe26717b02e5425eb7260d599977f774c951"),
    "UltimateSDUpscale": ("custom_nodes/ComfyUI_UltimateSDUpscale/usdu_nodes.py",
        "24033f0ac7d28bd89a889cacdef17dfc325d82d5e5e5aa4210dd48afb4628571"),
}
_POSE_NATIVE_FILES = {
    "comfy_extras/nodes_model_patch.py": "25e2e0ee146084f52ab34a39e3a4ab7ca5120acec7fe3007fcaeeca7ca463e39",
    "custom_nodes/comfyui_controlnet_aux/node_wrappers/dwpose.py": "e6d7f9c5c1078291e3a2b0a0bc222e19067f883d3556dd0a3e1bc798f9e185f0",
    "custom_nodes/comfyui_controlnet_aux/src/custom_controlnet_aux/dwpose/__init__.py": "25f8e088f870a9b7d64e2fdb77cac5ed3097a8533a7fe804454e6261ae9f5785",
    "custom_nodes/comfyui_controlnet_aux/src/custom_controlnet_aux/dwpose/wholebody.py": "538782a7fb6a33e3621386aa2647dcf0161e9f0fcdf494a3ee35c890e6ebb2df",
    "custom_nodes/comfyui_controlnet_aux/src/custom_controlnet_aux/dwpose/util.py": "cbca61587c806545a40b1e2a80c5bd39ed3db932232f1b20a95e5610e36351e0",
    "custom_nodes/comfyui_controlnet_aux/src/custom_controlnet_aux/dwpose/types.py": "305af4f3520ec4bb027507da2feb125d877599a2c806582b825a6c9c4a0ab75d",
    "custom_nodes/comfyui_controlnet_aux/src/custom_controlnet_aux/dwpose/body.py": "7e0d5a088398ddf2fdf6580eecf14197d05b6334b74a6e01c57b7484262ba835",
    "custom_nodes/comfyui_controlnet_aux/src/custom_controlnet_aux/dwpose/dw_onnx/cv_ox_det.py": "920a09469d3d719ff032861e78c8a94b85a87521c0efd88bb4aaf9bd281b690f",
    "custom_nodes/comfyui_controlnet_aux/src/custom_controlnet_aux/dwpose/dw_onnx/cv_ox_pose.py": "bce5b21be13a6ae5d9404669ea26c2b5ca0d94efa6a18e28a33310a38044a140",
    "custom_nodes/comfyui_controlnet_aux/src/custom_controlnet_aux/util.py": "bee0e5443e60a650bcdfffcb03512e95b7db64afa6d9c94fbf620afc879bdd11",
}
_ULTIMATE_FILES = {
    "__init__.py": "8b12e6c779d5b57e4b80fb72064301766d0769e95a7c2891cc37afc483b02d7c",
    "crop_model_patch.py": "806c3a76b85b0f66765f41100eed2e0c1d93e6823ec956eedff2596d50e58451",
    "gradio.py": "6b5adbb8026a0a087519d90fc49adefb81ef6d14cb1fc74e38ed39a36069e564",
    "modules/__init__.py": "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
    "modules/devices.py": "7bbda1601a7e9de664c710201df4f40fd8b77a8b9debcd367ab45953f75187db",
    "modules/images.py": "a18c6735f8c501088a6ccdf5da0e4d090a414b645a07f06685190c20d75a54d5",
    "modules/processing.py": "fb7e4a6a8eea080154b6e4386a029d74c3c15fc7b08b2452d863ea25397e5230",
    "modules/scripts.py": "c8d64737ddd6bf42aa425711980c797b07875e9b58fd2fa3587bdbe7bfa0847c",
    "modules/shared.py": "77a6bde95c5d4463eee419a179d61a1ad7b3b6c3d653fae42d0467b9c2811027",
    "modules/upscaler.py": "97a47a04d94a17cc6e11b537cf60e09c31efb51c7301c761e26a0091f4590d85",
    "repositories/__init__.py": "dcf79bc60f6d2a560597744e2c8c260b7e48eabdf8ff326238251fed2c5a3a33",
    "repositories/ultimate_sd_upscale/scripts/ultimate-upscale.py": "0abbb3df467ec17d852534de74484dce6710de7a4010ab25f194d2b3a089eb09",
    "usdu_patch.py": "957f216d844436252d80e6eb234f5a5314161c4105bf9686cb3a7908699c4792",
    "usdu_utils.py": "496465418f2e7f6c30cd9195f127739c114a2133e46448dc533274cd4aae81ef",
}


def _name(value):
    if not isinstance(value, str) or not value or len(value) > 512:
        raise ValueError("resource_asset_invalid")
    windows = PureWindowsPath(value)
    parts = value.replace("\\", "/").split("/")
    if (windows.drive or value.startswith(("/", "\\")) or any(part in {"", ".", ".."} for part in parts)
            or any(ord(char) < 32 or char in ':*?"<>|' for char in value)):
        raise ValueError("resource_asset_invalid")
    return value


def _asset_path(folder_paths, kind, name):
    raw = folder_paths.get_full_path(kind, name)
    if not isinstance(raw, str):
        raise ValueError("resource_asset_missing")
    path = Path(raw)
    resolved = path.resolve(strict=True)
    roots = []
    for value in folder_paths.get_folder_paths(kind):
        try:
            roots.append(Path(value).resolve(strict=True))
        except FileNotFoundError:
            continue
    for root in roots:
        try:
            relative = path.absolute().relative_to(root)
        except ValueError:
            continue
        current = root
        for part in relative.parts:
            current = current / part
            _not_link(current)
        if resolved == current.resolve(strict=True):
            return current
    raise ValueError("resource_asset_invalid")


def inspect_assets(folder_paths, assets, cache=None):
    if not isinstance(assets, list) or len(assets) > 100:
        raise ValueError("resource_asset_invalid")
    result, seen = [], set()
    for item in assets:
        if not isinstance(item, dict) or set(item) != {"kind", "name"} or item["kind"] not in ASSET_KINDS:
            raise ValueError("resource_asset_invalid")
        kind, name = item["kind"], _name(item["name"])
        if (kind, name) in seen:
            continue
        seen.add((kind, name))
        try:
            path = _asset_path(folder_paths, kind, name)
            before = _not_link(path)
            if not stat.S_ISREG(before.st_mode):
                raise ValueError("resource_asset_invalid")
            fd = os.open(path, os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_BINARY", 0))
            try:
                opened = os.fstat(fd)
                if (before.st_dev, before.st_ino) != (opened.st_dev, opened.st_ino):
                    raise ValueError("resource_asset_invalid")
                signature = (opened.st_dev, opened.st_ino, opened.st_size, opened.st_mtime_ns)
                checksum = cache.get(str(path), signature) if cache is not None else None
                if checksum is None:
                    digest = hashlib.sha256()
                    with os.fdopen(fd, "rb", closefd=False) as stream:
                        for chunk in iter(lambda: stream.read(1024 * 1024), b""):
                            digest.update(chunk)
                    checksum = digest.hexdigest()
                after = os.fstat(fd)
            finally:
                os.close(fd)
            final = _not_link(path)
            if ((opened.st_dev, opened.st_ino, opened.st_size, opened.st_mtime_ns)
                    != (after.st_dev, after.st_ino, after.st_size, after.st_mtime_ns)
                    or (final.st_dev, final.st_ino, final.st_size, final.st_mtime_ns) != signature):
                raise ValueError("resource_asset_changed")
            if cache is not None:
                cache.put(str(path), signature, checksum)
            result.append({"kind": kind, "name": name, "size": after.st_size, "sha256": checksum})
        except OSError as error:
            raise ValueError("resource_asset_missing") from error
    return result


class AssetHashCache:
    def __init__(self):
        self._lock, self._values = threading.Lock(), {}

    def get(self, path, signature):
        with self._lock:
            current = self._values.get(path)
            return current[1] if current and current[0] == signature else None

    def put(self, path, signature, checksum):
        with self._lock:
            if len(self._values) >= 256 and path not in self._values:
                self._values.pop(next(iter(self._values)))
            self._values[path] = (signature, checksum)


def inspect_dependencies(root, native_nodes, folder_paths, nodes, assets, *, cache=None):
    from .safety import CORE_HASHES, check_files

    if (not isinstance(nodes, list) or len(nodes) > 100
            or any(not isinstance(value, str) or len(value) > 80 for value in nodes)):
        raise ValueError("resource_node_invalid")
    root = Path(root).resolve(strict=True)
    paths, node_checksums = {}, {}
    for name in dict.fromkeys(nodes):
        if name in _CORE_NODES:
            relative, checksum = "nodes.py", CORE_HASHES["nodes.py"]
        elif name in _EXTRA_NODES:
            relative = _EXTRA_NODES[name]
            checksum = CORE_HASHES[relative]
        elif name in _CUSTOM_NODES:
            relative, checksum = _CUSTOM_NODES[name]
        else:
            raise ValueError("resource_node_unsupported")
        node = native_nodes.get(name)
        try:
            source = inspect.getsourcefile(node) if node is not None else None
        except TypeError:
            method = node.__dict__.get("upscale") if inspect.isclass(node) else None
            if (name != "UltimateSDUpscale" or getattr(node, "FUNCTION", None) != "upscale"
                    or not inspect.isfunction(method)):
                raise ValueError("resource_node_origin_invalid") from None
            source = inspect.getsourcefile(method)
        if not source or Path(source).resolve() != (root / relative).resolve():
            raise ValueError("resource_node_origin_invalid")
        paths[relative] = checksum
        node_checksums[name] = checksum
        if name == "UltimateSDUpscale":
            paths.update({"custom_nodes/ComfyUI_UltimateSDUpscale/" + path: digest
                          for path, digest in _ULTIMATE_FILES.items()})
        if name in {"AILab_QwenVL_Advanced", "AL1SRegionCrop"}:
            paths.update({
                "custom_nodes/ComfyUI-QwenVL/py/AILab_QwenVL.py": "b7b00977c6b8780f58b82bd1f4dc9675cf2a0e7516ac743023ff44cce1b1578f",
                "custom_nodes/ComfyUI-QwenVL/AILab_Utils.py": "ce82e87245b10172f4f8e9fb7040f44f0894d7be365658fa70297dfa8f9b330f",
                "custom_nodes/ComfyUI-QwenVL/hf_models.json": "ab0c675ed9e3dbcef537f05a764dfd6ce15186ff2d5134dcf99fafe8cbd4e2f4",
                "custom_nodes/ComfyUI-QwenVL/system_prompts.json": "86922aaf0f0d3d7a19e622eb8aa35affc4c1b087a89d655bb285c03f9a67f430",
            })
        if name == "AL1SRegionCrop":
            paths["custom_nodes/al1s_resources/moss_nodes.py"] = "10149211acc7d136164aebea80ea11f353ca97920616d9ee4a1f8e9050410831"
        if name == "AL1SPoseControl":
            for native_name, relative in (("DWPreprocessor", "custom_nodes/comfyui_controlnet_aux/node_wrappers/dwpose.py"),
                    ("ModelPatchLoader", "comfy_extras/nodes_model_patch.py"),
                    ("QwenImageDiffsynthControlnet", "comfy_extras/nodes_model_patch.py")):
                native = native_nodes.get(native_name)
                source = inspect.getsourcefile(native) if native is not None else None
                if not source or Path(source).resolve() != (root / relative).resolve():
                    raise ValueError("resource_node_origin_invalid")
            paths.update(_POSE_NATIVE_FILES)
    check_files(root, paths)
    if "WD14Tagger|pysssss" in nodes:
        module = inspect.getmodule(native_nodes["WD14Tagger|pysssss"])
        if module is None or not isinstance(getattr(module, "models_dir", None), str):
            raise ValueError("resource_tagger_model_invalid")
        check_files(Path(module.models_dir), {
            "wd-vit-tagger-v3.onnx": "35f23693620b668f4d53fd3c62bf65e40af739bc52c7eb0fbc49258b58d065b6",
            "wd-vit-tagger-v3.csv": "298633d94d0031d2081c0893f29c82eab7f0df00b08483ba8f29d1e979441217",
        })
    return {"nodes": [{"name": name, "sha256": node_checksums[name]} for name in dict.fromkeys(nodes)],
            "assets": inspect_assets(folder_paths, assets, cache=cache)}
