import gc
import sys
import unittest
from pathlib import Path
from unittest.mock import Mock, patch
from uuid import uuid4

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "al1s-deployment/comfy-resources"))

from al1s_resources import pose_nodes
from al1s_resources.registry import ResourceRegistry


def pose(*visible):
    points = [0.0] * 54
    for index in visible:
        points[index * 3 + 2] = 1.0
    return {"people": [{"pose_keypoints_2d": points}]}


class Model:
    pass


class FolderPaths:
    def get_filename_list(self, kind):
        return [pose_nodes._CONTROL_MODEL] if kind == "model_patches" else []


class PoseControlTest(unittest.TestCase):
    def setUp(self):
        self.prompt, self.service = str(uuid4()), str(uuid4())
        self.registry = ResourceRegistry(boot_id=str(uuid4()))
        self.digest = "a" * 64
        self.registry.register(self.prompt, self.service, "owner", "draw", self.digest,
                               self.registry.boot_id, [{"kind": "model_patches",
                                   "name": pose_nodes._CONTROL_MODEL, "size": 1, "sha256": "b" * 64}])
        self.registry.begin(self.prompt, self.service, "owner", "draw", self.digest)
        self.loader = Mock(return_value=Mock(load_model_patch=Mock(return_value=(Model(),))))
        self.control_model = Model()
        self.apply = Mock(return_value=Mock(diffsynth_controlnet=Mock(return_value=(self.control_model,))))
        self.classes = pose_nodes.build_pose_nodes(self.registry, {
            "DWPreprocessor": Model, "ModelPatchLoader": self.loader,
            "QwenImageDiffsynthControlnet": self.apply},
            current_job=lambda: (self.prompt, self.digest), folder_paths=FolderPaths(),
            verify_asset=lambda kind, name: "b" * 64)

    def test_pose_requires_visible_body_structure_for_each_person(self):
        self.assertFalse(pose_nodes._usable_pose({"people": []}))
        self.assertFalse(pose_nodes._usable_pose(pose(0, 1, 2, 3, 4)))
        self.assertTrue(pose_nodes._usable_pose(pose(1, 2, 3, 8, 9)))
        mixed = pose(1, 2, 3, 8, 9)
        mixed["people"].extend(pose(0, 1, 2)["people"])
        self.assertFalse(pose_nodes._usable_pose(mixed))

    def test_unusable_pose_or_disabled_strength_preserves_original_model(self):
        original, vae = Model(), Model()
        node = self.classes["AL1SManagedPoseControl"]()
        with patch.object(pose_nodes, "_pose_image", return_value=None) as detect:
            result = node.process(original, vae, object(), pose_nodes._CONTROL_MODEL, 0.65, self.prompt)
            self.assertIs(result[0], original)
            detect.assert_called_once()
        with patch.object(pose_nodes, "_pose_image") as detect:
            result = node.process(original, vae, object(), pose_nodes._CONTROL_MODEL, 0.0, self.prompt)
            self.assertIs(result[0], original)
            detect.assert_not_called()
        with patch.object(pose_nodes, "_pose_image", side_effect=RuntimeError("detector unavailable")):
            result = node.process(original, vae, object(), pose_nodes._CONTROL_MODEL, 0.65, self.prompt)
            self.assertIs(result[0], original)
        self.loader.assert_not_called()

    def test_usable_pose_is_applied_and_model_is_temporarily_owned(self):
        original, vae, pose_image = Model(), Model(), object()
        node = self.classes["AL1SManagedPoseControl"]()
        with patch.object(pose_nodes, "_pose_image", return_value=pose_image):
            result = node.process(original, vae, object(), pose_nodes._CONTROL_MODEL, 0.65, self.prompt)
        self.assertIs(result[0], self.control_model)
        self.assertTrue(self.registry.owns_value(self.control_model))
        self.apply.return_value.diffsynth_controlnet.assert_called_once()
        self.assertEqual(self.apply.return_value.diffsynth_controlnet.call_args.args[-2:], (pose_image, 0.65))

    def test_transient_tracking_does_not_keep_models_alive(self):
        model = Model()
        self.registry.track_transient(self.prompt, model)
        self.assertTrue(self.registry.owns_value(model))
        del model
        gc.collect()
        self.assertEqual(len(self.registry._transient), 0)


if __name__ == "__main__":
    unittest.main()
