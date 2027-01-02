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


class TestLinuxBundles(unittest.TestCase):
    def setUp(self) -> None:
        self.pkg = load_package_module()

    def test_linux_package_version_converts_prerelease_to_tilde(self) -> None:
        self.assertEqual(self.pkg.linux_package_version("0.1.0"), "0.1.0")
        self.assertEqual(
            self.pkg.linux_package_version("0.1.0-alpha.8"), "0.1.0~alpha.8"
        )
        self.assertEqual(
            self.pkg.linux_package_version("0.1.0-rc.1-hotfix"), "0.1.0~rc.1.hotfix"
        )
        for bad in ("", "v0.1.0", "0.1.0 alpha", "../0.1.0"):
            with self.assertRaises(ValueError):
                self.pkg.linux_package_version(bad)

    def test_load_and_verify_appimage_runtime_pin(self) -> None:
        import hashlib
        import json
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            rt = root / "runtime-x86_64"
            payload = b"fake-runtime-bytes"
            rt.write_bytes(payload)
            good_sha = hashlib.sha256(payload).hexdigest()
            pin_path = root / "pin.json"
            pin_path.write_text(
                json.dumps(
                    {
                        "repo": "AppImage/type2-runtime",
                        "tag": "20251108",
                        "asset": "runtime-x86_64",
                        "url": "https://github.com/AppImage/type2-runtime/releases/download/20251108/runtime-x86_64",
                        "sha256": good_sha,
                    }
                ),
                encoding="utf-8",
            )
            pin = self.pkg.load_appimage_runtime_pin(pin_path)
            self.assertEqual(self.pkg.verify_appimage_runtime(rt, pin), rt.resolve())

            bad_pin = dict(pin, sha256="0" * 64)
            with self.assertRaisesRegex(SystemExit, "SHA-256 mismatch"):
                self.pkg.verify_appimage_runtime(rt, bad_pin)

            link = root / "runtime-link"
            link.symlink_to(rt)
            with self.assertRaisesRegex(SystemExit, "non-symlink"):
                self.pkg.verify_appimage_runtime(link, pin)

            insecure = dict(pin, url="http://example.com/runtime-x86_64")
            pin_path.write_text(json.dumps(insecure), encoding="utf-8")
            with self.assertRaisesRegex(SystemExit, "https://"):
                self.pkg.load_appimage_runtime_pin(pin_path)

    def test_render_deb_control_rpm_spec_and_apprun(self) -> None:
        import tempfile

        control = self.pkg.render_deb_control("0.1.0-alpha.8", 4096)
        self.assertIn("Package: baro\n", control)
        self.assertIn("Version: 0.1.0~alpha.8\n", control)
        self.assertIn("Architecture: amd64\n", control)
        self.assertIn("Installed-Size: 4096\n", control)
        self.assertIn("libc6 (>= 2.39)", control)
        self.assertIn("libxcb-xkb1", control)

        with tempfile.TemporaryDirectory() as tmp:
            stage = Path(tmp) / "fhs"
            (stage / "usr" / "bin").mkdir(parents=True)
            (stage / "usr" / "libexec").mkdir(parents=True)
            (stage / "usr" / "bin" / "baro").write_bytes(b"bin")
            (stage / "usr" / "libexec" / "baro-net-pair").write_bytes(b"helper")
            spec = self.pkg.render_rpm_spec("0.1.0-alpha.8", stage)
            self.assertIn("Version: 0.1.0~alpha.8\n", spec)
            self.assertIn("AutoReqProv: no\n", spec)
            self.assertIn("%global debug_package %{nil}\n", spec)
            self.assertIn("%define _build_id_links none\n", spec)
            self.assertIn("%global __brp_strip %{nil}\n", spec)
            self.assertIn('%dir "/usr/share/doc/baro"\n', spec)
            self.assertIn('"/usr/bin/baro"\n', spec)
            self.assertIn('"/usr/libexec/baro-net-pair"\n', spec)

            bad = stage / "usr" / "bin" / "bad%name"
            bad.write_bytes(b"x")
            with self.assertRaisesRegex(ValueError, "Unsafe character"):
                self.pkg.render_rpm_spec("0.1.0-alpha.8", stage)

        apprun = self.pkg.render_appimage_apprun()
        self.assertTrue(apprun.startswith("#!/bin/sh\n"))
        self.assertIn('basename -- "${ARGV0:-$0}"', apprun)
        self.assertIn('exec "$HERE/usr/libexec/baro-net-pair" "$@"', apprun)
        self.assertIn('exec "$HERE/usr/bin/baro-gui" "$@"', apprun)

    def test_parse_glibc_requirements_per_soname(self) -> None:
        sample = (
            "Version needs section '.gnu.version_r' contains 4 entries:\n"
            "  0x0000: Version: 1  File: libgcc_s.so.1  Cnt: 1\n"
            "  0x0010:   Name: GCC_4.2.0  Flags: none  Version: 4\n"
            "  0x0020: Version: 1  File: libm.so.6  Cnt: 2\n"
            "  0x0030:   Name: GLIBC_2.2.5  Flags: none  Version: 7\n"
            "  0x0040:   Name: GLIBC_2.43  Flags: none  Version: 14\n"
            "  0x0050: Version: 1  File: libpthread.so.0  Cnt: 2\n"
            "  0x0060:   Name: GLIBC_2.2.5  Flags: none  Version: 8\n"
            "  0x0070:   Name: GLIBC_2.3.4  Flags: none  Version: 9\n"
            "  0x0080: Version: 1  File: libc.so.6  Cnt: 2\n"
            "  0x0090:   Name: GLIBC_2.17  Flags: none  Version: 19\n"
            "  0x00a0:   Name: GLIBC_2.39  Flags: none  Version: 25\n"
            "Version symbols section '.gnu.version' contains 10 entries:\n"
            "  000: 1 (GLIBC_2.99)\n"
        )
        reqs = self.pkg.parse_glibc_requirements(sample)
        self.assertEqual(
            reqs,
            {
                "libm.so.6": (2, 43),
                "libpthread.so.0": (2, 3, 4),
                "libc.so.6": (2, 39),
            },
        )
        self.assertEqual(self.pkg._glibc_sort_key((2, 39)), (2, 39, 0))
        self.assertFalse(self.pkg._glibc_sort_key((2, 39, 0)) > self.pkg.MAX_CI_GLIBC)
        with self.assertRaises(ValueError):
            self.pkg.parse_glibc_requirements("no version needs section")

        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            stage = Path(tmp) / "fhs"
            (stage / "usr" / "bin").mkdir(parents=True)
            (stage / "usr" / "bin" / "baro").write_bytes(b"bin")
            spec = self.pkg.render_rpm_spec("0.1.0-alpha.8", stage, reqs)
            self.assertIn("Requires: libc.so.6(GLIBC_2.39)(64bit)\n", spec)
            self.assertIn("Requires: libm.so.6(GLIBC_2.43)(64bit)\n", spec)
            self.assertIn("Requires: libpthread.so.0(GLIBC_2.3.4)(64bit)\n", spec)
            self.assertNotIn("libpthread.so.0(GLIBC_2.3)", spec)
            self.assertNotIn("libc.so.6(GLIBC_2.43)", spec)

    def test_apprun_dispatches_argv0_with_unset_path(self) -> None:
        import stat
        import tempfile

        with tempfile.TemporaryDirectory() as tmp:
            appdir = Path(tmp)
            (appdir / "usr" / "bin").mkdir(parents=True)
            (appdir / "usr" / "libexec").mkdir(parents=True)
            for rel in (
                "usr/bin/baro",
                "usr/bin/barod",
                "usr/bin/baro-gui",
                "usr/bin/baro-tray",
                "usr/libexec/baro-net-pair",
            ):
                stub = appdir / rel
                stub.write_text(
                    f'#!/bin/sh\nprintf "{rel}:%s" "$*"\n', encoding="utf-8"
                )
                stub.chmod(0o755)
            apprun = appdir / "AppRun"
            apprun.write_text(self.pkg.render_appimage_apprun(), encoding="utf-8")
            apprun.chmod(stat.S_IRWXU)

            for argv0, expected in (
                ("/tmp/baro", "usr/bin/baro:--version"),
                ("/tmp/barod", "usr/bin/barod:--version"),
                ("/tmp/baro-tray", "usr/bin/baro-tray:--version"),
                ("/tmp/baro-net-pair", "usr/libexec/baro-net-pair:--version"),
                ("/tmp/Baro.AppImage", "usr/bin/baro-gui:--version"),
            ):
                env = {"ARGV0": argv0}
                out = subprocess.check_output(
                    ["/bin/sh", str(apprun), "--version"],
                    env=env,
                    text=True,
                )
                self.assertEqual(out, expected)

    def test_render_macos_info_plist_registers_baro_url_scheme(self) -> None:
        plist = self.pkg.render_macos_info_plist("0.1.0-alpha.9")
        encoded = plistlib.dumps(plist)
        decoded = plistlib.loads(encoded)
        self.assertEqual(decoded["CFBundleExecutable"], "baro-gui")
        self.assertEqual(decoded["CFBundleShortVersionString"], "0.1.0")
        url_types = decoded["CFBundleURLTypes"]
        self.assertIsInstance(url_types, list)
        self.assertEqual(len(url_types), 1)
        self.assertEqual(url_types[0]["CFBundleURLSchemes"], ["baro"])
        self.assertEqual(url_types[0]["CFBundleTypeRole"], "Viewer")

    def test_service_assets_stage_and_parse(self) -> None:
        import tempfile
        import xml.etree.ElementTree as ET

        plist_path = ROOT / "packaging" / "com.github.mattpjohnston.barod.plist"
        decoded = plistlib.loads(plist_path.read_bytes())
        self.assertEqual(decoded["Label"], "com.github.mattpjohnston.barod")
        self.assertTrue(decoded["RunAtLoad"])

        xml_path = ROOT / "packaging" / "barod-windows-task.xml"
        tree = ET.fromstring(xml_path.read_text(encoding="utf-8"))
        self.assertTrue(tree.tag.endswith("Task"))

        with tempfile.TemporaryDirectory() as tmp:
            stage = Path(tmp) / "stage"
            fhs = Path(tmp) / "fhs"
            stage.mkdir()
            for name in ("baro", "barod", "baro-gui", "baro-tray", "baro-net-pair"):
                (stage / name).write_bytes(b"bin")
            for name in (
                "baro.desktop",
                "baro.svg",
                "barod.service",
                "README.txt",
                "RELEASE.md",
                "build.txt",
                "LICENSE-MIT",
                "LICENSE-APACHE",
                "THIRD-PARTY-NOTICES.txt",
            ):
                (stage / name).write_text("ok\n", encoding="utf-8")
            self.pkg.stage_linux_fhs(stage, fhs)
            unit = fhs / "usr" / "lib" / "systemd" / "user" / "barod.service"
            self.assertTrue(unit.is_file())
            spec = self.pkg.render_rpm_spec("0.1.0-alpha.11", fhs)
            self.assertIn('"/usr/lib/systemd/user/barod.service"\n', spec)

    def test_package_notices_embeds_geist_sans_and_paper_mono(self) -> None:
        import subprocess
        import sys
        import tempfile

        script = ROOT / "scripts" / "package-notices"
        with tempfile.TemporaryDirectory() as tmp:
            out = Path(tmp) / "notices"
            subprocess.run(
                [
                    sys.executable,
                    str(script),
                    "--target",
                    "x86_64-unknown-linux-gnu",
                    "--output",
                    str(out),
                ],
                check=True,
                cwd=ROOT,
            )
            notices = (out / "THIRD-PARTY-NOTICES.txt").read_text(encoding="utf-8")
            self.assertIn("Geist Sans Regular, Medium, SemiBold, and Bold", notices)
            self.assertIn("The Geist Project Authors", notices)
            self.assertIn("Paper Mono Regular and Medium", notices)
            self.assertIn("The Paper-Mono.Git Project Authors", notices)
            self.assertGreaterEqual(notices.count("SIL OPEN FONT LICENSE Version 1.1"), 2)

    def test_check_linux_tray_dependencies_rejects_gpu_and_display_libs(self) -> None:
        clean = (
            "\tlinux-vdso.so.1\n"
            "\tlibglib-2.0.so.0 => /lib64/libglib-2.0.so.0\n"
            "\tlibc.so.6 => /lib64/libc.so.6\n"
            "\tlibgcc_s.so.1 => /lib64/libgcc_s.so.1\n"
        )
        self.pkg.check_linux_tray_dependencies(clean)
        for bad_line in (
            "\tlibvulkan.so.1 => /lib64/libvulkan.so.1",
            "\tlibLLVM.so.22.1 => /lib64/libLLVM.so.22.1",
            "\tlibwayland-client.so.0 => /lib64/libwayland-client.so.0",
            "\tlibxcb.so.1 => /lib64/libxcb.so.1",
            "\tlibX11.so.6 => /lib64/libX11.so.6",
            "\tlibfontconfig.so.1 => /lib64/libfontconfig.so.1",
            "\tlibEGL_mesa.so.0 => /lib64/libEGL_mesa.so.0",
            "\tlibGL.so.1 => /lib64/libGL.so.1",
        ):
            with self.subTest(bad_line=bad_line):
                with self.assertRaises(SystemExit):
                    self.pkg.check_linux_tray_dependencies(clean + bad_line + "\n")


if __name__ == "__main__":
    unittest.main()
