#!/usr/bin/env python3
"""Render GitHub Release `release-manifest.json` and Homebrew files from SHA256SUMS.txt."""

from __future__ import annotations

import argparse
import json
import re
from pathlib import Path

REPO_URL = "https://github.com/mattpjohnston/baro"
ARCHIVE_TARGETS = (
    ("x86_64-unknown-linux-gnu", ".tar.gz"),
    ("x86_64-unknown-linux-gnu", ".deb"),
    ("x86_64-unknown-linux-gnu", ".rpm"),
    ("x86_64-unknown-linux-gnu", ".AppImage"),
    ("aarch64-apple-darwin", ".dmg"),
    ("x86_64-pc-windows-msvc", ".zip"),
)
SHA256_RE = re.compile(r"\A[0-9a-fA-F]{64}\Z")
TAG_RE = re.compile(
    r"\Av(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)\.(?:0|[1-9][0-9]*)(?:-[0-9A-Za-z.-]+)?\Z"
)


def validate_version_tag(version: str, tag: str) -> str:
    if not TAG_RE.match(tag):
        raise ValueError(f"invalid release tag {tag!r} (expected vX.Y.Z or vX.Y.Z-pre)")
    clean = version[1:] if version[:1] in ("v", "V") else version
    if clean != tag[1:]:
        raise ValueError(f"version {version!r} does not match tag {tag!r}")
    return clean


def parse_checksums(path: Path) -> dict[str, str]:
    entries: dict[str, str] = {}
    for line_no, raw_line in enumerate(
        path.read_text(encoding="utf-8").splitlines(), start=1
    ):
        line = raw_line.strip()
        if not line:
            continue
        parts = line.split(None, 1)
        if len(parts) != 2:
            raise ValueError(
                f"{path}:{line_no}: expected '<sha256> <filename>', got {raw_line!r}"
            )
        digest, name = (
            parts[0].lower(),
            parts[1].removeprefix("*").removeprefix("./"),
        )
        if "/" in name or "\\" in name or name in {"", ".", ".."}:
            raise ValueError(
                f"{path}:{line_no}: expected bare filename in checksums, got {parts[1]!r}"
            )
        if not SHA256_RE.match(digest):
            raise ValueError(f"{path}:{line_no}: invalid SHA-256 hex digest {digest!r}")
        if name in {"SHA256SUMS.txt", "release-manifest.json"}:
            continue
        if name.endswith(".sha256"):
            continue
        if name in entries:
            raise ValueError(f"{path}:{line_no}: duplicate checksum entry for {name!r}")
        entries[name] = digest
    if not entries:
        raise ValueError(f"{path}: no checksum entries found")
    return entries


def infer_target(filename: str) -> str | None:
    for triple, ext in ARCHIVE_TARGETS:
        if filename.endswith(ext) and triple in filename:
            return triple
    return None


def require_asset_sha(checksums: dict[str, str], name: str) -> str:
    if name not in checksums:
        available = ", ".join(sorted(checksums))
        raise KeyError(
            f"missing expected asset {name!r} in checksums (found: {available})"
        )
    return checksums[name]


def build_release_manifest(
    version: str, tag: str, checksums: dict[str, str]
) -> dict[str, object]:
    clean = validate_version_tag(version, tag)
    assets = [
        {
            "name": name,
            "sha256": checksums[name],
            "target": infer_target(name),
        }
        for name in sorted(checksums)
    ]
    return {
        "schema_version": 1,
        "version": clean,
        "tag": tag,
        "prerelease": "-" in clean,
        "release_url": f"{REPO_URL}/releases/tag/{tag}",
        "assets": assets,
    }


