"""Run with python3 -m unittest discover -s scripts -p 'test_benchmark*.py'."""

import io
import shutil
import tempfile
import threading
import unittest
from pathlib import Path
from unittest.mock import patch

import benchmark_pipe as pipe
import pipe_peer


class PipeTests(unittest.TestCase):
    def test_peer_only_accepts_expected_local_launches(self):
        self.assertEqual(
            pipe_peer.peer_command(["-T", "--", "bench-peer", "sy", "__serve"], "/sy"),
            ["/sy", "__serve"],
        )
        server = ["--server", "--sender", "-logDtpr", ".", "/tmp/a b/"]
        self.assertEqual(
            pipe_peer.peer_command(["bench-peer", "rsync", *server], "/rsync"),
            ["/rsync", *server],
        )
        for args in (["bench-peer", "rsync"], ["other", "rsync", *server]):
            with self.assertRaises(ValueError):
                pipe_peer.peer_command(args, "/rsync")

    def test_delayed_chunks_share_one_flight(self):
        # Model a burst read at t=0 regardless of thread scheduling.
        writer = threading.current_thread()
        clock = 0.0

        def advance(seconds):
            nonlocal clock
            clock += seconds

        with (
            patch.object(pipe_peer.sys, "stdout") as output,
            patch.object(pipe_peer, "time") as timer,
        ):
            output.buffer = io.BytesIO()
            timer.monotonic.side_effect = lambda: (
                clock if threading.current_thread() is writer else 0.0
            )
            timer.sleep.side_effect = advance
            data = b"a" * 65536 + b"b"
            pipe_peer.relay(io.BytesIO(data), 0.03)
            self.assertEqual(output.buffer.getvalue(), data)
            timer.sleep.assert_called_once_with(0.03)

    def test_rate_serializes_burst_without_repeating_latency(self):
        output = io.BytesIO()
        data = b"x" * 131072
        with patch.object(pipe_peer, "time") as timer:
            timer.monotonic.return_value = 0
            total = pipe_peer.relay(io.BytesIO(data), 0.125, 65536, output)
        self.assertEqual(total, len(data))
        self.assertEqual(output.getvalue(), data)
        self.assertEqual(
            [call.args[0] for call in timer.sleep.call_args_list], [1.125, 2.125]
        )

    def test_deletion_preview_requires_counts_and_itemized_names(self):
        manifest = {"keep": [1, "digest"]}
        basis = {**manifest, **{f"file{i}": [1024, "digest"] for i in range(128)}}
        summary = (
            "0 created, 0 updated, 1 skipped, 128 deleted, "
            "0 backups, 0 dirs, 0 bytes, 0 sources removed"
        )
        pipe.verify_output("sy", "delete", summary, manifest, basis)
        for field in ("128 deleted", "1 skipped", "0 bytes", "0 updated"):
            with self.assertRaises(ValueError):
                pipe.verify_output(
                    "sy", "delete", summary.replace(field, "2"), manifest, basis
                )
        lines = ["SYBENCH|.d         |0|./", "SYBENCH|.f         |0|keep"]
        lines.extend(f"SYBENCH|*deleting  |0|file{i}" for i in range(128))
        pipe.verify_output("rsync", "delete", "\n".join(lines), manifest, basis)
        lines[-1] = lines[-2]
        with self.assertRaises(ValueError):
            pipe.verify_output("rsync", "delete", "\n".join(lines), manifest, basis)

    def test_sparse_summary_counts_only_changed_files(self):
        basis = {"dir": None, "dir/a": [1, "old"], "dir/b": [1, "same"]}
        source = {**basis, "dir/a": [1, "new"]}
        summary = (
            "0 created, 1 updated, 1 skipped, 0 deleted, "
            "0 backups, 0 dirs, 1 bytes, 0 sources removed\n"
        )
        pipe.verify_output("sy", "edit", summary, source, basis)
        with self.assertRaises(ValueError):
            pipe.verify_output(
                "sy", "edit", summary.replace("1 bytes", "2 bytes"), source, basis
            )

    def test_wide_fixture_separates_directory_times_from_creation(self):
        with tempfile.TemporaryDirectory() as tmp:
            src, basis = Path(tmp) / "src", Path(tmp) / "basis"
            pipe.fixture(src, basis, "fresh")
            for directory in src.iterdir():
                self.assertLess(
                    directory.stat().st_mtime_ns // 1_000_000_000,
                    (directory / "3").stat().st_mtime_ns // 1_000_000_000,
                )

    def test_alternating_pairs_restore_basis_and_reject_false_success(self):
        def fixture(src, basis, operation):
            src.mkdir()
            basis.mkdir()
            (src / "file").write_bytes(b"new")
            (basis / "file").write_bytes(b"old")

        def measure(tool, binary, direction, operation, delay, src, dest, shim, rate):
            self.assertEqual((dest / "file").read_bytes(), b"old")
            if binary:
                shutil.copy2(src / "file", dest)
            return {"tool": tool, "ms": 1}, (
                "0 created, 1 updated, 0 skipped, 0 deleted, "
                "0 backups, 0 dirs, 3 bytes, 0 sources removed"
            )

        with (
            patch.object(pipe, "fixture", fixture),
            patch.object(pipe, "measure", measure),
        ):
            with tempfile.TemporaryDirectory() as tmp:
                rows = list(
                    pipe.run_case(
                        Path(tmp), {"sy": True, "rsync": True}, "push", "edit", [0], 2
                    )
                )
                self.assertEqual(
                    [sample["tool"] for sample in rows[0]["samples"]],
                    ["sy", "rsync", "rsync", "sy"],
                )
            with (
                tempfile.TemporaryDirectory() as tmp,
                self.assertRaisesRegex(ValueError, "mismatch"),
            ):
                list(pipe.run_case(Path(tmp), {"sy": False}, "pull", "edit", [0], 1))
