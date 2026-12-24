"""Проверки переходов: пресеты, подстановки и (если есть ffmpeg) реальный рендер."""

import re
import shutil
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
sys.path.insert(0, str(ROOT / "tools"))

import render_transition as rt  # noqa: E402


def ffmpeg_path():
    import os
    return os.environ.get("NEXORA_FFMPEG") or shutil.which("ffmpeg")


class PresetTests(unittest.TestCase):
    def setUp(self):
        self.presets = rt.load_presets()

    def test_expected_transitions_present(self):
        expected = {
            "crossfade", "blur_dissolve", "slide_left", "slide_right", "slide_up",
            "slide_down", "zoom_punch", "whip_pan", "light_leak", "dip_white",
            "dip_black", "glitch",
        }
        self.assertTrue(expected <= set(self.presets), expected - set(self.presets))

    def test_graph_has_no_unresolved_placeholders(self):
        for pid, preset in self.presets.items():
            for easing in rt.EASINGS:
                with self.subTest(preset=pid, easing=easing):
                    graph = rt.build_graph(preset, width=1920, height=1080, fps=30,
                                           duration=preset["duration"], easing=easing)
                    self.assertNotIn("{", graph)
                    self.assertTrue(graph.endswith("[v]"))

    def test_easing_is_applied_to_time_expressions(self):
        expr = rt.ease_expr("ease_in_out_cubic", "T", 1.0)
        self.assertIn("T/1", expr)
        self.assertNotIn("{", expr)

    def test_duration_out_of_range_is_rejected(self):
        bad = {"id": "x", "name": "x", "description": "x", "category": "x",
               "duration": 99, "easing": "linear", "filter": "[a][b]blend[v]"}
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "x.json"
            import json
            path.write_text(json.dumps(bad), encoding="utf-8")
            with self.assertRaises(ValueError):
                rt.validate_preset(bad, path)


class RenderTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.ffmpeg = ffmpeg_path()
        if not cls.ffmpeg:
            raise unittest.SkipTest("ffmpeg не найден (задайте NEXORA_FFMPEG)")

    def test_every_preset_renders_with_expected_duration(self):
        presets = rt.load_presets()
        with tempfile.TemporaryDirectory() as tmp:
            for pid, preset in presets.items():
                with self.subTest(preset=pid):
                    out = Path(tmp) / f"{pid}.mp4"
                    rt.render(pid, out, width=320, height=180, fps=24, ffmpeg=self.ffmpeg,
                              presets=presets)
                    self.assertGreater(out.stat().st_size, 0)
                    info = subprocess.run([self.ffmpeg, "-hide_banner", "-i", str(out)],
                                          capture_output=True, text=True).stderr
                    m = re.search(r"Duration: (\d+):(\d+):([\d.]+)", info)
                    self.assertIsNotNone(m, info)
                    seconds = int(m[1]) * 3600 + int(m[2]) * 60 + float(m[3])
                    self.assertAlmostEqual(seconds, preset["duration"], delta=0.1)


if __name__ == "__main__":
    unittest.main()
