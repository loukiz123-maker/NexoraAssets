import importlib.util
import io
import json
from pathlib import Path
import subprocess
import tempfile
import unittest
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
spec = importlib.util.spec_from_file_location("nexora", ROOT / "tools" / "nexora.py")
nexora = importlib.util.module_from_spec(spec)
spec.loader.exec_module(nexora)


class PreparationTests(unittest.TestCase):
    def test_esr_versions_are_sorted_numerically(self):
        refs = ("a" * 40 + "\trefs/tags/FIREFOX_153_9_0esr_RELEASE\n" +
                "b" * 40 + "\trefs/tags/FIREFOX_153_10_0esr_RELEASE\n" +
                "c" * 40 + "\trefs/tags/FIREFOX_999_0_0esr_RELEASE^{}\n")
        self.assertEqual(nexora.latest_esr(refs)[1], "FIREFOX_153_10_0esr_RELEASE")
        with self.assertRaises(ValueError):
            nexora.latest_esr("not a valid tag")

    def test_build_uses_project_state_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.object(nexora, "verify", return_value=Path(tmp)), \
                 mock.patch.object(nexora, "command") as cmd, \
                 mock.patch.dict(nexora.os.environ, {}, clear=True):
                nexora.build(tmp)
            self.assertEqual(cmd.call_args.kwargs["env"]["MOZBUILD_STATE_PATH"], str(ROOT / "_work" / "mozbuild"))
            self.assertEqual(cmd.call_args.args[0][-1], "build")

    def test_smoke_uses_separate_profile_and_blank_page(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "source"
            binary = source / "obj-test" / "dist" / "bin" / "firefox"
            binary.parent.mkdir(parents=True)
            binary.write_text("#!/bin/sh\nexit 0\n")
            binary.chmod(0o755)
            with mock.patch.object(nexora, "ROOT", root), \
                 mock.patch.object(nexora, "verify", return_value=source), \
                 mock.patch.object(nexora, "command") as run:
                nexora.smoke(source, "about:blank")
            args = run.call_args.args[0]
            self.assertEqual(args[-1], "about:blank")
            self.assertEqual(args[1:3], ["--no-remote", "--profile"])
            profile = Path(args[3])
            self.assertTrue(profile.is_dir())
            self.assertTrue(profile.is_relative_to(root / "_work" / "test-profiles"))
            self.assertEqual(run.call_args.kwargs["env"]["MOZ_NO_REMOTE"], "1")

    def test_smoke_invokes_executable_with_test_profile(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "source"
            binary = source / "obj-test" / "dist" / "bin" / "firefox"
            binary.parent.mkdir(parents=True)
            log = root / "arguments"
            binary.write_text("#!/bin/sh\nprintf '%s\\n' \"$@\" > \"$TEST_OUTPUT\"\n")
            binary.chmod(0o755)
            with mock.patch.object(nexora, "ROOT", root), \
                 mock.patch.object(nexora, "verify", return_value=source), \
                 mock.patch.dict(nexora.os.environ, {"TEST_OUTPUT": str(log)}):
                nexora.smoke(source, "https://example.com/")
            args = log.read_text().splitlines()
            self.assertEqual(args[:2], ["--no-remote", "--profile"])
            self.assertEqual(args[-1], "https://example.com/")
            self.assertTrue(Path(args[2]).is_dir())

    def test_headless_uses_local_page_and_checks_png(self):
        import sys
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "source"
            binary = source / "obj-test" / "dist" / "bin" / "firefox"
            binary.parent.mkdir(parents=True)
            binary.write_text("#!" + sys.executable + "\n" + """
import struct, sys, urllib.request, zlib
with urllib.request.urlopen(sys.argv[-1]) as response:
    assert b'Gecko local test' in response.read()
out = sys.argv[sys.argv.index('--screenshot') + 1]
def chunk(name, data):
    return struct.pack('>I', len(data)) + name + data + struct.pack('>I', zlib.crc32(name + data))
header = struct.pack('>IIBBBBB', 800, 600, 8, 2, 0, 0, 0)
row = b'\\x00' + b'\\xff\\xff\\xff' * 800
with open(out, 'wb') as image:
    image.write(b'\\x89PNG\\r\\n\\x1a\\n' + chunk(b'IHDR', header) + chunk(b'IDAT', zlib.compress(row * 600)) + chunk(b'IEND', b''))
""")
            binary.chmod(0o755)
            with mock.patch.object(nexora, "ROOT", root), \
                 mock.patch.object(nexora, "verify", return_value=source):
                nexora.headless_test(source)
            screenshots = list((root / "_work" / "test-profiles").glob("*/local-test.png"))
            self.assertEqual(len(screenshots), 1)
            data = screenshots[0].read_bytes()
            screenshots[0].write_bytes(data[:-1])
            with self.assertRaises(ValueError):
                nexora.validate_png(screenshots[0])

    def test_headless_rejects_no_page_request(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "source"
            binary = source / "obj-test" / "dist" / "bin" / "firefox"
            binary.parent.mkdir(parents=True)
            binary.write_text("#!/bin/sh\nexit 0\n")
            binary.chmod(0o755)
            with mock.patch.object(nexora, "ROOT", root), \
                 mock.patch.object(nexora, "verify", return_value=source):
                with self.assertRaisesRegex(ValueError, "не запросил"):
                    nexora.headless_test(source)

    def test_smoke_refuses_unsafe_url_and_outside_binary(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            source = root / "source"
            binary = source / "obj-test" / "dist" / "bin" / "firefox"
            binary.parent.mkdir(parents=True)
            external = root / "external"
            external.write_text("#!/bin/sh\nexit 0\n")
            external.chmod(0o755)
            binary.symlink_to(external)
            with mock.patch.object(nexora, "ROOT", root), \
                 mock.patch.object(nexora, "verify", return_value=source), \
                 mock.patch.object(nexora, "command") as run:
                with self.assertRaises(ValueError):
                    nexora.smoke(source, "file:///etc/passwd")
                with self.assertRaises(ValueError):
                    nexora.smoke(source, "https://example.com")
                run.assert_not_called()
            self.assertFalse((root / "_work").exists())

    def test_pinned_upstream(self):
        data = nexora.upstream()
        self.assertEqual(len(data["commit"]), 40)
        self.assertTrue(data["ref"].startswith("FIREFOX_"))

    def test_invalid_source_and_ref_rejected(self):
        with tempfile.TemporaryDirectory() as tmp:
            lock = Path(tmp) / "lock.json"
            lock.write_text(json.dumps({"repository": "https://example.invalid", "ref": "x", "commit": "0" * 40}))
            with mock.patch.object(nexora, "LOCK", lock):
                with self.assertRaises(ValueError):
                    nexora.upstream()

    def test_prepare_does_not_overwrite_existing_directory(self):
        with tempfile.TemporaryDirectory() as tmp:
            existing = Path(tmp) / "firefox"
            existing.mkdir()
            keep = existing / "keep"
            keep.write_text("important")
            with mock.patch.object(nexora, "command") as cmd:
                with self.assertRaises(FileExistsError):
                    nexora.prepare(existing)
                cmd.assert_not_called()
            self.assertEqual(keep.read_text(), "important")

    def test_verify_refuses_modified_source(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp)
            (src / "mach").write_text("placeholder")
            with mock.patch.object(nexora, "command", side_effect=[nexora.upstream()["commit"] + "\n", " M file\n"]):
                with self.assertRaisesRegex(ValueError, "изменения"):
                    nexora.verify(src)

    def test_verify_refuses_wrong_revision(self):
        with tempfile.TemporaryDirectory() as tmp:
            with mock.patch.object(nexora, "command", return_value="0" * 40 + "\n"):
                with self.assertRaisesRegex(ValueError, "не совпадает"):
                    nexora.verify(tmp)

    def test_mismatched_clone_is_not_checked_out_or_removed(self):
        with tempfile.TemporaryDirectory() as tmp:
            src = Path(tmp) / "firefox"
            def fake_command(args, **kwargs):
                if args[1] == "clone":
                    src.mkdir()
                    (src / "keep").write_text("content")
                    return None
                if args[1] == "rev-parse":
                    return "0" * 40 + "\n"
                self.fail("checkout must not run")
            with mock.patch.object(nexora, "command", side_effect=fake_command):
                with self.assertRaisesRegex(ValueError, "не совпадает"):
                    nexora.prepare(src)
            self.assertEqual((src / "keep").read_text(), "content")


if __name__ == "__main__":
    unittest.main()