def render_cask_ruby(version: str, tag: str, checksums: dict[str, str]) -> str:
    clean = validate_version_tag(version, tag)
    arm_dmg = f"baro-{tag}-aarch64-apple-darwin.dmg"
    sha_arm = require_asset_sha(checksums, arm_dmg)
    return f'''cask "baro" do
  version "{clean}"
  sha256 "{sha_arm}"

  url "{REPO_URL}/releases/download/v#{{version}}/baro-v#{{version}}-aarch64-apple-darwin.dmg"
  name "Baro"
  desc "Cross-platform system and workload monitor (desktop, TUI, and CLI)"
  homepage "{REPO_URL}"

  livecheck do
    url :url
    strategy :github_releases
  end

  depends_on arch: :arm64
  depends_on macos: :big_sur

  app "Baro.app"
  binary "#{{appdir}}/Baro.app/Contents/MacOS/baro"
  binary "#{{appdir}}/Baro.app/Contents/MacOS/barod"
  binary "#{{appdir}}/Baro.app/Contents/MacOS/baro-tray"

  uninstall quit: "com.github.mattpjohnston.baro",
            launchctl: "com.github.mattpjohnston.barod"

  caveats <<~EOS
    macOS builds are currently ad hoc signed and unnotarized. Before the first launch, clear Gatekeeper quarantine:
      xattr -dr com.apple.quarantine #{{appdir}}/Baro.app

    To keep continuous 30-day history running across logins, enable the LaunchAgent:
      baro server install
  EOS

  zap trash: [
    "~/.config/baro",
    "~/Library/LaunchAgents/com.github.mattpjohnston.barod.plist",
    "~/Library/Logs/Baro",
    "~/.local/share/baro",
  ]
end
'''


def render_formula_ruby(version: str, tag: str, checksums: dict[str, str]) -> str:
    validate_version_tag(version, tag)
    linux_x64 = f"baro-{tag}-x86_64-unknown-linux-gnu.tar.gz"
    sha_linux = require_asset_sha(checksums, linux_x64)
    return f'''class Baro < Formula
  desc "Cross-platform system and workload monitor"
  homepage "{REPO_URL}"
  url "{REPO_URL}/releases/download/{tag}/{linux_x64}"
  sha256 "{sha_linux}"
  license any_of: ["MIT", "Apache-2.0"]

  depends_on :linux
  depends_on arch: :x86_64

  def install
    bin.install "baro", "barod", "baro-gui", "baro-tray"
    libexec.install "baro-net-pair"
    pkgshare.install "barod.service"
  end

  def caveats
    <<~EOS
      To keep continuous 30-day history running across logins via systemd --user:
        baro server install
    EOS
  end

  test do
    assert_match version.to_s, shell_output("#{{bin}}/baro --version")
    assert_predicate libexec/"baro-net-pair", :executable?
  end
end
'''


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--version", required=True)
    parser.add_argument("--tag", required=True)
    parser.add_argument("--checksums", required=True, type=Path)
    parser.add_argument("--manifest-out", type=Path)
    parser.add_argument("--tap-out-dir", type=Path)
    args = parser.parse_args()

    checksums = parse_checksums(args.checksums)
    if args.manifest_out is not None:
        manifest = build_release_manifest(args.version, args.tag, checksums)
        args.manifest_out.parent.mkdir(parents=True, exist_ok=True)
        args.manifest_out.write_text(
            json.dumps(manifest, indent=2, sort_keys=True) + "\n",
            encoding="utf-8",
        )
    if args.tap_out_dir is not None:
        cask_path = args.tap_out_dir / "Casks" / "baro.rb"
        formula_path = args.tap_out_dir / "Formula" / "baro.rb"
        cask_path.parent.mkdir(parents=True, exist_ok=True)
        formula_path.parent.mkdir(parents=True, exist_ok=True)
        cask_path.write_text(
            render_cask_ruby(args.version, args.tag, checksums), encoding="utf-8"
        )
        formula_path.write_text(
            render_formula_ruby(args.version, args.tag, checksums), encoding="utf-8"
        )


if __name__ == "__main__":
    main()
