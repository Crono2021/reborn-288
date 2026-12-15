#!/usr/bin/env python3
"""Strict release staging, verification, and assembly for reborn.

Subcommands:
  stage-desktop   Select, verify, and stage Tauri desktop installers on a build runner.
  verify-appimage Inspect a Linux AppImage via ELF header + unsquashfs without executing it.
  assemble        Verify all platform artifacts, build release archives, latest.json, and SHA256SUMS.txt.
"""

from __future__ import annotations

import argparse
import datetime as dt
import fnmatch
import gzip
import hashlib
import io
import json
import os
import re
import shutil
import stat
import struct
import subprocess
import sys
import tarfile
import zipfile
from pathlib import Path
from typing import Any

SEMVER_RE = re.compile(r"^\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?$")
HEX_64_RE = re.compile(r"^[0-9a-fA-F]{64}$")
HEX_128_RE = re.compile(r"^[0-9a-fA-F]{128}$")

EM_X86_64 = 62
EM_AARCH64 = 183

REQUIRED_APPIMAGE_ENTRIES = (
    "squashfs-root/usr/bin/reborn-desktop",
    "squashfs-root/usr/lib/reborn/mediainfo/libmediainfo.so.0",
)
FORBIDDEN_APPIMAGE_ENTRIES = (
    "squashfs-root/usr/bin/linuxdeploy",
)
REQUIRED_DEB_ENTRIES = (
    "usr/bin/reborn-desktop",
    "usr/lib/reborn/mediainfo/libmediainfo.so.0",
)


class ReleaseError(RuntimeError):
    """Raised when any release precondition or artifact verification fails."""


def _parse_toml_section_version(path: Path, section_header: str) -> str:
    if not path.is_file():
        raise ReleaseError(f"missing version file: {path}")
    text = path.read_text(encoding="utf-8")
    try:
        import tomllib  # Python 3.11+

        data = tomllib.loads(text)
        cur: Any = data
        for part in section_header.split("."):
            if not isinstance(cur, dict) or part not in cur:
                raise ReleaseError(f"missing [{section_header}] in {path}")
            cur = cur[part]
        version = cur.get("version") if isinstance(cur, dict) else None
        if not isinstance(version, str) or not version.strip():
            raise ReleaseError(f"missing [{section_header}].version in {path}")
        return version.strip()
    except ModuleNotFoundError:
        in_section = False
        target = f"[{section_header}]"
        for raw_line in text.splitlines():
            line = raw_line.split("#", 1)[0].strip()
            if not line:
                continue
            if line.startswith("["):
                in_section = line == target
                continue
            if in_section:
                m = re.match(r'^version\s*=\s*"([^"]+)"\s*$', line)
                if m:
                    return m.group(1).strip()
        raise ReleaseError(f"missing [{section_header}].version in {path}")


def read_repo_version(repo_root: Path) -> str:
    """Read and cross-check the version across Cargo.toml, src-tauri/Cargo.toml, and tauri.conf.json."""
    workspace_ver = _parse_toml_section_version(
        repo_root / "Cargo.toml", "workspace.package"
    )
    tauri_cargo_ver = _parse_toml_section_version(
        repo_root / "apps/desktop/src-tauri/Cargo.toml", "package"
    )
    tauri_conf_path = repo_root / "apps/desktop/src-tauri/tauri.conf.json"
    if not tauri_conf_path.is_file():
        raise ReleaseError(f"missing version file: {tauri_conf_path}")
    tauri_conf = json.loads(tauri_conf_path.read_text(encoding="utf-8"))
    tauri_conf_ver = str(tauri_conf.get("version", "")).strip()
    if not tauri_conf_ver:
        raise ReleaseError(f"missing version in {tauri_conf_path}")

    versions = {
        "Cargo.toml": workspace_ver,
        "apps/desktop/src-tauri/Cargo.toml": tauri_cargo_ver,
        "apps/desktop/src-tauri/tauri.conf.json": tauri_conf_ver,
    }
    unique = set(versions.values())
    if len(unique) != 1:
        details = ", ".join(f"{k}={v}" for k, v in versions.items())
        raise ReleaseError(f"version mismatch across repo manifests: {details}")

    version = workspace_ver
    if not SEMVER_RE.match(version):
        raise ReleaseError(f"invalid version format in repo manifests: {version!r}")
    return version


