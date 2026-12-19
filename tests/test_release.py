"""Release checks must reject mislabeled binaries before publishing."""
import hashlib
import io
from contextlib import redirect_stderr
import tempfile
from types import SimpleNamespace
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
        marker = f"XA_AGENT_VER={release.AGENT_VERSION}+test\0".encode()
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

    def test_image_names_release_versions_and_promotion(self):
        self.assertEqual(release.image_name("owner/xa-buddy", "basic"), "ghcr.io/owner/xa-buddy")
        self.assertEqual(release.image_name("owner/xa-buddy", "python"), "ghcr.io/owner/xa-buddy-python")
        self.assertEqual(release.image_name("owner/xa-buddy", "voice"), "ghcr.io/owner/xa-buddy-voice")
        self.assertEqual(release.release_version("v1.2.3"), ("1.2.3", True))
        self.assertEqual(release.release_version("v1.2.3-rc.1"), ("1.2.3-rc.1", False))
        with redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                release.release_version("v1.2")
        with patch.object(release, "run") as run:
            release.promote_images(SimpleNamespace(
                tag="v1.2.3", candidate_tag="candidate-1", repository="Owner/Repo"))
            promoted = [call.args[0] for call in run.call_args_list]
        self.assertEqual(len(promoted), 9)
        self.assertIn(
            ["docker", "buildx", "imagetools", "create", "-t",
             "ghcr.io/owner/repo-voice:latest", "ghcr.io/owner/repo-voice:candidate-1"],
            promoted,
        )
        with patch.object(release, "run") as run:
            release.promote_images(SimpleNamespace(
                tag="v1.2.3-rc.1", candidate_tag="candidate-1", repository="Owner/Repo"))
            promoted = [call.args[0] for call in run.call_args_list]
        self.assertEqual(len(promoted), 3)
        self.assertIn(
            ["docker", "buildx", "imagetools", "create", "-t",
             "ghcr.io/owner/repo-python:1.2.3-rc.1", "ghcr.io/owner/repo-python:candidate-1"],
            promoted,
        )

    def test_agent_payload_requires_matching_arch_and_version(self):
        header = b"\x7fELF\x02\x01" + bytes(12) + b"\x3e\x00"
        marker = f"XA_AGENT_VER={release.AGENT_VERSION}+ci\0".encode()
        self.assertEqual(
            release.verify_agent_payload(header + marker, "x86_64", release.AGENT_VERSION),
            f"{release.AGENT_VERSION}+ci",
        )
        with redirect_stderr(io.StringIO()):
            with self.assertRaises(SystemExit):
                release.verify_agent_payload(header + marker, "aarch64", release.AGENT_VERSION)
            with self.assertRaises(SystemExit):
                release.verify_agent_payload(
                    header + b"XA_AGENT_VER=wrong\0", "x86_64", release.AGENT_VERSION)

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
