#!/bin/sh
set -eu

REPO="mattpjohnston/baro"
INSTALL_DIR="${BARO_INSTALL_DIR:-${HOME}/.local/bin}"
INSTALL_DESKTOP=1
INSTALL_SERVICE=0

while [ "$#" -gt 0 ]; do
  case "$1" in
    --no-desktop)
      INSTALL_DESKTOP=0
      shift
      ;;
    --install-service)
      INSTALL_SERVICE=1
      shift
      ;;
    -h|--help)
      printf 'Usage: install.sh [--no-desktop] [--install-service]\n'
      printf 'Environment: BARO_VERSION (e.g. v0.1.0-alpha.5), BARO_INSTALL_DIR (default ~/.local/bin)\n'
      exit 0
      ;;
    *)
      printf 'error: unknown option %s\n' "$1" >&2
      exit 2
      ;;
  esac
done

require_cmd() {
  if ! command -v "$1" >/dev/null 2>&1; then
    printf "error: required command '%s' was not found in PATH\n" "$1" >&2
    exit 1
  fi
}

require_cmd curl
require_cmd awk
require_cmd mktemp

os="$(uname -s)"
arch="$(uname -m)"

case "${os}/${arch}" in
  Linux/x86_64|Linux/amd64)
    target="x86_64-unknown-linux-gnu"
    ext="tar.gz"
    require_cmd tar
    ;;
  Darwin/arm64|Darwin/aarch64)
    target="aarch64-apple-darwin"
    ext="dmg"
    require_cmd hdiutil
    require_cmd ditto
    ;;
  *)
    printf 'error: unsupported platform %s/%s; download a release from https://github.com/%s/releases\n' "$os" "$arch" "$REPO" >&2
    exit 1
    ;;
esac

extract_tag_field() {
  if command -v python3 >/dev/null 2>&1; then
    python3 -c '
import json, sys
data = json.load(sys.stdin)
items = data if isinstance(data, list) else [data]
releases = [r for r in items if not r.get("draft")]
stable = [r for r in releases if not r.get("prerelease")]
chosen = (stable or releases or [None])[0]
if chosen is None or not chosen.get("tag_name"):
    sys.exit(1)
sys.stdout.write(chosen["tag_name"])
'
  elif command -v jq >/dev/null 2>&1; then
    jq -r '
      (if type == "array" then . else [.] end)
      | map(select(.draft | not)) as $r
      | ((($r | map(select(.prerelease | not))) + $r)[0].tag_name // empty)
    '
  else
    printf "error: python3 or jq is required to resolve the latest release tag (or set BARO_VERSION)\n" >&2
    exit 1
  fi
}

resolve_latest_tag() {
  tmp_api="$1"
  status="$(curl --proto '=https' --tlsv1.2 --globoff -sSL -H 'Accept: application/vnd.github+json' -o "${tmp_api}/latest.json" -w '%{http_code}' -- "https://api.github.com/repos/${REPO}/releases/latest")"
  if [ "$status" = "200" ]; then
    extract_tag_field < "${tmp_api}/latest.json"
    return
  fi
  if [ "$status" != "404" ]; then
    printf "error: GitHub API returned HTTP %s resolving latest release\n" "$status" >&2
    exit 1
  fi
  # No stable release exists yet; pick the newest non-draft prerelease.
  curl --proto '=https' --tlsv1.2 --globoff -fsSL -H 'Accept: application/vnd.github+json' -o "${tmp_api}/releases.json" -- "https://api.github.com/repos/${REPO}/releases?per_page=20"
  extract_tag_field < "${tmp_api}/releases.json"
}

tmpdir="$(mktemp -d)"
mount_point=""
staged_baro=""
staged_barod=""
staged_gui=""
staged_tray=""
staged_pair=""
staged_desktop=""
staged_icon=""
staged_app=""
backup_dir=""
app_dir=""
cleanup() {
  if [ -n "${mount_point:-}" ] && [ -d "$mount_point" ]; then
    hdiutil detach "$mount_point" >/dev/null 2>&1 || hdiutil detach -force "$mount_point" >/dev/null 2>&1 || true
  fi
  for tmp_item in "$staged_baro" "$staged_barod" "$staged_gui" "$staged_tray" "$staged_pair" "$staged_desktop" "$staged_icon"; do
    if [ -n "$tmp_item" ] && [ -e "$tmp_item" ]; then
      rm -f "$tmp_item" || true
    fi
  done
  if [ -n "$staged_app" ] && [ -e "$staged_app" ]; then
    rm -rf "$staged_app" || true
  fi
  if [ -n "$backup_dir" ]; then
    if [ -e "${backup_dir}/Baro.app" ] || [ -L "${backup_dir}/Baro.app" ]; then
      if [ ! -e "${app_dir}/Baro.app" ] && [ ! -L "${app_dir}/Baro.app" ]; then
        mv "${backup_dir}/Baro.app" "${app_dir}/Baro.app" || true
      fi
    fi
    rm -rf "$backup_dir" || true
  fi
  rm -rf "$tmpdir" || true
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

if [ -n "${BARO_VERSION:-}" ]; then
  tag="$BARO_VERSION"
  case "$tag" in
    v*) ;;
    V*) tag="v${tag#V}" ;;
    *) tag="v${tag}" ;;
  esac
