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
