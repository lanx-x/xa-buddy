"""Release checks must reject mislabeled binaries before publishing."""
import hashlib
import io
from contextlib import redirect_stderr
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from scripts import release


class ReleaseTests(unittest.TestCase):
    def setUp(self):
        work = tempfile.TemporaryDirectory()
        self.addCleanup(work.cleanup)
        self.root = Path(work.name)

    def test_linux_agent_requires_matching_machine_and_version(self):
        path = self.root / "xa-agent-linux-aarch64"
        header = b"\x7fELF\x02\x01" + bytes(12) + b"\xb7\x00"
        marker = f"XA_AGENT_VER={release.VERSION}+test\0".encode()
        path.write_bytes(header + marker)
        self.assertEqual(release.verify(path), hashlib.sha256(header + marker).hexdigest())
        for invalid in (header, header + b"XA_AGENT_VER=wrong\0",
                        header[:-2] + b"\x3e\x00" + marker, header + marker[:-1]):
            path.write_bytes(invalid)
            with self.assertRaises(ValueError):
                release.verify(path)

    def test_macos_requires_matching_cpu(self):
        path = self.root / "xa-server-macos-aarch64"
        path.write_bytes(b"\xcf\xfa\xed\xfe\x0c\x00\x00\x01")
        release.verify(path)
        with self.assertRaises(ValueError):
            release.verify(path.rename(self.root / "xa-server-macos-x86_64"))

    def test_demo_bundle_cannot_be_published(self):
        web = self.root / "packages/xa-web/dist"
        web.mkdir(parents=True)
        (web / "index.html").touch()
        (web / "404.html").touch()
        with (
            patch.object(release, "ROOT", self.root),
            patch.object(release, "OUT", self.root),
            patch("sys.argv", ["release.py", "server-macos"]),
            redirect_stderr(io.StringIO()) as stderr,
            patch("subprocess.run") as run,
        ):
            with self.assertRaises(SystemExit) as error:
                release.main()
            self.assertEqual(error.exception.code, 2)
            self.assertIn("production Web UI", stderr.getvalue())
            run.assert_not_called()