else
  tag="$(resolve_latest_tag "$tmpdir")"
  if [ -z "$tag" ]; then
    printf 'error: failed to resolve latest release tag from GitHub\n' >&2
    exit 1
  fi
fi

if ! TAG_CHECK="$tag" awk 'BEGIN { exit !(ENVIRON["TAG_CHECK"] ~ /^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$/) }'; then
  printf "error: invalid release tag '%s' (expected vX.Y.Z or vX.Y.Z-pre)\n" "$tag" >&2
  exit 1
fi

archive="baro-${tag}-${target}.${ext}"
base_url="https://github.com/${REPO}/releases/download/${tag}"

printf 'Downloading %s (%s)...\n' "$archive" "$tag"
curl --proto '=https' --tlsv1.2 --globoff -fsSL -o "${tmpdir}/${archive}" -- "${base_url}/${archive}"

expected=""
sums_status="$(curl --proto '=https' --tlsv1.2 --globoff -sSL -o "${tmpdir}/SHA256SUMS.txt" -w '%{http_code}' -- "${base_url}/SHA256SUMS.txt")"
if [ "$sums_status" = "200" ]; then
  expected="$(awk -v file="$archive" '{ gsub(/\r$/, ""); sub(/^\*/, "", $2); sub(/^\.\//, "", $2); if ($2 == file) { print tolower($1); exit } }' "${tmpdir}/SHA256SUMS.txt")"
  if [ -z "$expected" ]; then
    printf 'error: %s missing from SHA256SUMS.txt\n' "$archive" >&2
    exit 1
  fi
elif [ "$sums_status" = "404" ]; then
  # Releases prior to the unified contract shipped sibling <archive>.sha256 files.
  curl --proto '=https' --tlsv1.2 --globoff -fsSL -o "${tmpdir}/${archive}.sha256" -- "${base_url}/${archive}.sha256"
  expected="$(awk '{ gsub(/\r$/, ""); print tolower($1); exit }' "${tmpdir}/${archive}.sha256")"
else
  printf 'error: HTTP %s downloading SHA256SUMS.txt\n' "$sums_status" >&2
  exit 1
fi

if ! EXPECTED_CHECK="$expected" awk 'BEGIN { exit !(ENVIRON["EXPECTED_CHECK"] ~ /^[0-9a-f]{64}$/) }'; then
  printf 'error: invalid SHA-256 checksum for %s\n' "$archive" >&2
  exit 1
fi

if command -v sha256sum >/dev/null 2>&1; then
  actual="$(sha256sum "${tmpdir}/${archive}" | awk '{print tolower($1)}')"
elif command -v shasum >/dev/null 2>&1; then
  actual="$(shasum -a 256 "${tmpdir}/${archive}" | awk '{print tolower($1)}')"
else
  printf 'error: neither sha256sum nor shasum found to verify download checksum\n' >&2
  exit 1
fi

if [ "$actual" != "$expected" ]; then
  printf 'error: SHA-256 mismatch for %s\n  expected: %s\n  actual:   %s\n' "$archive" "$expected" "$actual" >&2
  exit 1
fi

mkdir -p "$INSTALL_DIR"