def verify_compiled_reborn_version(reborn_bin: Path, expected_version: str) -> None:
    if not reborn_bin.is_file():
        raise ReleaseError(f"missing Linux x86_64 reborn binary: {reborn_bin}")
    mode = reborn_bin.stat().st_mode
    os.chmod(reborn_bin, mode | stat.S_IXUSR | stat.S_IXGRP | stat.S_IXOTH)
    proc = subprocess.run(
        [str(reborn_bin), "--version"],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise ReleaseError(
            f"failed to run '{reborn_bin} --version' (exit {proc.returncode}): {proc.stderr.strip()}"
        )
    got = proc.stdout.strip()
    expected = f"reborn {expected_version}"
    if got != expected:
        raise ReleaseError(
            f"compiled binary version mismatch: expected {expected!r}, got {got!r}"
        )


def resolve_release_tag(
    version: str, github_ref: str | None, github_ref_name: str | None
) -> str:
    """Validate tag matches compiled version on tag builds; otherwise return v<version>."""
    expected_tag = f"v{version}"
    ref = (github_ref or "").strip()
    ref_name = (github_ref_name or "").strip()
    if ref.startswith("refs/tags/"):
        tag = ref[len("refs/tags/") :]
        if ref_name and ref_name != tag:
            raise ReleaseError(
                f"inconsistent git tag metadata: ref={ref!r}, ref_name={ref_name!r}"
            )
        if tag != expected_tag:
            raise ReleaseError(
                f"git tag {tag!r} does not match compiled version {version!r} (expected {expected_tag!r})"
            )
        return tag
    return expected_tag


def require_non_empty_file(path: Path, label: str) -> Path:
    if not path.is_file():
        raise ReleaseError(f"missing required {label}: {path}")
    if path.stat().st_size == 0:
        raise ReleaseError(f"required {label} is empty: {path}")
    return path


def verify_elf_header(path: Path, expected_machine: int, label: str) -> tuple[int, int, int]:
    """Verify 64-bit little-endian ELF header and return (e_shoff, e_shentsize, e_shnum)."""
    require_non_empty_file(path, label)
    with path.open("rb") as f:
        hdr = f.read(64)
    if len(hdr) < 64 or hdr[:4] != b"\x7fELF":
        raise ReleaseError(f"{label} is not an ELF binary: {path}")
    ei_class, ei_data = hdr[4], hdr[5]
    if ei_class != 2 or ei_data != 1:
        raise ReleaseError(
            f"{label} is not a 64-bit little-endian ELF binary (class={ei_class}, data={ei_data}): {path}"
        )
    e_machine = struct.unpack_from("<H", hdr, 18)[0]
    if e_machine != expected_machine:
        raise ReleaseError(
            f"{label} has unexpected ELF machine {e_machine} (expected {expected_machine}): {path}"
        )
    e_shoff = struct.unpack_from("<Q", hdr, 40)[0]
    e_shentsize, e_shnum = struct.unpack_from("<HH", hdr, 58)
    return e_shoff, e_shentsize, e_shnum


def verify_pe_header(path: Path, label: str) -> None:
    require_non_empty_file(path, label)
    with path.open("rb") as f:
        magic = f.read(2)
    if magic != b"MZ":
        raise ReleaseError(f"{label} is not a Windows PE executable: {path}")


def verify_appimage(path: Path, arch: str, check_squashfs: bool = True) -> None:
    """Verify a Linux Type 2 AppImage without executing it."""
    if arch == "x64":
        expected_machine = EM_X86_64
    elif arch == "arm64":
        expected_machine = EM_AARCH64
    else:
        raise ReleaseError(f"unsupported AppImage arch: {arch!r}")

    if path.name.lower().startswith("linuxdeploy"):
        raise ReleaseError(f"refusing linuxdeploy helper AppImage: {path}")

    e_shoff, e_shentsize, e_shnum = verify_elf_header(
        path, expected_machine, f"Linux {arch} AppImage"
    )
    offset = e_shoff + e_shentsize * e_shnum
    file_size = path.stat().st_size
    if offset <= 0 or offset + 4 > file_size:
        raise ReleaseError(
            f"invalid AppImage ELF/SquashFS offset {offset} (size {file_size}): {path}"
        )
    with path.open("rb") as f:
        f.seek(offset)
        magic = f.read(4)
    if magic != b"hsqs":
        raise ReleaseError(
            f"AppImage does not contain a SquashFS image at offset {offset} (magic={magic!r}): {path}"
        )

    if not check_squashfs:
        return

    unsquashfs = shutil.which("unsquashfs")
    if not unsquashfs:
        raise ReleaseError(
            "unsquashfs is required to verify AppImage contents (install squashfs-tools)"
        )
    proc = subprocess.run(
        [unsquashfs, "-o", str(offset), "-l", str(path)],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise ReleaseError(
            f"unsquashfs failed on {path} (exit {proc.returncode}): {proc.stderr.strip()}"
        )
    entries = {line.strip() for line in proc.stdout.splitlines() if line.strip()}
    for forbidden in FORBIDDEN_APPIMAGE_ENTRIES:
        if forbidden in entries:
            raise ReleaseError(
                f"AppImage {path} contains forbidden tool entry {forbidden!r} (looks like linuxdeploy, not reborn)"
            )
    missing = [req for req in REQUIRED_APPIMAGE_ENTRIES if req not in entries]
    if missing:
        raise ReleaseError(
            f"AppImage {path} is missing required payload entries: {', '.join(missing)}"
        )


def verify_deb(path: Path) -> None:
    require_non_empty_file(path, "Debian package")
    with path.open("rb") as f:
        magic = f.read(8)
    if magic != b"!<arch>\n":
        raise ReleaseError(f"invalid Debian package archive header: {path}")
    dpkg_deb = shutil.which("dpkg-deb")
    if not dpkg_deb:
        return
    proc = subprocess.run(
        [dpkg_deb, "-c", str(path)],
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        raise ReleaseError(
            f"dpkg-deb -c failed on {path} (exit {proc.returncode}): {proc.stderr.strip()}"
        )
    paths: set[str] = set()
    for line in proc.stdout.splitlines():
        parts = line.split(None, 5)
        if len(parts) == 6:
            entry = parts[5].split(" -> ", 1)[0]
            if entry.startswith("./"):
                entry = entry[2:]
            entry = entry.lstrip("/")
            paths.add(entry)
    missing = [req for req in REQUIRED_DEB_ENTRIES if req not in paths]
    if missing:
        raise ReleaseError(
            f"Debian package {path} is missing required payload entries: {', '.join(missing)}"
        )


def verify_macos_tarball(path: Path) -> None:
    require_non_empty_file(path, "macOS CLI tarball")
    try:
        with tarfile.open(path, "r:gz") as tf:
            members = [m for m in tf.getmembers() if m.isfile()]
    except (tarfile.TarError, OSError) as exc:
        raise ReleaseError(f"invalid macOS CLI tarball {path}: {exc}") from exc

    names = [m.name[2:] if m.name.startswith("./") else m.name for m in members]
    if any(Path(n).name.startswith("._") for n in names):
        raise ReleaseError(
            f"macOS CLI tarball {path} contains AppleDouble metadata entries: {names}"
        )
    expected = {"reborn"}
    if set(names) != expected or len(names) != len(expected):
        raise ReleaseError(
            f"macOS CLI tarball {path} must contain exactly {sorted(expected)}, got {sorted(names)}"
        )
    for m in members:
        if m.size <= 0:
            raise ReleaseError(f"macOS CLI tarball {path} has empty entry {m.name!r}")


def find_single_bundle_file(
    base_dir: Path, expected_parent_dir: str, pattern: str, label: str
) -> Path:
    """Locate exactly one regular file inside a specific bundle subdirectory matching pattern."""
    if not base_dir.is_dir():
        raise ReleaseError(f"missing artifact directory for {label}: {base_dir}")
    matches: list[Path] = []
    other_candidates: list[str] = []
    for path in sorted(base_dir.rglob("*")):
        if not path.is_file() or path.is_symlink():
            continue
        if path.parent.name != expected_parent_dir:
            continue
        if fnmatch.fnmatch(path.name, pattern):
            matches.append(path)
        else:
            other_candidates.append(str(path.relative_to(base_dir)))
    if len(matches) == 0:
        extra = (
            f" (found non-matching files in {expected_parent_dir}/: {', '.join(other_candidates)})"
            if other_candidates
            else ""
        )
        raise ReleaseError(
            f"missing {label}: expected exactly 1 file matching {expected_parent_dir}/{pattern} under {base_dir}{extra}"
        )
    if len(matches) > 1:
        listed = ", ".join(str(p.relative_to(base_dir)) for p in matches)
        raise ReleaseError(
            f"ambiguous {label}: expected exactly 1 file matching {expected_parent_dir}/{pattern} under {base_dir}, found {len(matches)}: {listed}"
        )
    return require_non_empty_file(matches[0], label)


def sha256_file(path: Path) -> str:
    h = hashlib.sha256()
    with path.open("rb") as f:
        while True:
            chunk = f.read(1024 * 1024)
            if not chunk:
                break
            h.update(chunk)
    return h.hexdigest()


def create_cli_tar_gz(dst: Path, reborn_bin: Path) -> None:
    """Create a clean, deterministic tar.gz containing reborn.

    The coordinator ships from its own repository (Reborn288/reborn-coordinator).
    """
    raw_buf = io.BytesIO()
    with tarfile.open(fileobj=raw_buf, mode="w", format=tarfile.PAX_FORMAT) as tf:
        for name, src in (("reborn", reborn_bin),):
            data = src.read_bytes()
            info = tarfile.TarInfo(name=name)
            info.size = len(data)
            info.mode = 0o755
            info.mtime = 0
            info.uid = 0
            info.gid = 0
            info.uname = ""
            info.gname = ""
            tf.addfile(info, io.BytesIO(data))
    with dst.open("wb") as out_f:
        with gzip.GzipFile(filename="", mode="wb", fileobj=out_f, mtime=0) as gz:
            gz.write(raw_buf.getvalue())


def create_cli_zip(dst: Path, reborn_exe: Path) -> None:
    """Create a clean zip archive containing reborn.exe."""
    with zipfile.ZipFile(dst, mode="w", compression=zipfile.ZIP_DEFLATED) as zf:
        for name, src in (("reborn.exe", reborn_exe),):
            zi = zipfile.ZipInfo(filename=name, date_time=(1980, 1, 1, 0, 0, 0))
            zi.compress_type = zipfile.ZIP_DEFLATED
            zf.writestr(zi, src.read_bytes())


def sign_target(
    reborn_bin: Path,
    target_key: str,
    version: str,
    sha256_hex: str,
    signing_key: str,
    member: str | None = None,
) -> str:
    """Invoke `reborn update sign` passing REBORN_SIGNING_KEY only via environment."""
    env = os.environ.copy()
    env["REBORN_SIGNING_KEY"] = signing_key
    cmd = [
        str(reborn_bin),
        "update",
        "sign",
        "--target",
        target_key,
        "--version",
        version,
        "--sha256",
        sha256_hex,
    ]
    if member is not None:
        cmd.extend(["--member", member])
    proc = subprocess.run(
        cmd,
        capture_output=True,
        text=True,
        env=env,
        check=False,
    )
    if proc.returncode != 0:
        # Never echo environment variables or key material in error messages.
        raise ReleaseError(
            f"failed to sign target {target_key!r} (exit {proc.returncode})"
        )
    sig = proc.stdout.strip()
    if not HEX_128_RE.match(sig):
        raise ReleaseError(
            f"unexpected Ed25519 signature output for target {target_key!r} (expected 128 hex chars)"
        )
    return sig.lower()


def stage_desktop(
    repo_root: Path, bundle_dir: Path, platform: str, output_dir: Path
) -> list[Path]:
    version = read_repo_version(repo_root)
    if output_dir.exists():
        shutil.rmtree(output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)
    staged: list[Path] = []

    if platform in ("linux-x64", "linux-arm64"):
        arch = "x64" if platform == "linux-x64" else "arm64"
        appimage = find_single_bundle_file(
            bundle_dir, "appimage", f"reborn_{version}_*.AppImage", f"{platform} AppImage"
        )
        verify_appimage(appimage, arch=arch, check_squashfs=True)
        deb = find_single_bundle_file(
            bundle_dir, "deb", f"reborn_{version}_*.deb", f"{platform} DEB"
        )
        verify_deb(deb)

        appimage_dst = output_dir / "appimage" / appimage.name
        appimage_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(appimage, appimage_dst)
        staged.append(appimage_dst)

        deb_dst = output_dir / "deb" / deb.name
        deb_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(deb, deb_dst)
        staged.append(deb_dst)
    elif platform == "windows-x64":
        nsis = find_single_bundle_file(
            bundle_dir,
            "nsis",
            f"reborn_{version}_*-setup.exe",
            "Windows x64 NSIS installer",
        )
        verify_pe_header(nsis, "Windows x64 NSIS installer")
        nsis_dst = output_dir / "nsis" / nsis.name
        nsis_dst.parent.mkdir(parents=True, exist_ok=True)
        shutil.copy2(nsis, nsis_dst)
        staged.append(nsis_dst)
    else:
        raise ReleaseError(f"unsupported desktop platform: {platform!r}")

    return staged


def assemble_release(
    repo_root: Path,
    artifacts_dir: Path,
    output_dir: Path,
    github_repo: str,
    github_ref: str | None = None,
    github_ref_name: str | None = None,
    check_squashfs: bool = True,
    pub_date: str | None = None,
) -> dict[str, Any]:
    if not github_repo or "/" not in github_repo:
        raise ReleaseError(f"invalid --github-repo value: {github_repo!r}")

    version = read_repo_version(repo_root)
    release_tag = resolve_release_tag(version, github_ref, github_ref_name)

    # 1. Validate required CLI binaries (the coordinator has its own releases).
    cli_x64 = artifacts_dir / "reborn-x86_64-unknown-linux-gnu/reborn"
    cli_arm64 = artifacts_dir / "reborn-aarch64-unknown-linux-gnu/reborn"
    cli_win = artifacts_dir / "reborn-x86_64-pc-windows-msvc/reborn.exe"

    verify_elf_header(cli_x64, EM_X86_64, "Linux x64 CLI binary")
    verify_elf_header(cli_arm64, EM_AARCH64, "Linux arm64 CLI binary")
    verify_pe_header(cli_win, "Windows x64 CLI binary")

    verify_compiled_reborn_version(cli_x64, version)

    # 2. Validate required Desktop installers (strictly restricted to expected bundle dirs + product name + version).
    appimage_x64 = find_single_bundle_file(
        artifacts_dir / "desktop-ubuntu-22.04",
        "appimage",
        f"reborn_{version}_*.AppImage",
        "Linux x64 AppImage",
    )
    verify_appimage(appimage_x64, arch="x64", check_squashfs=check_squashfs)

    deb_x64 = find_single_bundle_file(
        artifacts_dir / "desktop-ubuntu-22.04",
        "deb",
        f"reborn_{version}_*.deb",
        "Linux x64 DEB",
    )
    verify_deb(deb_x64)

    appimage_arm64 = find_single_bundle_file(
        artifacts_dir / "desktop-ubuntu-24.04-arm",
        "appimage",
        f"reborn_{version}_*.AppImage",
        "Linux arm64 AppImage",
    )
    verify_appimage(appimage_arm64, arch="arm64", check_squashfs=check_squashfs)

    deb_arm64 = find_single_bundle_file(
        artifacts_dir / "desktop-ubuntu-24.04-arm",
        "deb",
        f"reborn_{version}_*.deb",
        "Linux arm64 DEB",
    )
    verify_deb(deb_arm64)

    nsis_win = find_single_bundle_file(
        artifacts_dir / "desktop-windows-latest",
        "nsis",
        f"reborn_{version}_*-setup.exe",
        "Windows x64 NSIS installer",
    )
    verify_pe_header(nsis_win, "Windows x64 NSIS installer")

    # 3. Validate required macOS release assets (built by scripts/build-macos.sh).
    macos_dir = artifacts_dir / "macos-release"
    macos_cli_arm64 = macos_dir / f"reborn-cli_{version}_macos-arm64.tar.gz"
    macos_cli_x64 = macos_dir / f"reborn-cli_{version}_macos-x64.tar.gz"
    macos_dmg_arm64 = macos_dir / f"reborn-desktop_{version}_macos-arm64.dmg"
    macos_dmg_x64 = macos_dir / f"reborn-desktop_{version}_macos-x64.dmg"

    macos_assets = (macos_cli_arm64, macos_cli_x64, macos_dmg_arm64, macos_dmg_x64)
    sums_path = macos_dir / "SHA256SUMS-macos.txt"
    require_non_empty_file(sums_path, "macOS SHA-256 checksums")
    expected_names = {asset.name for asset in macos_assets}
    checksums: dict[str, str] = {}
    for line in sums_path.read_text(encoding="utf-8").splitlines():
        match = re.fullmatch(r"([0-9a-fA-F]{64})[ \t]+[* ]?([^/\\\s]+)", line)
        if not match:
            raise ReleaseError(f"invalid macOS checksum line: {line!r}")
        digest, name = match.groups()
        if name not in expected_names:
            raise ReleaseError(f"unexpected macOS checksum path: {name!r}")
        if name in checksums:
            raise ReleaseError(f"duplicate macOS checksum entry: {name!r}")
        checksums[name] = digest.lower()
    if set(checksums) != expected_names:
        raise ReleaseError("macOS checksums must contain exactly the four required assets")
    for asset in macos_assets:
        require_non_empty_file(asset, f"macOS asset {asset.name}")
        if sha256_file(asset) != checksums[asset.name]:
            raise ReleaseError(f"macOS SHA-256 mismatch: {asset.name}")

    verify_macos_tarball(macos_cli_arm64)
    verify_macos_tarball(macos_cli_x64)

    # 4. Validate signing secret configuration before writing release files.
    signing_key = os.environ.get("REBORN_SIGNING_KEY", "").strip()
    update_pubkey = os.environ.get("REBORN_UPDATE_PUBKEY", "").strip()
    if update_pubkey and not signing_key:
        raise ReleaseError(
            "REBORN_UPDATE_PUBKEY is configured but REBORN_SIGNING_KEY is missing; "
            "refusing to assemble an unsigned manifest for binaries configured to enforce Ed25519 signatures"
        )
    if update_pubkey and not HEX_64_RE.match(update_pubkey):
        raise ReleaseError(
            "REBORN_UPDATE_PUBKEY is set but is not a valid 64-character hex Ed25519 public key"
        )

    # 5. Prepare clean output directory.
    if output_dir.exists():
        shutil.rmtree(output_dir)
    output_dir.mkdir(parents=True, exist_ok=True)

    # 6. Assemble the 12 versioned release assets (zero duplicate aliases or loose binaries).
    cli_linux_x64_name = f"reborn-cli_{version}_linux-x64.tar.gz"
    cli_linux_arm64_name = f"reborn-cli_{version}_linux-arm64.tar.gz"
    cli_win_x64_name = f"reborn-cli_{version}_windows-x64.zip"
    cli_macos_arm64_name = f"reborn-cli_{version}_macos-arm64.tar.gz"
    cli_macos_x64_name = f"reborn-cli_{version}_macos-x64.tar.gz"

    desktop_linux_x64_appimage = f"reborn-desktop_{version}_linux-x64.AppImage"
    desktop_linux_x64_deb = f"reborn-desktop_{version}_linux-x64.deb"
    desktop_linux_arm64_appimage = f"reborn-desktop_{version}_linux-arm64.AppImage"
    desktop_linux_arm64_deb = f"reborn-desktop_{version}_linux-arm64.deb"
    desktop_macos_arm64_dmg = f"reborn-desktop_{version}_macos-arm64.dmg"
    desktop_macos_x64_dmg = f"reborn-desktop_{version}_macos-x64.dmg"
    desktop_win_x64_nsis = f"reborn-desktop_{version}_windows-x64-setup.exe"

    create_cli_tar_gz(output_dir / cli_linux_x64_name, cli_x64)
    create_cli_tar_gz(output_dir / cli_linux_arm64_name, cli_arm64)
    create_cli_zip(output_dir / cli_win_x64_name, cli_win)
    shutil.copy2(macos_cli_arm64, output_dir / cli_macos_arm64_name)
    shutil.copy2(macos_cli_x64, output_dir / cli_macos_x64_name)

    shutil.copy2(appimage_x64, output_dir / desktop_linux_x64_appimage)
    shutil.copy2(deb_x64, output_dir / desktop_linux_x64_deb)
    shutil.copy2(appimage_arm64, output_dir / desktop_linux_arm64_appimage)
    shutil.copy2(deb_arm64, output_dir / desktop_linux_arm64_deb)
    shutil.copy2(macos_dmg_arm64, output_dir / desktop_macos_arm64_dmg)
    shutil.copy2(macos_dmg_x64, output_dir / desktop_macos_x64_dmg)
    shutil.copy2(nsis_win, output_dir / desktop_win_x64_nsis)

    # 7. Build latest.json pointing directly at the versioned release assets.
    #    - `targets`: direct executable/installer files (Desktop AppImage & NSIS;
    #      compatible with every updater since v0.1.15).
    #    - `archives`: `.tar.gz`/`.zip` CLI bundles (consumed
    #      by v0.1.18+ updaters; ignored by older updaters so they never
    #      overwrite a binary with an archive).
    base_url = f"https://github.com/{github_repo}/releases/download/{release_tag}"
    targets: dict[str, dict[str, str]] = {}
    archives: dict[str, dict[str, str]] = {}

    if not signing_key:
        print(
            "warning: REBORN_SIGNING_KEY is not configured; latest.json will contain SHA-256 hashes without Ed25519 signatures",
            file=sys.stderr,
        )

    sha_cache: dict[str, str] = {}

    def asset_sha(asset_name: str) -> str:
        if asset_name not in sha_cache:
            sha_cache[asset_name] = sha256_file(output_dir / asset_name)
        return sha_cache[asset_name]

    direct_specs: list[tuple[str, str]] = [
        ("linux-x86_64-appimage", desktop_linux_x64_appimage),
        ("linux-aarch64-appimage", desktop_linux_arm64_appimage),
        ("windows-x86_64-nsis", desktop_win_x64_nsis),
    ]
    for target_key, asset_name in direct_specs:
        digest = asset_sha(asset_name)
        entry: dict[str, str] = {
            "url": f"{base_url}/{asset_name}",
            "sha256": digest,
        }
        if signing_key:
            entry["signature"] = sign_target(
                cli_x64, target_key, version, digest, signing_key
            )
        targets[target_key] = entry

    archive_specs: list[tuple[str, str, str]] = [
        ("linux-x86_64-cli", cli_linux_x64_name, "reborn"),
        ("linux-aarch64-cli", cli_linux_arm64_name, "reborn"),
        ("windows-x86_64-cli", cli_win_x64_name, "reborn.exe"),
        ("macos-aarch64-cli", cli_macos_arm64_name, "reborn"),
        ("macos-x86_64-cli", cli_macos_x64_name, "reborn"),
    ]
    for target_key, asset_name, member in archive_specs:
        digest = asset_sha(asset_name)
        entry = {
            "url": f"{base_url}/{asset_name}",
            "sha256": digest,
            "member": member,
        }
        if signing_key:
            entry["signature"] = sign_target(
                cli_x64, target_key, version, digest, signing_key, member=member
            )
        archives[target_key] = entry

    # 8. Write latest.json.
    manifest = {
        "version": version,
        "pub_date": pub_date
        or dt.datetime.now(dt.timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ"),
        "release_url": f"https://github.com/{github_repo}/releases/tag/{release_tag}",
        "targets": targets,
        "archives": archives,
    }
    (output_dir / "latest.json").write_text(
        json.dumps(manifest, indent=2) + "\n", encoding="utf-8"
    )

    # 9. Write SHA256SUMS.txt covering every file in the release except SHA256SUMS.txt itself.
    sum_files = sorted(
        p.name for p in output_dir.iterdir() if p.is_file() and p.name != "SHA256SUMS.txt"
    )
    sums_lines = [f"{sha256_file(output_dir / name)}  {name}\n" for name in sum_files]
    (output_dir / "SHA256SUMS.txt").write_text("".join(sums_lines), encoding="utf-8")

    # 10. Final completeness assertion: exact set of 14 release files.
    expected_files = {
        "latest.json",
        "SHA256SUMS.txt",
        cli_linux_arm64_name,
        cli_linux_x64_name,
        cli_macos_arm64_name,
        cli_macos_x64_name,
        cli_win_x64_name,
        desktop_linux_arm64_appimage,
        desktop_linux_arm64_deb,
        desktop_linux_x64_appimage,
        desktop_linux_x64_deb,
        desktop_macos_arm64_dmg,
        desktop_macos_x64_dmg,
        desktop_win_x64_nsis,
    }
    actual_files = {p.name for p in output_dir.iterdir() if p.is_file()}
    if actual_files != expected_files:
        missing = sorted(expected_files - actual_files)
        extra = sorted(actual_files - expected_files)
        raise ReleaseError(
            f"release output mismatch: missing={missing}, extra={extra}"
        )

    return manifest


def build_parser() -> argparse.ArgumentParser:
    default_repo = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description="Assemble and verify reborn release assets.")
    sub = parser.add_subparsers(dest="command", required=True)

    p_verify = sub.add_parser(
        "verify-appimage", help="Verify a Linux AppImage via ELF header + unsquashfs."
    )
    p_verify.add_argument("path", type=Path)
    p_verify.add_argument("--arch", choices=("x64", "arm64"), required=True)

    p_stage = sub.add_parser(
        "stage-desktop", help="Verify and stage desktop installers from a Tauri bundle dir."
    )
    p_stage.add_argument("--repo-root", type=Path, default=default_repo)
    p_stage.add_argument("--bundle-dir", type=Path, required=True)
    p_stage.add_argument(
        "--platform", choices=("linux-x64", "linux-arm64", "windows-x64"), required=True
    )
    p_stage.add_argument("--output-dir", type=Path, required=True)

    p_asm = sub.add_parser(
        "assemble", help="Verify all platform artifacts and assemble the complete release bundle."
    )
    p_asm.add_argument("--repo-root", type=Path, default=default_repo)
    p_asm.add_argument("--artifacts-dir", type=Path, required=True)
    p_asm.add_argument("--output-dir", type=Path, required=True)
    p_asm.add_argument("--github-repo", required=True)
    p_asm.add_argument("--github-ref", default=None)
    p_asm.add_argument("--github-ref-name", default=None)

    return parser


def main(argv: list[str] | None = None) -> int:
    args = build_parser().parse_args(argv)
    try:
        if args.command == "verify-appimage":
            verify_appimage(args.path, arch=args.arch, check_squashfs=True)
            print(f"OK: verified {args.arch} AppImage {args.path}")
            return 0
        if args.command == "stage-desktop":
            staged = stage_desktop(
                repo_root=args.repo_root,
                bundle_dir=args.bundle_dir,
                platform=args.platform,
                output_dir=args.output_dir,
            )
            for p in staged:
                print(f"Staged: {p}")
            return 0
        if args.command == "assemble":
            manifest = assemble_release(
                repo_root=args.repo_root,
                artifacts_dir=args.artifacts_dir,
                output_dir=args.output_dir,
                github_repo=args.github_repo,
                github_ref=args.github_ref,
                github_ref_name=args.github_ref_name,
                check_squashfs=True,
            )
            signed = all("signature" in t for t in manifest["targets"].values()) and all(
                "signature" in a for a in manifest["archives"].values()
            )
            print(
                f"OK: assembled release {manifest['version']} "
                f"(14 files, 3 direct + 5 archive updater targets, ed25519_signed={signed})"
            )
            return 0
        raise ReleaseError(f"unknown command: {args.command}")
    except ReleaseError as exc:
        print(f"error: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
