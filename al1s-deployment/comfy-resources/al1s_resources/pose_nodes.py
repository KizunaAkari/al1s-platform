import hashlib
import inspect
import json
import logging
import threading
from pathlib import Path

from .safety import _not_link, check_files

_CONTROL_MODEL = "qwen_image_2.1_fun_controlnet_union_int8_convrot.safetensors"
_POSE_FILES = {
    "yolox_l.onnx": "7860ae79de6c89a3c1eb72ae9a2756c0ccfbe04b7791bb5880afabd97855a411",
    "dw-ll_ucoco_384.onnx": "724f4ff2439ed61afb86fb8a1951ec39c6220682803b4a8bd4f598cd913b1843",
}
_detector_lock = threading.Lock()
_detector_cache = None


def _usable_pose(result):
    people = result.get("people") if isinstance(result, dict) else None
    if not isinstance(people, list) or not people:
        return False
    for person in people:
        points = person.get("pose_keypoints_2d") if isinstance(person, dict) else None
        if not isinstance(points, list) or len(points) < 42:
            return False
        visible = [index for index in range(min(18, len(points) // 3)) if points[index * 3 + 2] > 0]
        if (len(visible) < 5 or not set(visible).intersection({2, 5})
                or not set(visible).intersection({8, 11})):
            return False
    return True


def _detector(native):
    global _detector_cache
    module = inspect.getmodule(native)
    if module is None or not getattr(module, "__file__", None):
        raise ValueError("resource_pose_unavailable")
    root = Path(module.__file__).resolve().parents[1] / "ckpts" / "yzd-v" / "DWPose"
    with _detector_lock:
        signature = tuple((name, info.st_dev, info.st_ino, info.st_size, info.st_mtime_ns)
                          for name in _POSE_FILES for info in (_not_link(root / name),))
        if _detector_cache is not None and _detector_cache[0] == signature:
            return _detector_cache[1]
        check_files(root, _POSE_FILES)
        import onnxruntime as ort
        from custom_controlnet_aux.dwpose import DwposeDetector
        from custom_controlnet_aux.dwpose.wholebody import Wholebody, guess_onnx_input_shape_dtype

        body = Wholebody()
        body.det_filename, body.pose_filename = "yolox_l.onnx", "dw-ll_ucoco_384.onnx"
        body.det_model_type = body.pose_model_type = "ort"
        body.det = ort.InferenceSession(str(root / body.det_filename), providers=["CPUExecutionProvider"])
        body.pose = ort.InferenceSession(str(root / body.pose_filename), providers=["CPUExecutionProvider"])
        body.pose_input_size = guess_onnx_input_shape_dtype(body.pose_filename)[0]
        detector = DwposeDetector(body)
        _detector_cache = (signature, detector)
        return detector


def _pose_image(image, native):
    import numpy as np
    import torch

    if image.ndim != 4 or image.shape[0] != 1 or image.shape[-1] < 3:
        raise ValueError("resource_image_invalid")
    pixels = np.asarray((image[0, ..., :3].detach().cpu().numpy() * 255).clip(0, 255), dtype=np.uint8)
    pose, result = _detector(native)(pixels, detect_resolution=768, include_body=True,
                                    include_hand=False, include_face=False, output_type="np", image_and_json=True)
    if not _usable_pose(result):
        return None
    return torch.from_numpy(pose.astype(np.float32) / 255.0).unsqueeze(0)


def build_pose_nodes(registry, native_nodes, *, current_job, folder_paths, verify_asset):
    detector = native_nodes.get("DWPreprocessor")
    loader = native_nodes.get("ModelPatchLoader")
    control = native_nodes.get("QwenImageDiffsynthControlnet")
    if detector is None or loader is None or control is None or folder_paths is None:
        return {}

    class PoseControl:
        RETURN_TYPES = ("MODEL",)
        FUNCTION = "process"
        CATEGORY = "AL1S/image"

        @classmethod
        def INPUT_TYPES(cls):
            names = folder_paths.get_filename_list("model_patches")
            return {"required": {"model": ("MODEL",), "vae": ("VAE",), "image": ("IMAGE",),
                "control_model_name": ([_CONTROL_MODEL] if _CONTROL_MODEL in names else [],),
                "strength": ("FLOAT", {"default": 0.65, "min": 0.0, "max": 1.0, "step": 0.01})}}

        @classmethod
        def IS_CHANGED(cls, **_kwargs):
            return float("nan")

        def _apply(self, model, vae, image, control_model_name, strength, prompt=None):
            if control_model_name != _CONTROL_MODEL or not 0 <= strength <= 1:
                raise ValueError("resource_pose_invalid")
            if strength == 0:
                return (model,)
            try:
                pose = _pose_image(image, detector)
            except Exception as error:
                logging.getLogger(__name__).warning("pose_control_fallback:%s", type(error).__name__)
                return (model,)
            if pose is None:
                logging.getLogger(__name__).info("pose_control_fallback:no_usable_pose")
                return (model,)
            if prompt is None:
                patch = loader().load_model_patch(control_model_name)[0]
            else:
                expected = registry.asset_hash(prompt, "model_patches", control_model_name)
                if verify_asset("model_patches", control_model_name) != expected:
                    raise ValueError("resource_asset_changed")
                key = hashlib.sha256(json.dumps(["pose_patch", expected]).encode()).hexdigest()
                value = registry.cached(key)
                if value is None:
                    value = loader().load_model_patch(control_model_name)
                patch = registry.remember(prompt, key, value)[0]
            modified = control().diffsynth_controlnet(model, patch, vae, pose, strength)[0]
            if prompt is not None:
                registry.track_transient(prompt, modified)
            logging.getLogger(__name__).info("pose_control_applied:strength=%s", strength)
            return (modified,)

        def process(self, model, vae, image, control_model_name, strength):
            return self._apply(model, vae, image, control_model_name, strength)

    class ManagedPoseControl(PoseControl):
        CATEGORY = "AL1S/internal"

        @classmethod
        def INPUT_TYPES(cls):
            result = super().INPUT_TYPES()
            result["required"]["al1s_prompt_id"] = ("STRING", {"default": ""})
            return result

        def process(self, model, vae, image, control_model_name, strength, al1s_prompt_id):
            current = current_job()
            if not isinstance(current, tuple) or len(current) != 2 or current[0] != al1s_prompt_id:
                raise ValueError("resource_job_conflict")
            registry.require_started(al1s_prompt_id, current[1])
            return self._apply(model, vae, image, control_model_name, strength, al1s_prompt_id)

    return {"AL1SPoseControl": PoseControl, "AL1SManagedPoseControl": ManagedPoseControl}
