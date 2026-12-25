"""Regression checks for the bounded native cache; no real build/cache required."""

import importlib.util
import os
from pathlib import Path
import tempfile
import unittest
from unittest.mock import patch

spec = importlib.util.spec_from_file_location("ci_cache", Path(__file__).with_name("stage-ci-dependencies.py"))
cache = importlib.util.module_from_spec(spec)
spec.loader.exec_module(cache)


class CacheTest(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        self.profile = self.root / "debug"
        self.slot = self.root / "cache"
        self.output = self.root / "output"
        for package in ("dependency-abc", "mir-engine-xyz"):
            path = self.profile / "build" / package
            path.mkdir(parents=True)
            (path / "artifact").write_bytes(b"compile")
        (self.profile / "mir").write_bytes(b"product")

    def test_exact_restore_only(self):
        with patch.object(cache, "MIN_FREE", 0), patch.dict(os.environ, {"GITHUB_OUTPUT": str(self.output)}):
            cache.stage(self.profile, self.slot)
            self.assertIn("ready=true", self.output.read_text())
            self.assertTrue((self.profile / "mir").is_file())
            self.assertTrue((self.profile / "build/mir-engine-xyz/artifact").is_file())
            restored = self.root / "fresh"
            cache.restore(restored, self.slot, True)
            self.assertTrue((restored / "build/dependency-abc/artifact").is_file())
            self.assertFalse((restored / "build/mir-engine-xyz").exists())

    def test_oversized_entry_removed(self):
        with patch.object(cache, "MIN_FREE", 0), patch.object(cache, "MAX_BYTES", 1):
            cache.stage(self.profile, self.slot)
            self.assertFalse(self.slot.exists())
            self.assertFalse(self.output.exists())

    def test_partial_or_missed_entry_discarded(self):
        self.slot.mkdir()
        (self.slot / "partial").write_bytes(b"partial")
        cache.restore(self.root / "fresh", self.slot, True)
        self.assertFalse(self.slot.exists())
        self.assertFalse((self.root / "fresh").exists())


if __name__ == "__main__":
    unittest.main()