if [ "$os" = "Linux" ]; then
  extract_dir="${tmpdir}/extract"
  mkdir -p "$extract_dir"
  tar -xzf "${tmpdir}/${archive}" -C "$extract_dir"
  pkg_dir="${extract_dir}/baro-${tag}-${target}"
  if [ -L "$pkg_dir" ]; then
    printf 'error: extracted package directory must not be a symlink\n' >&2
    exit 1
  fi
  if [ ! -d "$pkg_dir" ]; then
    pkg_dir="$extract_dir"
  fi

  # Validate core binaries before modifying INSTALL_DIR; bundle baro-net-pair when present
  # (releases prior to v0.1.0-alpha.8 shipped only baro, barod, and baro-gui).
  for bin in baro barod baro-gui; do
    src="${pkg_dir}/${bin}"
    if [ -L "$src" ] || [ ! -f "$src" ]; then
      printf "error: extracted archive did not contain regular '%s' binary\n" "$bin" >&2
      exit 1
    fi
  done
  has_tray_helper=0
  if [ -e "${pkg_dir}/baro-tray" ] || [ -L "${pkg_dir}/baro-tray" ]; then
    if [ -L "${pkg_dir}/baro-tray" ] || [ ! -f "${pkg_dir}/baro-tray" ]; then
      printf "error: extracted archive contains invalid 'baro-tray' entry\n" >&2
      exit 1
    fi
    has_tray_helper=1
  fi
  has_pair_helper=0
  if [ -e "${pkg_dir}/baro-net-pair" ] || [ -L "${pkg_dir}/baro-net-pair" ]; then
    if [ -L "${pkg_dir}/baro-net-pair" ] || [ ! -f "${pkg_dir}/baro-net-pair" ]; then
      printf "error: extracted archive contains invalid 'baro-net-pair' entry\n" >&2
      exit 1
    fi
    has_pair_helper=1
  fi

  staged_baro="$(mktemp "${INSTALL_DIR}/.baro.tmp.XXXXXX")"
  staged_barod="$(mktemp "${INSTALL_DIR}/.barod.tmp.XXXXXX")"
  staged_gui="$(mktemp "${INSTALL_DIR}/.baro-gui.tmp.XXXXXX")"
  cp "${pkg_dir}/baro" "$staged_baro" && chmod 755 "$staged_baro"
  cp "${pkg_dir}/barod" "$staged_barod" && chmod 755 "$staged_barod"
  cp "${pkg_dir}/baro-gui" "$staged_gui" && chmod 755 "$staged_gui"
  if [ "$has_tray_helper" -eq 1 ]; then
    staged_tray="$(mktemp "${INSTALL_DIR}/.baro-tray.tmp.XXXXXX")"
    cp "${pkg_dir}/baro-tray" "$staged_tray" && chmod 755 "$staged_tray"
  fi
  if [ "$has_pair_helper" -eq 1 ]; then
    staged_pair="$(mktemp "${INSTALL_DIR}/.baro-net-pair.tmp.XXXXXX")"
    cp "${pkg_dir}/baro-net-pair" "$staged_pair" && chmod 755 "$staged_pair"
  fi

  mv -f "$staged_baro" "${INSTALL_DIR}/baro" && staged_baro=""
  mv -f "$staged_barod" "${INSTALL_DIR}/barod" && staged_barod=""
  mv -f "$staged_gui" "${INSTALL_DIR}/baro-gui" && staged_gui=""
  if [ "$has_tray_helper" -eq 1 ]; then
    mv -f "$staged_tray" "${INSTALL_DIR}/baro-tray" && staged_tray=""
  fi
  if [ "$has_pair_helper" -eq 1 ]; then
    mv -f "$staged_pair" "${INSTALL_DIR}/baro-net-pair" && staged_pair=""
  fi

  if [ "$INSTALL_DESKTOP" -eq 1 ]; then
    data_home="${XDG_DATA_HOME:-${HOME}/.local/share}"
    if [ -f "${pkg_dir}/baro.desktop" ] && [ ! -L "${pkg_dir}/baro.desktop" ]; then
      mkdir -p "${data_home}/applications"
      staged_desktop="$(mktemp "${data_home}/applications/.baro.desktop.tmp.XXXXXX")"
      cp "${pkg_dir}/baro.desktop" "$staged_desktop"
      chmod 644 "$staged_desktop"
      mv -f "$staged_desktop" "${data_home}/applications/baro.desktop"
      staged_desktop=""
    fi
    if [ -f "${pkg_dir}/baro.svg" ] && [ ! -L "${pkg_dir}/baro.svg" ]; then
      mkdir -p "${data_home}/icons/hicolor/scalable/apps"
      staged_icon="$(mktemp "${data_home}/icons/hicolor/scalable/apps/.baro.svg.tmp.XXXXXX")"
      cp "${pkg_dir}/baro.svg" "$staged_icon"
      chmod 644 "$staged_icon"
      mv -f "$staged_icon" "${data_home}/icons/hicolor/scalable/apps/baro.svg"
      staged_icon=""
    fi
  fi

  installed_ver="$("${INSTALL_DIR}/baro" --version)"
  installed_bins="baro, barod, baro-gui"
  if [ "$has_tray_helper" -eq 1 ]; then
    installed_bins="${installed_bins}, baro-tray"
  fi
  if [ "$has_pair_helper" -eq 1 ]; then
    installed_bins="${installed_bins}, baro-net-pair"
  fi
  printf 'Installed %s (%s) to %s\n' "$installed_ver" "$installed_bins" "$INSTALL_DIR"
  if [ "$INSTALL_SERVICE" -eq 1 ]; then
    "${INSTALL_DIR}/baro" server install
  else
    printf 'To keep 30-day history running across logins, run: %s/baro server install\n' "$INSTALL_DIR"
  fi
