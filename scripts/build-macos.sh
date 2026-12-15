#!/usr/bin/env bash
# Builds the macOS release assets (Apple Silicon and Intel cross-compiled),
# for the release workflow, run locally on a Mac:
#
#   reborn-cli_<ver>_macos-arm64.tar.gz      reborn-desktop_<ver>_macos-arm64.dmg
#   reborn-cli_<ver>_macos-x64.tar.gz        reborn-desktop_<ver>_macos-x64.dmg
#   SHA256SUMS-macos.txt
#
# Output goes to dist/release-<ver>/ by default (override with --out <dir>).
# It publishes nothing.
#
# Usage: scripts/build-macos.sh [--skip-desktop] [--out <dir>]
set -euo pipefail
shopt -s nullglob

[ "$(uname -s)" = Darwin ] || { echo "error: run this on macOS" >&2; exit 1; }
cd "$(dirname "$0")/.."
export PATH="$HOME/.cargo/bin:$PATH"

skip_desktop=0
out=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    --skip-desktop)
      skip_desktop=1
      shift
      ;;
    --out)
      [ "$#" -ge 2 ] || { echo "error: --out requires a directory" >&2; exit 1; }
      out="$2"
      shift 2
      ;;
    *)
      echo "error: unknown argument: $1" >&2
      exit 1
      ;;
  esac
done

# Avoid baking an empty string into option_env!("REBORN_UPDATE_PUBKEY").
pubkey_trimmed="${REBORN_UPDATE_PUBKEY:-}"
pubkey_trimmed="${pubkey_trimmed//[[:space:]]/}"
if [ -z "$pubkey_trimmed" ]; then
  unset REBORN_UPDATE_PUBKEY
fi

ver=$(python3 -c '
import pathlib, sys
sys.path.insert(0, "scripts")
import importlib.util
spec = importlib.util.spec_from_file_location("assemble_release", "scripts/assemble-release.py")
mod = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mod)
print(mod.read_repo_version(pathlib.Path(".")))
')

out="${out:-dist/release-$ver}"
mkdir -p "$out"
rm -f "$out"/reborn-*_macos-* "$out/SHA256SUMS-macos.txt"
echo "==> reborn $ver for macOS -> $out"

targets=(aarch64-apple-darwin x86_64-apple-darwin)
arch_of() { case "$1" in aarch64-*) echo arm64 ;; x86_64-*) echo x64 ;; esac; }

rustup target add "${targets[@]}"

# The CLI embeds its web interface at compile time.
pnpm install --frozen-lockfile
pnpm --filter @reborn/desktop build

# libmediainfo for the media renamer (universal, so one copy serves both).
if [ "$skip_desktop" = 0 ]; then
  bash scripts/fetch-mediainfo.sh macos
  if [ ! -s apps/desktop/src-tauri/resources/mediainfo/libmediainfo.0.dylib ]; then
    echo "error: missing fetched libmediainfo.0.dylib" >&2
    exit 1
  fi
fi

for t in "${targets[@]}"; do
  a=$(arch_of "$t")
  expected_macho_arch="$a"
  if [ "$a" = x64 ]; then
    expected_macho_arch=x86_64
  fi
  echo "==> CLI ($t)"
  cargo build --release --locked --target "$t" -p reborn-cli --features reborn-cli/web
  for bin in reborn; do
    got_arch=$(lipo -archs "target/$t/release/$bin")
    if [ "$got_arch" != "$expected_macho_arch" ]; then
      echo "error: target/$t/release/$bin has arch '$got_arch', expected '$expected_macho_arch'" >&2
      exit 1
    fi
  done
  # COPYFILE_DISABLE=1 omits macOS AppleDouble (._*) metadata files.
  COPYFILE_DISABLE=1 tar -C "target/$t/release" -czf "$out/reborn-cli_${ver}_macos-$a.tar.gz" reborn

  if [ "$skip_desktop" = 0 ]; then
    echo "==> Desktop app ($t)"
    pnpm --filter @reborn/desktop tauri build --target "$t" --bundles dmg --config src-tauri/tauri.mediainfo.conf.json
    if [ -d "apps/desktop/src-tauri/target/$t/release/bundle/macos/reborn.app" ] && \
       [ ! -s "apps/desktop/src-tauri/target/$t/release/bundle/macos/reborn.app/Contents/Resources/mediainfo/libmediainfo.0.dylib" ]; then
      echo "error: bundled reborn.app ($t) is missing mediainfo/libmediainfo.0.dylib" >&2
      exit 1
    fi
    dmgs=(apps/desktop/src-tauri/target/"$t"/release/bundle/dmg/reborn_"${ver}"_*.dmg)
    if [ "${#dmgs[@]}" -ne 1 ]; then
      echo "error: expected exactly 1 DMG matching reborn_${ver}_*.dmg for $t, found ${#dmgs[@]}" >&2
      exit 1
    fi
    cp "${dmgs[0]}" "$out/reborn-desktop_${ver}_macos-$a.dmg"
  fi
done

(
  cd "$out"
  files=(reborn-*_macos-*)
  [ "${#files[@]}" -gt 0 ] || { echo "error: no macOS artifacts produced" >&2; exit 1; }
  LC_ALL=C shasum -a 256 "${files[@]}" > SHA256SUMS-macos.txt
)
echo "==> Done:"
cat "$out/SHA256SUMS-macos.txt"
