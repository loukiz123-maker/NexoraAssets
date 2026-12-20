"""Structural tests with fake GI; they do not exercise a real GStreamer session."""
import importlib.util
import pathlib
import sys
import types
import unittest
from unittest import mock


class FakeElement:
    def __init__(self, kind):
        self.kind = kind

    def set_property(self, *_args):
        pass

    def link(self, _other):
        return True

    def get_name(self):
        return self.kind

    def connect(self, *_args):
        pass

    def get_static_pad(self, _name):
        return self

    def add_probe(self, *_args):
        pass


class FakePipeline:
    def add(self, _element):
        pass

    def get_bus(self):
        return self

    def add_signal_watch(self):
        pass

    def connect(self, *_args):
        pass

    def set_state(self, _state):
        return "ok"


class PortalPipelineTests(unittest.TestCase):
    def setUp(self):
        self.created = []
        self.missing = set()
        gst = types.SimpleNamespace(
            init=lambda _x: None,
            Pipeline=types.SimpleNamespace(new=lambda _name: FakePipeline()),
            ElementFactory=types.SimpleNamespace(make=self.make, find=lambda name: None if name in self.missing else object()),
            Caps=types.SimpleNamespace(from_string=lambda value: value),
            PadProbeType=types.SimpleNamespace(BUFFER=1),
            State=types.SimpleNamespace(PLAYING=1),
            StateChangeReturn=types.SimpleNamespace(FAILURE="failed"),
            util_set_object_arg=lambda *_args: None,
        )
        repo = types.ModuleType("gi.repository")
        repo.Gio = repo.GLib = repo.GstApp = types.SimpleNamespace()
        repo.Gst = gst
        gi = types.ModuleType("gi")
        gi.require_version = lambda *_args: None
        gi.repository = repo
        self.patch = mock.patch.dict(sys.modules, {"gi": gi, "gi.repository": repo})
        self.patch.start()
        self.addCleanup(self.patch.stop)
        spec = importlib.util.spec_from_file_location("portal_capture", pathlib.Path(__file__).parents[1] / "src/portal_capture.py")
        self.module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.module)

    def make(self, kind, _name):
        self.created.append(kind)
        return None if kind in self.missing else FakeElement(kind)

    def capture(self, preview_only):
        capture = self.module.Capture.__new__(self.module.Capture)
        capture.fd = 3
        capture.args = types.SimpleNamespace(preview_only=preview_only, no_preview=False, mp4=False,
            output="file.mkv", fps=30, height=0, bitrate=4000, desktop="", mic="",
            desktop_volume=1.0, mic_volume=1.0)
        return capture

    def test_preview_does_not_require_recording_plugins(self):
        self.missing = {"matroskamux", "x264enc"}
        self.capture(True).create_pipeline(5)
        self.assertIn("appsink", self.created)
        self.assertNotIn("matroskamux", self.created)
        self.assertNotIn("x264enc", self.created)

    def test_preflight_checks_only_plugins_needed_for_mode(self):
        self.missing = {"matroskamux", "avenc_aac"}
        self.module.check_plugins(self.capture(True).args)
        with self.assertRaisesRegex(RuntimeError, "matroskamux.*gst-plugins-good"):
            self.module.check_plugins(self.capture(False).args)
        self.missing = {"avenc_aac"}
        capture = self.capture(False)
        capture.args.mic = "test-mic"
        with self.assertRaisesRegex(RuntimeError, "avenc_aac.*gst-libav"):
            self.module.check_plugins(capture.args)

    def test_preflight_checks_audio_plugins_for_each_input(self):
        self.missing = {"pulsesrc"}
        for desktop, mic in (("monitor", ""), ("", "mic"), ("monitor", "mic")):
            capture = self.capture(False)
            capture.args.desktop, capture.args.mic = desktop, mic
            with self.subTest(desktop=desktop, mic=mic):
                with self.assertRaisesRegex(RuntimeError, "pulsesrc.*gst-plugins-good"):
                    self.module.check_plugins(capture.args)
        self.module.check_plugins(self.capture(False).args)

    def test_missing_matroska_explains_arch_package(self):
        self.missing = {"matroskamux"}
        with self.assertRaisesRegex(RuntimeError, "matroskamux.*gst-plugins-good"):
            self.capture(False).create_pipeline(5)


if __name__ == "__main__":
    unittest.main()
