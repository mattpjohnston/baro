"""Exercise the architecture gate in disposable, offline Cargo workspaces."""

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[1]
CORE = "crates/baro-core/src/lib.rs"
FFI = "crates/baro-gui/src/overlay_sys.rs"
MEMBERS = ("baro-core", "baro-collectors", "baro-tui", "baro-gui", "baro-tray", "barod")
SOURCE = r"""#![forbid(unsafe_code)]
/* outer /* nested */ #[allow(dead_code)] unsafe {} */
const QUOTE: u8 = b'"';
const EXAMPLE: &str = r##"first line "#
#[allow(dead_code)] unsafe {}"##;
const BYTES: &[u8] = br#" " #[unsafe(no_mangle)] "#;
// REASON(2026-12-22): Only used on some platforms.
#[cfg_attr(unix, allow(dead_code))]
fn portable() {}
"""


class ArchitectureGate(unittest.TestCase):
    def setUp(self):
        # Stay under rust-toolchain.toml even when the default toolchain differs.
        (ROOT / "target").mkdir(exist_ok=True)
        directory = tempfile.TemporaryDirectory(dir=ROOT / "target")
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        (self.root / "scripts").mkdir()
        shutil.copy(ROOT / "scripts/check-arch", self.root / "scripts")
        shutil.copy(ROOT / "scripts/test-check-arch", self.root / "scripts")
        (self.root / "scripts/check-arch-dup-baseline.json").write_text(
            '{"version": 1, "entries": []}\n'
        )
        (self.root / "Cargo.toml").write_text(
            '[workspace]\nmembers = ["crates/*"]\nresolver = "2"\n[workspace.lints]\n'
        )
        for name in MEMBERS:
            crate = self.root / "crates" / name
            (crate / "src").mkdir(parents=True)
            (crate / "Cargo.toml").write_text(
                f'[package]\nname = "{name}"\nversion = "0.1.0"\n[lints]\nworkspace = true\n'
            )
            (crate / "src/lib.rs").write_text("#![forbid(unsafe_code)]\n")
            if name in ("baro-tui", "baro-gui", "baro-tray", "barod"):
                (crate / "src/main.rs").write_text(
                    "#![forbid(unsafe_code)]\nfn main() {}\n"
                )

    def lock(self):
        subprocess.run(
            ["cargo", "generate-lockfile", "--offline"], cwd=self.root, check=True
        )

    def check_gate(self, error=None):
        result = subprocess.run(
            ["./scripts/check-arch"],
            cwd=self.root,
            env={**os.environ, "CARGO_NET_OFFLINE": "true"},
            check=False,
            capture_output=True,
            text=True,
        )
        self.assertEqual(result.returncode, 1 if error else 0, result.stderr)
        if error:
            self.assertIn(error, result.stderr)

    def test_rust_boundaries(self):
        self.lock()
        safety = "// SAFETY: No callers."
        for extra, comment, error in (
            ("", safety, None),
            (
                "#[cfg_attr(unix, expect(dead_code))]\nfn unused() {}",
                safety,
                f"{CORE}:10:",
            ),
            ("#[unsafe(no_mangle)]\npub fn exported() {}", safety, f"{CORE}:10:"),
            ("unsafe fn outside() {}", safety, f"{CORE}:10:"),
            ("", "// Missing invariant", f"{FFI}:3:"),
        ):
            with self.subTest(extra=extra, comment=comment):
                (self.root / CORE).write_text(SOURCE + extra + "\n")
                (self.root / FFI).write_text(
                    f"{comment}\n#[cfg(unix)]\nunsafe fn native() {{}}\n"
                )
                self.check_gate(error)

    def test_source_violation_reported_even_without_lockfile(self):
        (self.root / CORE).write_text(SOURCE + "#[allow(dead_code)]\nfn unused() {}\n")
        self.check_gate(f"{CORE}:10:")

    def test_duplicate_body_reported_even_without_lockfile(self):
        dup = (
            "pub fn helper(x: u32) -> u32 {\n"
            "    let a = x.saturating_add(1);\n"
            "    let b = a.saturating_mul(2);\n"
            "    let c = b.saturating_sub(3);\n"
            "    c ^ 0x55\n"
            "}\n"
        )
        (self.root / CORE).write_text(SOURCE + dup)
        (self.root / "crates/baro-tui/src/lib.rs").write_text(
            "#![forbid(unsafe_code)]\n" + dup
        )
        self.check_gate("duplicate Rust function bodies")

    def test_forbidden_dependency_with_clean_sources(self):
        with (self.root / "crates/baro-gui/Cargo.toml").open("a") as manifest:
            manifest.write(
                '\n[dependencies]\nbaro-collectors = { path = "../baro-collectors" }\n'
            )
        self.lock()
        self.check_gate("forbidden direct dependency ['baro-collectors'] in 'baro-gui'")

    def test_tray_rejects_gui_and_wayland_dependencies(self):
        with (self.root / "crates/baro-tray/Cargo.toml").open("a") as manifest:
            manifest.write('\n[dependencies]\nbaro-gui = { path = "../baro-gui" }\n')
        self.lock()
        self.check_gate("forbidden transitive dependency ['baro-gui'] in 'baro-tray'")

    def test_process_exit_allowed_only_in_baro_gui_main(self):
        self.lock()
        (self.root / "crates/baro-gui/src/main.rs").write_text(
            "#![forbid(unsafe_code)]\nfn main() {\n    std::process::exit(1);\n}\n"
        )
        self.check_gate(None)

        (self.root / "crates/baro-gui/src/main.rs").write_text(
            '#![forbid(unsafe_code)]\nfn main() { let _ = std::process::Command::new("sh"); }\n'
        )
        self.check_gate("forbidden Command usage detected in crates/baro-gui/src")

        (self.root / "crates/baro-gui/src/main.rs").write_text(
            "#![forbid(unsafe_code)]\nfn main() {}\n"
        )
        (self.root / CORE).write_text(
            "#![forbid(unsafe_code)]\npub fn f() { std::process::exit(1); }\n"
        )
        self.check_gate("forbidden Command usage detected in crates/baro-core/src")


if __name__ == "__main__":
    unittest.main()
