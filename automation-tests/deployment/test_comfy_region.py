import sys
import unittest
from pathlib import Path
from unittest.mock import Mock, patch

import torch

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "al1s-deployment/comfy-resources"))

from al1s_resources import nodes


class FakeVision:
    RETURN_TYPES = ("STRING",)
    response = '{"mode":"local","bbox_2d":[300,300,500,600]}'

    def __init__(self):
        self.model = None

    def process(self, **kwargs):
        if isinstance(self.response, Exception):
            raise self.response
        return (self.response,)


def graph():
    return {"5": {"class_type": "TextEncodeQwenImage21", "inputs": {
                "images.image_1": ["17", 0], "prompt": "Change the red umbrella"}},
            "11": {"class_type": "CLIPTextEncode", "inputs": {"text": "blue umbrella"}},
            "14": {"class_type": "KSampler", "inputs": {"positive": ["11", 0]}}}


class RegionWorkflowTest(unittest.TestCase):
    def setUp(self):
        FakeVision.response = '{"mode":"local","bbox_2d":[300,300,500,600]}'
        self.registry = Mock()
        self.registry.cached.return_value = None
        self.classes = nodes.build_nodes(self.registry, {"AILab_QwenVL_Advanced": FakeVision},
                                         current_job=lambda: None, folder_paths=object())
        self.image = torch.full((1, 768, 1024, 3), 0.25)

    def test_crop_expands_bbox_and_stitch_preserves_outside(self):
        with patch.object(nodes, "_check_vision_assets"):
            crop, region = self.classes["AL1SRegionCrop"]().process(self.image, prompt=graph(), unique_id="17")
        x0, y0, x1, y1 = region["bounds"]
        self.assertLess(x0, 307)
        self.assertLess(y0, 230)
        self.assertGreater(x1, 512)
        self.assertGreater(y1, 460)
        self.assertEqual((x1 - x0) % 32, 0)
        self.assertEqual((y1 - y0) % 32, 0)
        output, = self.classes["AL1SRegionStitch"]().process(self.image, torch.ones_like(crop), region)
        self.assertEqual(tuple(output.shape), tuple(self.image.shape))
        self.assertTrue(torch.equal(output[:, :y0], self.image[:, :y0]))
        self.assertTrue(torch.equal(output[:, y1:], self.image[:, y1:]))
        self.assertTrue(torch.equal(output[:, y0:y1, :x0], self.image[:, y0:y1, :x0]))
        self.assertTrue(torch.equal(output[:, y0:y1, x1:], self.image[:, y0:y1, x1:]))
        self.assertGreater(output[0, (y0 + y1) // 2, (x0 + x1) // 2, 0].item(), 0.9)

    def test_global_or_invalid_localization_falls_back_to_full_image(self):
        for response in ('{"mode":"global"}', '{"bbox_2d":[900,0,100,200]}',
                         '{"bbox_2d":[0.1,0.2,0.5,0.8]}', RuntimeError("unavailable")):
            FakeVision.response = response
            with patch.object(nodes, "_check_vision_assets"):
                crop, region = self.classes["AL1SRegionCrop"]().process(self.image, prompt=graph(), unique_id="17")
            self.assertEqual(region["bounds"], (0, 0, 1024, 768))
            self.assertTrue(torch.equal(crop, self.image))

    def test_prompt_is_read_from_both_connected_stages(self):
        self.assertEqual(nodes._region_instructions(graph(), "17"), ("Change the red umbrella", "blue umbrella"))
        self.assertEqual(nodes._region_instructions(graph(), "99"), ("", ""))


if __name__ == "__main__":
    unittest.main()