else
  mount_point="${tmpdir}/mount"
  mkdir -p "$mount_point"
  hdiutil attach "${tmpdir}/${archive}" -readonly -nobrowse -mountpoint "$mount_point" >/dev/null
  if [ -L "${mount_point}/Baro.app" ] || [ ! -d "${mount_point}/Baro.app" ]; then
    printf 'error: Baro.app directory not found in disk image\n' >&2
    exit 1
  fi
  has_mac_tray=0
  if [ -e "${mount_point}/Baro.app/Contents/MacOS/baro-tray" ] || [ -L "${mount_point}/Baro.app/Contents/MacOS/baro-tray" ]; then
    if [ -L "${mount_point}/Baro.app/Contents/MacOS/baro-tray" ] || [ ! -f "${mount_point}/Baro.app/Contents/MacOS/baro-tray" ]; then
      printf 'error: Baro.app contains invalid baro-tray entry\n' >&2
      exit 1
    fi
    has_mac_tray=1
  fi
  if [ -e "${mount_point}/Baro.app/Contents/MacOS/baro-net-pair" ] || [ -L "${mount_point}/Baro.app/Contents/MacOS/baro-net-pair" ]; then
    if [ -L "${mount_point}/Baro.app/Contents/MacOS/baro-net-pair" ] || [ ! -f "${mount_point}/Baro.app/Contents/MacOS/baro-net-pair" ]; then
      printf 'error: Baro.app contains invalid baro-net-pair entry\n' >&2
      exit 1
    fi
  fi

  if [ -d "/Applications" ] && [ -w "/Applications" ]; then
    app_dir="/Applications"
  else
    app_dir="${HOME}/Applications"
    mkdir -p "$app_dir"
  fi

  staged_app="$(mktemp -d "${app_dir}/.Baro.app.tmp.XXXXXX")"
  ditto "${mount_point}/Baro.app" "${staged_app}/Baro.app"

  if [ -e "${app_dir}/Baro.app" ] || [ -L "${app_dir}/Baro.app" ]; then
    backup_dir="$(mktemp -d "${app_dir}/.Baro.app.bak.XXXXXX")"
    mv "${app_dir}/Baro.app" "${backup_dir}/Baro.app"
  fi
  if ! mv "${staged_app}/Baro.app" "${app_dir}/Baro.app"; then
    if [ -n "$backup_dir" ] && { [ -e "${backup_dir}/Baro.app" ] || [ -L "${backup_dir}/Baro.app" ]; }; then
      mv "${backup_dir}/Baro.app" "${app_dir}/Baro.app" || true
    fi
    printf 'error: failed to install Baro.app into %s\n' "$app_dir" >&2
    exit 1
  fi
  rm -rf "$staged_app" || true
  staged_app=""
  if [ -n "$backup_dir" ]; then
    rm -rf "$backup_dir" || true
    backup_dir=""
  fi

  ln -sf "${app_dir}/Baro.app/Contents/MacOS/baro" "${INSTALL_DIR}/baro"
  ln -sf "${app_dir}/Baro.app/Contents/MacOS/barod" "${INSTALL_DIR}/barod"
  linked_bins="baro, barod"
  if [ "$has_mac_tray" -eq 1 ]; then
    ln -sf "${app_dir}/Baro.app/Contents/MacOS/baro-tray" "${INSTALL_DIR}/baro-tray"
    linked_bins="baro, barod, baro-tray"
  fi

  installed_ver="$("${INSTALL_DIR}/baro" --version)"
  printf 'Installed %s to %s/Baro.app and linked %s in %s\n' "$installed_ver" "$app_dir" "$linked_bins" "$INSTALL_DIR"
  printf 'Note: macOS builds are currently ad hoc signed. Run this once before first Finder launch:\n'
  printf '  xattr -dr com.apple.quarantine "%s/Baro.app"\n' "$app_dir"
  if [ "$INSTALL_SERVICE" -eq 1 ]; then
    "${INSTALL_DIR}/baro" server install
  else
    printf 'To keep 30-day history running across logins, run: %s/baro server install\n' "$INSTALL_DIR"
  fi
fi

case ":${PATH}:" in
  *":${INSTALL_DIR}:"*) ;;
  *)
    # shellcheck disable=SC2016
    printf '\nAdd %s to your PATH, for example:\n  export PATH="%s:$PATH"\n' "$INSTALL_DIR" "$INSTALL_DIR"
    ;;
esac
