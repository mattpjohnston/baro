#!/usr/bin/env python3
"""Unit tests for macOS DMG detach retry/fallback logic in scripts/package."""

from __future__ import annotations

import importlib.machinery
import importlib.util
import plistlib
import subprocess
import unittest
from collections.abc import Sequence
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[1]
PACKAGE_SCRIPT = ROOT / "scripts" / "package"


def load_package_module():
    loader = importlib.machinery.SourceFileLoader("baro_package", str(PACKAGE_SCRIPT))
    spec = importlib.util.spec_from_loader("baro_package", loader)
    assert spec is not None
    module = importlib.util.module_from_spec(spec)
    loader.exec_module(module)
    return module


def completed(
    args: Sequence[str | Path],
    returncode: int = 0,
    stdout: str | bytes = "",
    stderr: str | bytes = "",
) -> subprocess.CompletedProcess[str | bytes]:
    return subprocess.CompletedProcess(
        args=list(args), returncode=returncode, stdout=stdout, stderr=stderr
    )


class TestMacosDetach(unittest.TestCase):
    def setUp(self) -> None:
        self.pkg = load_package_module()
        self.mount = Path("/tmp/baro-test/test extraction")
        self.plist = plistlib.dumps(
            {"ParentWholeDisk": "disk34", "DeviceIdentifier": "disk34s1"}
        )

    def test_retries_transient_busy_volume_without_forcing(self) -> None:
        calls: list[tuple[object, ...]] = []
        sleeps: list[float] = []
        detach_attempts = 0
        mounted = True
        attached = True

        def fake_run(args, **_kwargs):
            nonlocal detach_attempts, mounted, attached
            targs = tuple(args)
            calls.append(targs)
            if targs[:3] == ("diskutil", "info", "-plist"):
                return completed(targs, 0, stdout=self.plist)
            if targs == ("diskutil", "info", "/dev/disk34"):
                return (
                    completed(targs, 0)
                    if attached
                    else completed(targs, 1, stderr="Could not find disk: /dev/disk34")
                )
            if targs == ("hdiutil", "detach", self.mount):
                detach_attempts += 1
                if detach_attempts < 3:
                    return completed(
                        targs,
                        16,
                        stderr="hdiutil: couldn't unmount disk34 - Resource busy",
                    )
                mounted = False
                attached = False
                return completed(targs, 0, stdout='"disk34" ejected.\n')
            raise AssertionError(f"Unexpected command: {targs}")

        with (
            mock.patch.object(self.pkg.subprocess, "run", side_effect=fake_run),
            mock.patch.object(
                self.pkg.os.path, "ismount", side_effect=lambda _p: mounted
            ),
            mock.patch.object(
                self.pkg.os.path, "exists", side_effect=lambda _p: attached
            ),
            mock.patch.object(self.pkg.time, "sleep", side_effect=sleeps.append),
        ):
            self.pkg.detach_macos_image(self.mount, attempts=5, retry_delay_s=0.25)

        self.assertEqual(detach_attempts, 3)
        self.assertEqual(sleeps, [0.25, 0.25])
        self.assertFalse(any("-force" in c for c in calls))

    def test_falls_back_to_hdiutil_force_after_clean_retries(self) -> None:
        calls: list[tuple[object, ...]] = []
        mounted = True
        attached = True

        def fake_run(args, **_kwargs):
            nonlocal mounted, attached
            targs = tuple(args)
            calls.append(targs)
            if targs[:3] == ("diskutil", "info", "-plist"):
                return completed(targs, 0, stdout=self.plist)
            if targs == ("diskutil", "info", "/dev/disk34"):
                return (
                    completed(targs, 0)
                    if attached
                    else completed(targs, 1, stderr="Could not find disk: /dev/disk34")
                )
            if targs == ("hdiutil", "detach", self.mount):
                return completed(targs, 16, stderr="Resource busy")
            if targs == ("hdiutil", "detach", "-force", self.mount):
                mounted = False
                attached = False
                return completed(targs, 0, stdout='"disk34" ejected.\n')
            raise AssertionError(f"Unexpected command: {targs}")

        with (
            mock.patch.object(self.pkg.subprocess, "run", side_effect=fake_run),
            mock.patch.object(
                self.pkg.os.path, "ismount", side_effect=lambda _p: mounted
            ),
            mock.patch.object(
                self.pkg.os.path, "exists", side_effect=lambda _p: attached
            ),
            mock.patch.object(self.pkg.time, "sleep"),
        ):
            self.pkg.detach_macos_image(self.mount, attempts=3, retry_delay_s=0.01)

        self.assertIn(("hdiutil", "detach", "-force", self.mount), calls)

    def test_falls_back_to_diskutil_unmount_force_and_whole_disk_eject(self) -> None:
        calls: list[tuple[object, ...]] = []
        mounted = True
        attached = True

        def fake_run(args, **_kwargs):
            nonlocal mounted, attached
            targs = tuple(args)
            calls.append(targs)
            if targs[:3] == ("diskutil", "info", "-plist"):
                return completed(targs, 0, stdout=self.plist)
            if targs == ("diskutil", "info", "/dev/disk34"):
                return (
                    completed(targs, 0)
                    if attached
                    else completed(targs, 1, stderr="Could not find disk: /dev/disk34")
                )
            if targs[:2] == ("hdiutil", "detach"):
                return completed(targs, 16, stderr="Resource busy")
            if targs == ("diskutil", "unmount", "force", self.mount):
                mounted = False
                return completed(targs, 0)
            if targs == ("diskutil", "eject", "/dev/disk34"):
                attached = False
                return completed(targs, 0)
            raise AssertionError(f"Unexpected command: {targs}")

        with (
            mock.patch.object(self.pkg.subprocess, "run", side_effect=fake_run),
            mock.patch.object(
                self.pkg.os.path, "ismount", side_effect=lambda _p: mounted
            ),
            mock.patch.object(
                self.pkg.os.path, "exists", side_effect=lambda _p: attached
            ),
            mock.patch.object(self.pkg.time, "sleep"),
        ):
            self.pkg.detach_macos_image(self.mount, attempts=2, retry_delay_s=0.01)

        self.assertIn(("hdiutil", "detach", "-force", "/dev/disk34"), calls)
        self.assertIn(("diskutil", "unmount", "force", self.mount), calls)
        self.assertIn(("diskutil", "eject", "/dev/disk34"), calls)

    def test_unmounted_volume_with_attached_device_does_not_report_false_success(
        self,
    ) -> None:
        calls: list[tuple[object, ...]] = []
        mounted = True

        def fake_run(args, **_kwargs):
            nonlocal mounted
            targs = tuple(args)
            calls.append(targs)
            if targs[:3] == ("diskutil", "info", "-plist"):
                return completed(targs, 0, stdout=self.plist)
            if targs == ("diskutil", "info", "/dev/disk34"):
                return completed(targs, 0)
            if targs == ("hdiutil", "detach", self.mount):
                # Volume unmounted, but detach returned non-zero leaving disk34 attached.
                mounted = False
                return completed(targs, 1, stderr="detach failed after unmount")
            return completed(targs, 1, stderr="disk34 eject refused")

        with (
            mock.patch.object(self.pkg.subprocess, "run", side_effect=fake_run),
            mock.patch.object(
                self.pkg.os.path, "ismount", side_effect=lambda _p: mounted
            ),
            mock.patch.object(self.pkg.os.path, "exists", return_value=True),
            mock.patch.object(self.pkg.time, "sleep"),
            self.assertRaisesRegex(RuntimeError, "disk34 eject refused"),
        ):
            self.pkg.detach_macos_image(self.mount, attempts=2, retry_delay_s=0.01)

        self.assertIn(("hdiutil", "detach", "-force", "/dev/disk34"), calls)

    def test_recovers_when_info_probe_and_clean_detach_time_out(self) -> None:
        calls: list[tuple[object, ...]] = []
        mounted = True

        def fake_run(args, **_kwargs):
            nonlocal mounted
            targs = tuple(args)
            calls.append(targs)
            if targs[:3] == ("diskutil", "info", "-plist"):
                raise subprocess.TimeoutExpired(cmd=list(targs), timeout=15.0)
            if targs == ("hdiutil", "detach", self.mount):
                raise subprocess.TimeoutExpired(cmd=list(targs), timeout=20.0)
            if targs == ("hdiutil", "detach", "-force", self.mount):
                mounted = False
                return completed(targs, 0, stdout='"disk34" ejected.\n')
            raise AssertionError(f"Unexpected command: {targs}")

        with (
            mock.patch.object(self.pkg.subprocess, "run", side_effect=fake_run),
            mock.patch.object(
                self.pkg.os.path, "ismount", side_effect=lambda _p: mounted
            ),
            mock.patch.object(self.pkg.time, "sleep"),
        ):
            self.pkg.detach_macos_image(self.mount, attempts=2, retry_delay_s=0.01)

        self.assertEqual(calls[-1], ("hdiutil", "detach", "-force", self.mount))

    def test_raises_with_diagnostics_when_all_detach_attempts_fail(self) -> None:
        def fake_run(args, **_kwargs):
            targs = tuple(args)
            if targs[:3] == ("diskutil", "info", "-plist"):
                return completed(targs, 0, stdout=self.plist)
            if targs == ("diskutil", "info", "/dev/disk34"):
                return completed(targs, 0)
            return completed(targs, 1, stderr="Unmount of disk34 failed: busy")

        with (
            mock.patch.object(self.pkg.subprocess, "run", side_effect=fake_run),
            mock.patch.object(self.pkg.os.path, "ismount", return_value=True),
            mock.patch.object(self.pkg.os.path, "exists", return_value=True),
            mock.patch.object(self.pkg.time, "sleep"),
            self.assertRaisesRegex(RuntimeError, "Unmount of disk34 failed"),
        ):
            self.pkg.detach_macos_image(self.mount, attempts=2, retry_delay_s=0.01)

    def test_unmount_only_with_unknown_disk_fails_instead_of_false_success(
        self,
    ) -> None:
        mounted = True

        def fake_run(args, **_kwargs):
            nonlocal mounted
            targs = tuple(args)
            if targs[:3] == ("diskutil", "info", "-plist"):
                raise subprocess.TimeoutExpired(cmd=list(targs), timeout=15.0)
            if targs[:2] == ("hdiutil", "detach"):
                return completed(targs, 16, stderr="Resource busy")
            if targs == ("diskutil", "unmount", "force", self.mount):
                mounted = False
                return completed(targs, 0)
            raise AssertionError(f"Unexpected command: {targs}")

        with (
            mock.patch.object(self.pkg.subprocess, "run", side_effect=fake_run),
            mock.patch.object(
                self.pkg.os.path, "ismount", side_effect=lambda _p: mounted
            ),
            mock.patch.object(self.pkg.time, "sleep"),
            self.assertRaisesRegex(RuntimeError, "Resource busy"),
        ):
            self.pkg.detach_macos_image(self.mount, attempts=2, retry_delay_s=0.01)

    def test_eject_zero_while_device_still_attached_continues_to_force_detach(
        self,
    ) -> None:
        calls: list[tuple[object, ...]] = []
        mounted = True
        attached = True

        def fake_run(args, **_kwargs):
            nonlocal mounted, attached
            targs = tuple(args)
            calls.append(targs)
            if targs[:3] == ("diskutil", "info", "-plist"):
                raise subprocess.TimeoutExpired(cmd=list(targs), timeout=15.0)
            if targs == ("diskutil", "info", "/dev/disk34"):
                return (
                    completed(targs, 0)
                    if attached
                    else completed(targs, 1, stderr="Could not find disk: /dev/disk34")
                )
            if targs == ("hdiutil", "detach", self.mount):
                mounted = False
                return completed(targs, 1, stderr="detach incomplete")
            if targs == ("diskutil", "eject", "/dev/disk34"):
                # Simulates diskutil eject returning 0 even though disk34 stays attached.
                return completed(targs, 0)
            if targs == ("hdiutil", "detach", "-force", "/dev/disk34"):
                attached = False
                return completed(targs, 0)
            raise AssertionError(f"Unexpected command: {targs}")

        with (
            mock.patch.object(self.pkg.subprocess, "run", side_effect=fake_run),
            mock.patch.object(
                self.pkg.os.path, "ismount", side_effect=lambda _p: mounted
            ),
            mock.patch.object(
                self.pkg.os.path, "exists", side_effect=lambda _p: attached
            ),
            mock.patch.object(self.pkg.time, "sleep"),
        ):
            self.pkg.detach_macos_image(
                self.mount,
                disk_hint="/dev/disk34s1  Apple_HFS  /tmp/baro-test/test extraction",
                attempts=2,
                retry_delay_s=0.01,
            )

        self.assertIn(("diskutil", "eject", "/dev/disk34"), calls)
        self.assertIn(("hdiutil", "detach", "-force", "/dev/disk34"), calls)

    def test_operational_diskutil_info_error_is_not_treated_as_detached(self) -> None:
        mounted = True

        def fake_run(args, **_kwargs):
            nonlocal mounted
            targs = tuple(args)
            if targs[:3] == ("diskutil", "info", "-plist"):
                raise subprocess.TimeoutExpired(cmd=list(targs), timeout=15.0)
            if targs == ("diskutil", "info", "/dev/disk34"):
                return completed(targs, 1, stderr="Disk Arbitration unavailable")
            if targs == ("hdiutil", "detach", self.mount):
                mounted = False
                return completed(targs, 1, stderr="detach failed after unmount")
            return completed(targs, 1, stderr="eject failed")

        with (
            mock.patch.object(self.pkg.subprocess, "run", side_effect=fake_run),
            mock.patch.object(
                self.pkg.os.path, "ismount", side_effect=lambda _p: mounted
            ),
            mock.patch.object(self.pkg.os.path, "exists", return_value=False),
            mock.patch.object(self.pkg.time, "sleep"),
            self.assertRaisesRegex(RuntimeError, "eject failed"),
        ):
            self.pkg.detach_macos_image(
                self.mount,
                disk_hint="/dev/disk34s1",
                attempts=2,
                retry_delay_s=0.01,
            )


