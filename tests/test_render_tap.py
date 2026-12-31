#!/usr/bin/env python3
"""Behavior tests for packaging/homebrew/render-tap.py."""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
MODULE_PATH = ROOT / "packaging" / "homebrew" / "render-tap.py"
SPEC = importlib.util.spec_from_file_location("baro_render_tap", MODULE_PATH)
assert SPEC is not None and SPEC.loader is not None
render_tap = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(render_tap)

SAMPLE_CHECKSUMS = "\n".join(
    [
        f"{'A' * 64}  baro-v0.1.0-alpha.5-aarch64-apple-darwin.dmg",
        f"{'b' * 64} *baro-v0.1.0-alpha.5-x86_64-pc-windows-msvc.zip",
        f"{'c' * 64}  baro-v0.1.0-alpha.5-x86_64-unknown-linux-gnu.tar.gz",
        f"{'1' * 64}  baro-v0.1.0-alpha.5-x86_64-unknown-linux-gnu.deb",
        f"{'2' * 64}  baro-v0.1.0-alpha.5-x86_64-unknown-linux-gnu.rpm",
        f"{'3' * 64}  baro-v0.1.0-alpha.5-x86_64-unknown-linux-gnu.AppImage",
        f"{'d' * 64}  baro-v0.1.0-alpha.5-x86_64-unknown-linux-gnu.tar.gz.sha256",
        f"{'e' * 64}  SHA256SUMS.txt",
        f"{'f' * 64}  release-manifest.json",
    ]
)


class RenderTapTests(unittest.TestCase):
    def test_parse_checksums_normalizes_and_rejects_bad_input(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "SHA256SUMS.txt"
            path.write_text(SAMPLE_CHECKSUMS + "\n", encoding="utf-8")
            parsed = render_tap.parse_checksums(path)
            self.assertEqual(
                parsed["baro-v0.1.0-alpha.5-aarch64-apple-darwin.dmg"], "a" * 64
            )
            self.assertEqual(len(parsed), 6)

            dotted = Path(tmp) / "dotted.txt"
            dotted.write_text(
                f"{'1' * 64}  ./baro-v0.1.0-alpha.5-aarch64-apple-darwin.dmg\n",
                encoding="utf-8",
            )
            self.assertEqual(
                render_tap.parse_checksums(dotted)[
                    "baro-v0.1.0-alpha.5-aarch64-apple-darwin.dmg"
                ],
                "1" * 64,
            )

            nested = Path(tmp) / "nested.txt"
            nested.write_text(f"{'1' * 64}  sub/baro.dmg\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                render_tap.parse_checksums(nested)

            dup = Path(tmp) / "dup.txt"
            dup.write_text(
                f"{'1' * 64}  baro.dmg\n{'2' * 64}  baro.dmg\n", encoding="utf-8"
            )
            with self.assertRaises(ValueError):
                render_tap.parse_checksums(dup)

            bad_digest = Path(tmp) / "bad.txt"
            bad_digest.write_text("xyz  baro.dmg\n", encoding="utf-8")
            with self.assertRaises(ValueError):
                render_tap.parse_checksums(bad_digest)

    def test_cli_renders_manifest_cask_and_formula_for_prerelease_and_stable(
        self,
    ) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            sums = root / "SHA256SUMS.txt"
            sums.write_text(SAMPLE_CHECKSUMS + "\n", encoding="utf-8")
            manifest_out = root / "release-manifest.json"
            tap_out = root / "tap"

            subprocess.run(
                [
                    sys.executable,
                    str(MODULE_PATH),
                    "--version",
                    "0.1.0-alpha.5",
                    "--tag",
                    "v0.1.0-alpha.5",
                    "--checksums",
                    str(sums),
                    "--manifest-out",
                    str(manifest_out),
                    "--tap-out-dir",
                    str(tap_out),
                ],
                check=True,
            )

            manifest = json.loads(manifest_out.read_text(encoding="utf-8"))
            self.assertEqual(manifest["schema_version"], 1)
            self.assertEqual(manifest["tag"], "v0.1.0-alpha.5")
            self.assertTrue(manifest["prerelease"])
            self.assertEqual(len(manifest["assets"]), 6)
            targets = {a["name"]: a["target"] for a in manifest["assets"]}
            for ext in (".tar.gz", ".deb", ".rpm", ".AppImage"):
                self.assertEqual(
                    targets[f"baro-v0.1.0-alpha.5-x86_64-unknown-linux-gnu{ext}"],
                    "x86_64-unknown-linux-gnu",
                )

            cask = (tap_out / "Casks" / "baro.rb").read_text(encoding="utf-8")
            self.assertIn('version "0.1.0-alpha.5"', cask)
            self.assertIn(f'sha256 "{"a" * 64}"', cask)
            self.assertIn('binary "#{appdir}/Baro.app/Contents/MacOS/barod"', cask)
            self.assertIn('binary "#{appdir}/Baro.app/Contents/MacOS/baro-tray"', cask)
            self.assertIn('launchctl: "com.github.mattpjohnston.barod"', cask)
            self.assertIn(
                '"~/Library/LaunchAgents/com.github.mattpjohnston.barod.plist"', cask
            )
            self.assertIn("baro server install", cask)

            formula = (tap_out / "Formula" / "baro.rb").read_text(encoding="utf-8")
            self.assertIn(
                "baro-v0.1.0-alpha.5-x86_64-unknown-linux-gnu.tar.gz", formula
            )
            self.assertNotIn('\n  version "0.1.0-alpha.5"', formula)
            self.assertIn(f'sha256 "{"c" * 64}"', formula)
            self.assertIn('bin.install "baro", "barod", "baro-gui", "baro-tray"', formula)
            self.assertIn('libexec.install "baro-net-pair"', formula)
            self.assertIn('pkgshare.install "barod.service"', formula)
            self.assertIn("baro server install", formula)
            self.assertNotIn("service do", formula)
            self.assertIn(
                'assert_predicate libexec/"baro-net-pair", :executable?', formula
            )

            stable_sums = SAMPLE_CHECKSUMS.replace("v0.1.0-alpha.5", "v0.1.0")
            sums.write_text(stable_sums + "\n", encoding="utf-8")
            stable_manifest = render_tap.build_release_manifest(
                "0.1.0", "v0.1.0", render_tap.parse_checksums(sums)
            )
            self.assertFalse(stable_manifest["prerelease"])

    def test_rejects_mismatched_version_and_tag(self) -> None:
        with self.assertRaises(ValueError):
            render_tap.validate_version_tag("0.1.0", "v0.1.1")
        with self.assertRaises(ValueError):
            render_tap.validate_version_tag("0.1.0", "0.1.0")


if __name__ == "__main__":
    unittest.main()
