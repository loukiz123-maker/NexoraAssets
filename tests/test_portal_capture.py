"""Structural tests with fake GI; they do not exercise a real GStreamer session."""
import importlib.util
import pathlib
import subprocess
import sys
import types
import unittest
from unittest import mock


class FakeElement:
    def __init__(self, kind):
        self.kind = kind
        self.properties = {}

    def set_property(self, name, value):
        self.properties[name] = value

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
        self.elements = []
        self.missing = set()
        gst = types.SimpleNamespace(
            init=lambda _x: None,
            Pipeline=types.SimpleNamespace(new=lambda _name: FakePipeline()),
            ElementFactory=types.SimpleNamespace(make=self.make, find=lambda name: None if name in self.missing else object()),
            Caps=types.SimpleNamespace(from_string=lambda value: value),
            PadProbeType=types.SimpleNamespace(BUFFER=1),
            PadProbeReturn=types.SimpleNamespace(OK="ok", DROP="drop"),
            MessageType=types.SimpleNamespace(ERROR=1, ELEMENT=2, EOS=3),
            State=types.SimpleNamespace(PLAYING=1, NULL=0),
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
        element = FakeElement(kind)
        self.elements.append(element)
        return None if kind in self.missing else element

    def capture(self, preview_only):
        capture = self.module.Capture.__new__(self.module.Capture)
        capture.fd = 3
        capture.args = types.SimpleNamespace(preview_only=preview_only, no_preview=False, mp4=False,
            output="file.mkv", fps=30, height=0, bitrate=4000, desktop="", mic="",
            desktop_volume=1.0, mic_volume=1.0, low_memory=False)
        return capture

    def test_preview_does_not_require_recording_plugins(self):
        self.missing = {"matroskamux", "x264enc"}
        self.capture(True).create_pipeline(5)
        self.assertIn("appsink", self.created)
        self.assertNotIn("matroskamux", self.created)
        self.assertNotIn("x264enc", self.created)

    def test_preview_does_not_force_a_ten_fps_caps(self):
        self.capture(False).create_pipeline(5)
        caps = [item.properties.get("caps", "") for item in self.elements if item.kind == "capsfilter"]
        self.assertTrue(any("framerate=30/1" in cap for cap in caps))
        self.assertTrue(any("format=RGBA" in cap and "framerate" not in cap for cap in caps))

    def test_queues_are_bounded_for_recording_and_preview(self):
        self.capture(False).create_pipeline(5)
        queues = [element for element in self.elements if element.kind == "queue"]
        self.assertEqual(len(queues), 2)
        self.assertEqual([q.properties["max-size-buffers"] for q in queues], [2, 1])
        self.assertTrue(all(q.properties["max-size-bytes"] == 16 * 1024 * 1024 for q in queues))
        self.assertTrue(all(q.properties["leaky"] == 2 for q in queues))

    def test_low_memory_mode_limits_x264_threads_only_when_requested(self):
        capture = self.capture(False)
        capture.args.low_memory = True
        capture.create_pipeline(5)
        encoder = next(element for element in self.elements if element.kind == "x264enc")
        self.assertEqual(encoder.properties["threads"], 4)
        self.elements.clear()
        self.capture(False).create_pipeline(5)
        encoder = next(element for element in self.elements if element.kind == "x264enc")
        self.assertNotIn("threads", encoder.properties)

    def test_preview_throttle_drops_only_preview_buffers(self):
        capture = self.capture(True)
        capture.next_preview_time = 0.0
        with mock.patch.object(self.module.time, "monotonic", side_effect=[1.0, 1.05, 1.11]):
            self.assertEqual(capture.preview_throttle(None, None), "ok")
            self.assertEqual(capture.preview_throttle(None, None), "drop")
            self.assertEqual(capture.preview_throttle(None, None), "ok")

    def test_unexpected_eos_is_an_error_not_success(self):
        capture = self.capture(False)
        capture.stopping = False
        capture.result = 0
        capture.loop = types.SimpleNamespace(quit=mock.Mock())
        capture.bus_message(None, types.SimpleNamespace(type=3))
        self.assertEqual(capture.result, 1)
        capture.loop.quit.assert_called_once()

    def test_stop_before_pipeline_is_idempotent(self):
        capture = self.capture(False)
        capture.stopping = False
        capture.pipeline = None
        capture.result = 1
        capture.loop = types.SimpleNamespace(quit=mock.Mock())
        self.assertFalse(capture.stop())
        self.assertFalse(capture.stop())
        self.assertEqual(capture.result, 0)
        capture.loop.quit.assert_called_once()

    def test_portal_response_accepts_optional_user_data(self):
        capture = self.capture(True)
        capture.sequence = 0
        capture.session = None
        capture.request_subscription = None
        capture.request = None
        callbacks = []
        class Bus:
            def get_unique_name(self): return ":1.25"
            def signal_subscribe(self, *args):
                callbacks.append(args[-1])
                return 42
            def signal_unsubscribe(self, subscription):
                self.unsubscribed = subscription
            def call_sync(self, *_args):
                return types.SimpleNamespace(unpack=lambda: ("/org/freedesktop/portal/desktop/request/1_25/nexora_{}_1".format(self_pid),))
        self_pid = self.module.os.getpid()
        capture.bus = Bus()
        self.module.Gio.DBusSignalFlags = types.SimpleNamespace(NONE=0)
        self.module.Gio.DBusCallFlags = types.SimpleNamespace(NONE=0)
        self.module.GLib.Variant = lambda *_args: None
        self.module.GLib.VariantType = types.SimpleNamespace(new=lambda _value: None)
        on_response = mock.Mock()
        capture.request_portal("CreateSession", {}, on_response)
        result = types.SimpleNamespace(unpack=lambda: (0, {"session_handle": "session"}))
        callbacks[0](None, None, None, None, None, result, None)
        on_response.assert_called_once_with({"session_handle": "session"})
        self.assertEqual(capture.bus.unsubscribed, 42)
        self.assertIsNone(capture.request_subscription)
        capture.fail = mock.Mock()
        malformed = types.SimpleNamespace(unpack=mock.Mock(side_effect=ValueError("неверный ответ")))
        callbacks[0](None, None, None, None, None, malformed)
        self.assertIn("CreateSession", capture.fail.call_args.args[0])
        self.assertIn("неверный ответ", capture.fail.call_args.args[0])

    def test_gstreamer_error_includes_failing_element(self):
        capture = self.capture(False)
        capture.stopping = False
        capture.result = 0
        capture.loop = types.SimpleNamespace(quit=mock.Mock())
        event = types.SimpleNamespace(type=1, src=types.SimpleNamespace(get_name=lambda: "pipewiresrc0"),
                                      parse_error=lambda: ("ошибка потока", "debug"))
        with mock.patch.object(self.module, "message") as report:
            capture.bus_message(None, event)
        self.assertIn("pipewiresrc0", report.call_args.args[0])
        self.assertEqual(capture.result, 1)
        capture.loop.quit.assert_called_once()

    def test_real_helper_process_reports_missing_plugin(self):
        # Run the real helper entry point in a child; only GI is replaced.
        helper = str(pathlib.Path(__file__).parents[1] / "src/portal_capture.py")
        bootstrap = """
import runpy, sys, types
gi = types.ModuleType('gi')
gi.require_version = lambda *args: None
repo = types.ModuleType('gi.repository')
repo.Gio = repo.GLib = repo.GstApp = types.SimpleNamespace()
repo.Gst = types.SimpleNamespace(init=lambda *_: None,
    ElementFactory=types.SimpleNamespace(find=lambda name: None if name == 'matroskamux' else object()))
gi.repository = repo
sys.modules['gi'] = gi
sys.modules['gi.repository'] = repo
sys.argv = [sys.argv[1], '--output', '/unused/recording.mkv', '--no-preview']
runpy.run_path(sys.argv[0], run_name='__main__')
"""
        result = subprocess.run([sys.executable, "-c", bootstrap, helper], capture_output=True, text=True, timeout=10)
        self.assertEqual(result.returncode, 1)
        self.assertIn("NEXORA_ERROR:", result.stderr)
        self.assertIn("matroskamux", result.stderr)
        self.assertIn("gst-plugins-good", result.stderr)
        self.assertEqual(result.stdout, "")

    def test_revoked_session_reports_failure(self):
        capture = self.capture(False)
        capture.stopping = False
        capture.result = 0
        capture.loop = types.SimpleNamespace(quit=mock.Mock())
        capture.session_closed()
        self.assertEqual(capture.result, 1)
        capture.loop.quit.assert_called_once()

    def test_cleanup_continues_after_individual_failures_and_is_idempotent(self):
        capture = self.capture(False)
        capture.pipeline = types.SimpleNamespace(set_state=mock.Mock(side_effect=RuntimeError("ошибка остановки")))
        capture.request_subscription, capture.session_subscription = 10, 20
        capture.request, capture.session = "/request", "/session"
        capture.fd = 123
        capture.bus = types.SimpleNamespace(
            signal_unsubscribe=mock.Mock(side_effect=[RuntimeError("отключено"), None]),
            call_sync=mock.Mock(side_effect=[RuntimeError("уже закрыт"), None]))
        self.module.Gio.DBusCallFlags = types.SimpleNamespace(NONE=0)
        with mock.patch.object(self.module.os, "close") as close_fd, mock.patch.object(self.module, "message"):
            capture.cleanup()
            capture.cleanup()
        close_fd.assert_called_once_with(123)
        self.assertEqual(capture.bus.signal_unsubscribe.call_count, 2)
        self.assertEqual(capture.bus.call_sync.call_count, 2)
        self.assertIsNone(capture.pipeline)
        self.assertIsNone(capture.fd)
        self.assertIsNone(capture.session)
        self.assertIsNone(capture.request)

    def test_storage_warning_does_not_change_files(self):
        with mock.patch.object(self.module.shutil, "disk_usage", return_value=types.SimpleNamespace(free=1024)):
            with self.assertRaisesRegex(RuntimeError, "менее 128 МиБ"):
                self.module.check_storage("/tmp/output.mkv")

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

    def test_screenshot_plugins_are_from_good_package_on_arch(self):
        self.missing = {"aacparse", "level", "matroskamux", "pulsesrc"}
        capture = self.capture(False)
        capture.args.desktop = "test.monitor"
        with self.assertRaises(RuntimeError) as error:
            self.module.check_plugins(capture.args)
        text = str(error.exception)
        for plugin in sorted(self.missing):
            self.assertIn(plugin, text)
        self.assertIn("gst-plugins-good", text)
        self.assertNotIn("gst-plugins-bad", text)

    def test_h264_parser_arch_hint(self):
        self.missing = {"h264parse"}
        with self.assertRaisesRegex(RuntimeError, "h264parse.*gst-plugins-bad-libs"):
            self.module.check_plugins(self.capture(False).args)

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
