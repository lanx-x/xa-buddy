import hashlib
import io
from pathlib import Path
from tempfile import TemporaryDirectory
import unittest
from unittest.mock import patch
from zipfile import ZipFile

from scripts import presets


def package(extra=None):
    data = io.BytesIO()
    with ZipFile(data, "w") as archive:
        archive.writestr("skill.toml", 'id="sample"\nversion="1"\nentrypoint="bin/run"')
        archive.writestr("bin/run", b"demo")
        archive.writestr("ui/index.html", b"test")
        if extra:
            archive.writestr(extra, b"bad")
    return data.getvalue()


def config(data):
    asset = {"url": "https://example.local/skill.zip", "sha256": hashlib.sha256(data).hexdigest()}
    return {"id": "sample", "version": "1", "amd64": asset, "arm64": asset}


class PresetTests(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.output = Path(temp.name) / "skills"

    def test_empty_is_offline(self):
        with patch("sys.argv", ["presets", "--arch", "amd64", "--output", str(self.output)]), \
             patch.object(presets.tomllib, "loads", return_value={"skills": []}), \
             patch.object(presets, "urlopen") as fetch:
            presets.main()
            fetch.assert_not_called()
            self.assertEqual(list(self.output.iterdir()), [])

    def test_stage(self):
        data = package()
        skill = config(data)
        presets.validate([skill])
        presets.unpack(skill, "arm64", data, self.output)
        self.assertTrue((self.output / "sample/bin/run").stat().st_mode & 0o111)
        self.assertEqual((self.output / "sample/ui/index.html").read_bytes(), b"test")

    def test_reject_bad_package(self):
        data = package()
        skill = config(data)
        with self.assertRaises(ValueError):
            presets.validate([skill, skill])
        with self.assertRaises(ValueError):
            presets.unpack(skill, "amd64", data + b"x", self.output)
        with self.assertRaises(ValueError):
            presets.unpack(dict(skill, version="2"), "amd64", data, self.output)
        bad = package("../outside")
        with self.assertRaises(ValueError):
            presets.unpack(config(bad), "amd64", bad, self.output)
        self.assertFalse(self.output.exists())