class TestPairBundling(unittest.TestCase):
    def setUp(self) -> None:
        self.pkg = load_package_module()

    def test_load_pair_pin_validates_fields_and_rev(self) -> None:
        import json
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            pin_path = Path(tmp) / "pair-transport.json"
            valid_rev = "a" * 40
            pin_path.write_text(
                json.dumps(
                    {
                        "repo": "mattpjohnston/pair-transport",
                        "rev": valid_rev,
                        "package": "pair-helper",
                        "binary": "pair-net-helper",
                        "installed_name": "baro-net-pair",
                    }
                ),
                encoding="utf-8",
            )
            pin = self.pkg.load_pair_pin(pin_path)
            self.assertEqual(pin["rev"], valid_rev)

            pin_path.write_text(
                json.dumps(
                    {
                        "repo": "mattpjohnston/pair-transport",
                        "rev": "short",
                        "package": "pair-helper",
                        "binary": "pair-net-helper",
                        "installed_name": "baro-net-pair",
                    }
                ),
                encoding="utf-8",
            )
            with self.assertRaises(SystemExit):
                self.pkg.load_pair_pin(pin_path)

    def test_resolve_pair_inputs_rejects_ci_rev_mismatch(self) -> None:
        import tempfile

        pin = {
            "repo": "mattpjohnston/pair-transport",
            "rev": "a" * 40,
            "package": "pair-helper",
            "binary": "pair-net-helper",
            "installed_name": "baro-net-pair",
        }
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            helper = root / "pair-net-helper"
            helper.write_bytes(b"bin")
            pt_dir = root / "pt"
            pt_dir.mkdir()
            (pt_dir / "Cargo.toml").write_text("[workspace]\n", encoding="utf-8")

            with (
                mock.patch.object(self.pkg, "output", return_value="b" * 40),
                self.assertRaisesRegex(SystemExit, "revision mismatch"),
            ):
                self.pkg.resolve_pair_inputs(None, helper, pt_dir, pin)

            with mock.patch.object(self.pkg, "output", return_value="a" * 40):
                resolved_helper, resolved_pt = self.pkg.resolve_pair_inputs(
                    None, helper, pt_dir, pin
                )
            self.assertEqual(resolved_helper, helper.resolve())
            self.assertEqual(resolved_pt, pt_dir.resolve())

    def test_shutdown_pair_helper_handles_unix_and_loopback_descriptor(self) -> None:
        import json
        import socket
        import tempfile
        import threading

        # Windows-style JSON descriptor loopback shutdown.
        with tempfile.TemporaryDirectory() as tmp:
            desc_path = Path(tmp) / "baro-net-pair.sock"
            token = "ab" * 32
            received: list[dict[str, object]] = []
            srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            srv.bind(("127.0.0.1", 0))
            port = srv.getsockname()[1]
            srv.listen(1)
            desc_path.write_text(
                json.dumps(
                    {
                        "version": 1,
                        "addr": f"127.0.0.1:{port}",
                        "token": token,
                        "pid": 1234,
                    }
                ),
                encoding="utf-8",
            )

            def serve_once() -> None:
                conn, _ = srv.accept()
                with conn:
                    line = conn.recv(4096).decode("utf-8").strip()
                    received.append(json.loads(line))
                    conn.sendall(b'{"ok":true,"status":200}\n')
                srv.close()
                desc_path.unlink(missing_ok=True)

            thread = threading.Thread(target=serve_once, daemon=True)
            thread.start()
            self.pkg.shutdown_pair_helper(desc_path, timeout_s=3.0)
            thread.join(timeout=2.0)
            self.assertEqual(received[0]["method"], "helper.shutdown")
            self.assertEqual(received[0]["auth_token"], token)
            self.assertFalse(desc_path.exists())

        # Unix AF_UNIX shutdown.
        if hasattr(socket, "AF_UNIX"):
            with tempfile.TemporaryDirectory(dir="/tmp") as tmp:
                sock_path = Path(tmp) / "pair.sock"
                received_uds: list[dict[str, object]] = []
                uds_srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
                uds_srv.bind(str(sock_path))
                uds_srv.listen(1)

                def serve_uds_once() -> None:
                    conn, _ = uds_srv.accept()
                    with conn:
                        line = conn.recv(4096).decode("utf-8").strip()
                        received_uds.append(json.loads(line))
                        conn.sendall(b'{"ok":true,"status":200}\n')
                    uds_srv.close()
                    sock_path.unlink(missing_ok=True)

                thread = threading.Thread(target=serve_uds_once, daemon=True)
                thread.start()
                self.pkg.shutdown_pair_helper(sock_path, timeout_s=3.0)
                thread.join(timeout=2.0)
                self.assertEqual(received_uds[0]["method"], "helper.shutdown")
                self.assertNotIn("auth_token", received_uds[0])
                self.assertFalse(sock_path.exists())

    def test_shutdown_pair_helper_rejects_bad_addr_dangling_symlink_and_error_reply(
        self,
    ) -> None:
        import json
        import socket
        import tempfile
        import threading

        for bad in ("::1:4000", "127.0.0.1:0", "127.0.0.1:70000", "0.0.0.0:4000"):
            with self.assertRaises(RuntimeError):
                self.pkg._parse_loopback_addr(bad)

        with tempfile.TemporaryDirectory() as tmp:
            dangling = Path(tmp) / "dangling.sock"
            dangling.symlink_to(Path(tmp) / "missing")
            with self.assertRaisesRegex(RuntimeError, "symlink"):
                self.pkg.shutdown_pair_helper(dangling, timeout_s=1.0)

            desc_path = Path(tmp) / "err.sock"
            srv = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
            srv.bind(("127.0.0.1", 0))
            port = srv.getsockname()[1]
            srv.listen(1)
            desc_path.write_text(
                json.dumps(
                    {
                        "version": 1,
                        "addr": f"127.0.0.1:{port}",
                        "token": "cd" * 32,
                        "pid": 1234,
                    }
                ),
                encoding="utf-8",
            )

            def reject_once() -> None:
                conn, _ = srv.accept()
                with conn:
                    conn.recv(4096)
                    conn.sendall(b'{"ok":false,"status":403,"error":"denied"}\n')
                srv.close()

            thread = threading.Thread(target=reject_once, daemon=True)
            thread.start()
            with self.assertRaisesRegex(RuntimeError, "rejected shutdown"):
                self.pkg.shutdown_pair_helper(desc_path, timeout_s=1.0)
            thread.join(timeout=2.0)


if __name__ == "__main__":
    unittest.main()
