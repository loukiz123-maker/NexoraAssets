"""Exercise the installer without installing software or using the real home."""
import os
import pathlib
import shutil
import subprocess
import tempfile
import unittest


ROOT = pathlib.Path(__file__).resolve().parents[1]


class InstallerTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="nexora-installer-test-")
        self.addCleanup(self.tmp.cleanup)
        root = pathlib.Path(self.tmp.name)
        self.project = root / "project"
        self.home = root / "home"
        self.commands = root / "commands"
        (self.project / "assets").mkdir(parents=True)
        (self.project / "target/release").mkdir(parents=True)
        self.home.mkdir()
        self.commands.mkdir()
        shutil.copy(ROOT / "install-app.sh", self.project / "install-app.sh")
        for name in ("nexora-rec.svg", "nexora-rec.desktop"):
            shutil.copy(ROOT / "assets" / name, self.project / "assets" / name)
        cargo = self.commands / "cargo"
        cargo.write_text("#!/bin/sh\nexit 0\n")
        cargo.chmod(0o755)
        executable = self.project / "target/release/nexora-rec"
        executable.write_text("#!/bin/sh\nprintf 'new version\\n'\n")
        executable.chmod(0o755)
        self.destination = self.home / "Nexora/Bin/nexora-rec"
        self.destination.parent.mkdir(parents=True)
        self.env = dict(os.environ, HOME=str(self.home), XDG_DATA_HOME=str(self.home / ".local/share"),
                        PATH=str(self.commands) + os.pathsep + os.environ["PATH"])

    def install(self):
        return subprocess.run(["sh", str(self.project / "install-app.sh")], env=self.env,
                              stdout=subprocess.PIPE, stderr=subprocess.PIPE, text=True, timeout=15)

    def test_replaces_running_executable_without_stopping_it(self):
        shutil.copy("/bin/sleep", self.destination)
        child = subprocess.Popen([str(self.destination), "30"])
        try:
            result = self.install()
            self.assertEqual(result.returncode, 0, result.stderr)
            self.assertIsNone(child.poll(), "The existing process should continue running")
            new = subprocess.run([str(self.destination)], capture_output=True, text=True, check=True)
            self.assertEqual(new.stdout, "new version\n")
            self.assertTrue(os.access(self.destination, os.X_OK))
            self.assertFalse(list(self.destination.parent.glob(".nexora-rec.*")))
        finally:
            child.terminate()
            child.wait(timeout=5)

    def test_does_not_replace_a_symlink(self):
        target = self.home / "existing-file"
        target.write_text("do not change")
        self.destination.symlink_to(target)
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertTrue(self.destination.is_symlink())
        self.assertEqual(target.read_text(), "do not change")

    def test_build_failure_leaves_previous_executable_untouched(self):
        self.destination.write_text("old executable")
        (self.commands / "cargo").write_text("#!/bin/sh\nexit 1\n")
        result = self.install()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.destination.read_text(), "old executable")


if __name__ == "__main__":
    unittest.main()
