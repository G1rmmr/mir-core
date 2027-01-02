"""Focused process-accounting and SDK profile comparison regressions."""

import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

import compare_player_profiles as profiles
import player_profiles


FRAMES = 31


def report(backend="Metal", ticks=FRAMES, adaptive_samples=1):
    return (
        "MIR renderer ready ms=12.345\r\n"
        f"테스트 GPU ({backend}) 640×360, {ticks} fixed ticks per run, 4.00 ms budget\r\n"
        "MIR fixed last frame rgba=0011223344556677\r\n"
        "fixed: 1 samples, p50/p95/p99/p99.9 in ms\r\n"
        f"adaptive: {adaptive_samples} samples, p50/p95/p99/p99.9 in ms\r\n"
    ).encode("utf-8")


class PackagingTest(unittest.TestCase):
    def test_strip_both_linux_copies_only_and_keep_the_cargo_binary(self):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            cargo = root / "cargo-player"
            cargo.write_bytes(b"symbols")

            def strip(args, **options):
                self.assertEqual(args[:2], ["strip", "--strip-unneeded"])
                self.assertTrue(options["check"])
                self.assertNotEqual(args[-1], cargo)
                args[-1].write_bytes(b"payload")

            with patch("player_profiles.subprocess.run", side_effect=strip) as run:
                for identity, _ in player_profiles.PROFILES:
                    for target in set(player_profiles.TARGETS.values()):
                        output = root / f"{target}-{identity}"
                        player_profiles.package_binary(cargo, output, target)
                        expected = b"payload" if target == "linux-x64" else b"symbols"
                        self.assertEqual(output.read_bytes(), expected)
                self.assertEqual(run.call_count, 2)
                self.assertEqual(cargo.read_bytes(), b"symbols")


class MeasurementTest(unittest.TestCase):
    def test_short_child_and_resident_allocation_have_distinct_peaks(self):
        python = Path(sys.executable)
        stdout, small = profiles.measure([python, "-S", "-c", "print('ready')"])
        self.assertEqual(stdout.strip(), b"ready")
        self.assertGreater(small, 0)

        touch_pages = ("data = bytearray(32 * 1024 * 1024)\n"
                       "for i in range(0, len(data), 4096): data[i] = 1")
        _, large = profiles.measure([python, "-S", "-c", touch_pages])
        self.assertGreater(large, small + 16 * 1024 * 1024)

    def test_windows_invalid_peak_and_failed_child_cannot_report_a_sample(self):
        command = [Path("mir-player.exe")]
        with (
            patch.object(profiles.sys, "platform", "win32"),
            patch.object(profiles.subprocess, "Popen") as popen,
            patch.object(profiles, "windows_peak_rss") as query,
        ):
            child = popen.return_value.__enter__.return_value
            child._handle = 1234
            child.communicate.return_value = b"ready", b"failed"
            child.returncode = 0
            query.return_value = 0
            with self.assertRaisesRegex(RuntimeError, "positive peak RSS"):
                profiles.measure(command)
            query.assert_called_once_with(1234)
            query.reset_mock()

            child.returncode = 2
            with self.assertRaisesRegex(RuntimeError, "exited 2: failed"):
                profiles.measure(command)
            query.assert_not_called()

    def test_missing_linux_timer_has_an_actionable_error(self):
        with patch.object(profiles.sys, "platform", "linux"), patch.object(profiles.shutil, "which", return_value=None):
            with self.assertRaisesRegex(RuntimeError, "requires GNU time"):
                profiles.measure([Path("mir-player")])

    def test_benchmark_output_checks_utf8_backend_and_rendered_counts(self):
        path = Path("mir-player")
        with patch.object(profiles, "measure") as measure:
            measure.return_value = report(), 123456
            sample = profiles.sample(path, path, path, FRAMES)
            self.assertEqual(sample["adapter"], "테스트 GPU (Metal)")
            self.assertEqual(sample["renderer_ms"], 12.345)
            measure.return_value = report(ticks=32), 123456
            with self.assertRaisesRegex(ValueError, "32 ticks per run"):
                profiles.sample(path, path, path, FRAMES)
            measure.return_value = report(adaptive_samples=0), 123456
            with self.assertRaisesRegex(ValueError, "0 adaptive samples"):
                profiles.sample(path, path, path, FRAMES)


class PairTest(unittest.TestCase):
    def setUp(self):
        folder = tempfile.TemporaryDirectory()
        self.addCleanup(folder.cleanup)
        root = Path(folder.name)
        self.manifest = root / "manifest.json"
        self.game = root / "game.json"
        self.replay = root / "replay.json"
        for path in (self.game, self.replay):
            path.write_bytes(b"{}")
        self.catalog = []
        for identity in ("base", "effects"):
            path = root / f"mir-{identity}"
            path.write_bytes(identity.encode("ascii"))
            self.catalog.append(dict(id=identity, file=path.name, audio=True, zero_alloc=True,
                                     post_fx=identity == "effects", size=path.stat().st_size,
                                     sha256=profiles.digest(path)))
        self.trace = b"".join(
            json.dumps({"tick": tick, "scene": "장면"}, ensure_ascii=False).encode("utf-8") + b"\n"
            for tick in range(FRAMES + 1)
        )

    def compare(self):
        self.manifest.write_text(json.dumps({"schema": 1, "players": self.catalog}), encoding="utf-8")
        return profiles.compare(self.manifest, self.game, self.replay, FRAMES, 1)

    def trace_result(self, command, **_):
        trace = self.trace if command[0].name == "mir-base" else self.trace.replace(b"\n", b"\r\n")
        return subprocess.CompletedProcess(command, 0, trace, b"")

    def test_paired_report_and_backend_mismatch(self):
        with (
            patch.object(profiles.subprocess, "run", side_effect=self.trace_result),
            patch.object(profiles, "measure", return_value=(report(), 123456)) as measure,
        ):
            result = self.compare()
            self.assertEqual(result["adapter"], "테스트 GPU (Metal)")
            self.assertEqual(result["players"]["base"]["median_peak_rss_bytes"], 123456)
            self.assertEqual(measure.call_count, 4)

            measure.side_effect = [(report(), 123456), (report(backend="Vulkan"), 123456)]
            with self.assertRaisesRegex(ValueError, "adapter changed for base"):
                self.compare()

    def test_trace_must_cover_each_requested_tick(self):
        with patch.object(profiles.subprocess, "run", side_effect=self.trace_result):
            self.trace = self.trace.replace(b'"tick": 31', b'"tick": 30')
            with self.assertRaisesRegex(ValueError, "trace tick 31"):
                self.compare()

    def test_checks_entire_manifest_before_starting_either_player(self):
        self.catalog[1]["sha256"] = "0" * 64
        with patch.object(profiles.subprocess, "run") as run:
            with self.assertRaisesRegex(ValueError, "Unexpected file or feature table for effects"):
                self.compare()
            run.assert_not_called()


if __name__ == "__main__":
    unittest.main()
