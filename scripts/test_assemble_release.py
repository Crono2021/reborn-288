#!/usr/bin/env python3
"""Synthetic fixture tests for scripts/assemble-release.py."""

from __future__ import annotations

import gzip
import hashlib
import importlib.util
import io
import json
import os
import shutil
import stat
import struct
import subprocess
import tarfile
import tempfile
import unittest
import zipfile
from pathlib import Path
from unittest import mock

SCRIPT_PATH = Path(__file__).resolve().parent / "assemble-release.py"
SPEC = importlib.util.spec_from_file_location("assemble_release", SCRIPT_PATH)
assert SPEC and SPEC.loader
AR = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(AR)


def make_elf64_stub(e_machine: int, payload: bytes = b"") -> bytes:
    """Build a minimal valid 64-byte little-endian ELF64 header with section-table end at offset 64."""
    # e_ident (16 bytes): magic, class=2 (64-bit), data=1 (LE), version=1, rest 0
    e_ident = b"\x7fELF\x02\x01\x01" + b"\x00" * 9
    # Header fields after e_ident:
    # e_type(H), e_machine(H), e_version(I), e_entry(Q), e_phoff(Q), e_shoff(Q),
    # e_flags(I), e_ehsize(H), e_phentsize(H), e_phnum(H), e_shentsize(H), e_shnum(H), e_shstrndx(H)
    e_shoff = 64
    e_shentsize = 64
    e_shnum = 0  # end of ELF = 64 + 0 = 64 -> payload starts right at offset 64
    rest = struct.pack(
        "<HHIQQQIHHHHHH",
        2,  # ET_EXEC
        e_machine,
        1,  # EV_CURRENT
        0,
        0,
        e_shoff,
        0,
        64,
        0,
        0,
        e_shentsize,
        e_shnum,
        0,
    )
    hdr = e_ident + rest
    assert len(hdr) == 64
    return hdr + payload


def make_squashfs_appimage(
    dst: Path,
    e_machine: int,
    files: dict[str, bytes],
) -> None:
    """Create a real Type 2 AppImage (ELF64 header + real SquashFS) using mksquashfs."""
    mksquashfs = shutil.which("mksquashfs")
    if not mksquashfs:
        raise RuntimeError("mksquashfs not found in PATH")
    with tempfile.TemporaryDirectory() as tmp:
        root = Path(tmp) / "root"
        root.mkdir()
        for rel, content in files.items():
            p = root / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(content)
        sqfs = Path(tmp) / "image.sqfs"
        proc = subprocess.run(
            [mksquashfs, str(root), str(sqfs), "-noappend", "-quiet"],
            capture_output=True,
            text=True,
            check=False,
        )
        if proc.returncode != 0:
            raise RuntimeError(f"mksquashfs failed: {proc.stderr}")
        dst.parent.mkdir(parents=True, exist_ok=True)
        dst.write_bytes(make_elf64_stub(e_machine, sqfs.read_bytes()))


def make_deb_stub(dst: Path, version: str = "0.1.16", arch: str = "amd64") -> None:
    """Create a real .deb using dpkg-deb if available, else a minimal ar archive stub."""
    dst.parent.mkdir(parents=True, exist_ok=True)
    dpkg_deb = shutil.which("dpkg-deb")
    if dpkg_deb:
        with tempfile.TemporaryDirectory() as tmp:
            pkg = Path(tmp) / "pkg"
            (pkg / "DEBIAN").mkdir(parents=True)
            (pkg / "DEBIAN/control").write_text(
                f"Package: reborn\nVersion: {version}\nArchitecture: {arch}\nMaintainer: test <test@example.com>\nDescription: test\n",
                encoding="utf-8",
            )
            (pkg / "usr/bin").mkdir(parents=True)
            (pkg / "usr/bin/reborn-desktop").write_bytes(b"desktop-bin")
            (pkg / "usr/lib/reborn/mediainfo").mkdir(parents=True)
            (pkg / "usr/lib/reborn/mediainfo/libmediainfo.so.0").write_bytes(b"mediainfo")
            proc = subprocess.run(
                [dpkg_deb, "--build", str(pkg), str(dst)],
                capture_output=True,
                text=True,
                check=False,
            )
            if proc.returncode != 0:
                raise RuntimeError(f"dpkg-deb --build failed: {proc.stderr}")
    else:
        dst.write_bytes(b"!<arch>\nfake-deb-content")


def make_macos_tarball(dst: Path, extra_entries: dict[str, bytes] | None = None) -> None:
    dst.parent.mkdir(parents=True, exist_ok=True)
    entries: dict[str, bytes] = {
        "reborn": b"macho-reborn",
    }
    if extra_entries:
        entries.update(extra_entries)
    buf = io.BytesIO()
    with tarfile.open(fileobj=buf, mode="w:gz") as tf:
        for name, data in entries.items():
            info = tarfile.TarInfo(name=name)
            info.size = len(data)
            info.mode = 0o755
            tf.addfile(info, io.BytesIO(data))
    dst.write_bytes(buf.getvalue())


VALID_APPIMAGE_FILES = {
    "usr/bin/reborn-desktop": b"reborn-desktop-binary",
    "usr/lib/reborn/mediainfo/libmediainfo.so.0": b"libmediainfo-binary",
    "apprun-hooks/linuxdeploy-plugin-gtk.sh": b"#!/bin/sh\n",
}

BOGUS_LINUXDEPLOY_APPIMAGE_FILES = {
    "usr/bin/linuxdeploy": b"linuxdeploy-binary",
    "plugins/linuxdeploy-plugin-appimage": b"plugin",
}


class AssembleReleaseTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmpdir = tempfile.TemporaryDirectory()
        self.root = Path(self.tmpdir.name)
        self.repo = self.root / "repo"
        self.artifacts = self.root / "artifacts"
        self.out = self.root / "release"
        self.version = "0.1.16"
        self._write_repo_manifests(self.version, self.version, self.version)
        self._populate_complete_artifacts()

    def tearDown(self) -> None:
        self.tmpdir.cleanup()

    def _write_repo_manifests(
        self, root_ver: str, tauri_cargo_ver: str, tauri_conf_ver: str
    ) -> None:
        (self.repo / "apps/desktop/src-tauri").mkdir(parents=True, exist_ok=True)
        (self.repo / "Cargo.toml").write_text(
            f'[workspace]\nmembers = []\n\n[workspace.package]\nversion = "{root_ver}"\n',
            encoding="utf-8",
        )
        (self.repo / "apps/desktop/src-tauri/Cargo.toml").write_text(
            f'[package]\nname = "reborn-desktop"\nversion = "{tauri_cargo_ver}"\n',
            encoding="utf-8",
        )
        (self.repo / "apps/desktop/src-tauri/tauri.conf.json").write_text(
            json.dumps({"productName": "reborn", "version": tauri_conf_ver}),
            encoding="utf-8",
        )

    def _populate_complete_artifacts(self) -> None:
        v = self.version
        # CLI binaries (the coordinator ships from Reborn288/reborn-coordinator)
        for rel, content in (
            ("reborn-x86_64-unknown-linux-gnu/reborn", make_elf64_stub(AR.EM_X86_64, b"cli-x64")),
            (
                "reborn-aarch64-unknown-linux-gnu/reborn",
                make_elf64_stub(AR.EM_AARCH64, b"cli-arm64"),
            ),
            ("reborn-x86_64-pc-windows-msvc/reborn.exe", b"MZwin-cli"),
        ):
            p = self.artifacts / rel
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(content)

        # Desktop Linux x64 + arm64 + Windows x64
        make_squashfs_appimage(
            self.artifacts / f"desktop-ubuntu-22.04/appimage/reborn_{v}_amd64.AppImage",
            AR.EM_X86_64,
            VALID_APPIMAGE_FILES,
        )
        make_deb_stub(
            self.artifacts / f"desktop-ubuntu-22.04/deb/reborn_{v}_amd64.deb",
            version=v,
            arch="amd64",
        )
        make_squashfs_appimage(
            self.artifacts
            / f"desktop-ubuntu-24.04-arm/appimage/reborn_{v}_aarch64.AppImage",
            AR.EM_AARCH64,
            VALID_APPIMAGE_FILES,
        )
        make_deb_stub(
            self.artifacts / f"desktop-ubuntu-24.04-arm/deb/reborn_{v}_arm64.deb",
            version=v,
            arch="arm64",
        )
        win_nsis = self.artifacts / f"desktop-windows-latest/nsis/reborn_{v}_x64-setup.exe"
        win_nsis.parent.mkdir(parents=True, exist_ok=True)
        win_nsis.write_bytes(b"MZnsis-installer-payload")

        # macOS release assets
        make_macos_tarball(
            self.artifacts / f"macos-release/reborn-cli_{v}_macos-arm64.tar.gz"
        )
        make_macos_tarball(
            self.artifacts / f"macos-release/reborn-cli_{v}_macos-x64.tar.gz"
        )
        for dmg in (
            f"macos-release/reborn-desktop_{v}_macos-arm64.dmg",
            f"macos-release/reborn-desktop_{v}_macos-x64.dmg",
        ):
            p = self.artifacts / dmg
            p.parent.mkdir(parents=True, exist_ok=True)
            p.write_bytes(b"koly-dmg-payload")
        macos_dir = self.artifacts / "macos-release"
        names = [
            f"reborn-cli_{v}_macos-arm64.tar.gz",
            f"reborn-cli_{v}_macos-x64.tar.gz",
            f"reborn-desktop_{v}_macos-arm64.dmg",
            f"reborn-desktop_{v}_macos-x64.dmg",
        ]
        (macos_dir / "SHA256SUMS-macos.txt").write_text(
            "".join(f"{AR.sha256_file(macos_dir / name)}  {name}\n" for name in names),
            encoding="utf-8",
        )

    def _run_assemble_with_fake_cli(
        self,
        *,
        github_ref: str = "refs/tags/v0.1.16",
        github_ref_name: str = "v0.1.16",
        cli_version_output: str | None = None,
        env_overrides: dict[str, str] | None = None,
    ) -> dict:
        cli_ver = cli_version_output or f"reborn {self.version}"
        real_run = subprocess.run

        def fake_run(cmd, *args, **kwargs):
            if str(cmd[0]).endswith("/reborn"):
                if cmd[1:] == ["--version"]:
                    return subprocess.CompletedProcess(cmd, 0, stdout=f"{cli_ver}\n", stderr="")
                if len(cmd) >= 3 and cmd[1:3] == ["update", "sign"]:
                    env = kwargs.get("env") or {}
                    key = env.get("REBORN_SIGNING_KEY", "")
                    if not key:
                        return subprocess.CompletedProcess(cmd, 1, stdout="", stderr="missing key")
                    # Ensure signing key was never passed on CLI argv
                    self.assertNotIn(key, cmd)
                    digest = hashlib.sha512(
                        ("|".join(cmd[3:]) + "|" + key).encode()
                    ).hexdigest()
                    return subprocess.CompletedProcess(cmd, 0, stdout=f"{digest}\n", stderr="")
            return real_run(cmd, *args, **kwargs)

        clean_env = {
            k: v
            for k, v in os.environ.items()
            if k not in ("REBORN_SIGNING_KEY", "REBORN_UPDATE_PUBKEY")
        }
        if env_overrides:
            clean_env.update(env_overrides)

        with mock.patch.dict(os.environ, clean_env, clear=True):
            with mock.patch.object(AR.subprocess, "run", side_effect=fake_run):
                return AR.assemble_release(
                    repo_root=self.repo,
                    artifacts_dir=self.artifacts,
                    output_dir=self.out,
                    github_repo="Reborn288/reborn",
                    github_ref=github_ref,
                    github_ref_name=github_ref_name,
                    check_squashfs=True,
                    pub_date="2026-12-05T12:00:00Z",
                )

    def test_complete_tagged_release_unsigned(self) -> None:
        manifest = self._run_assemble_with_fake_cli()
        self.assertEqual(manifest["version"], "0.1.16")
        self.assertEqual(
            manifest["release_url"],
            "https://github.com/Reborn288/reborn/releases/tag/v0.1.16",
        )
        expected_targets = {
            "linux-x86_64-appimage",
            "linux-aarch64-appimage",
            "windows-x86_64-nsis",
        }
        expected_archives = {
            "linux-x86_64-cli",
            "linux-aarch64-cli",
            "windows-x86_64-cli",
            "macos-aarch64-cli",
            "macos-x86_64-cli",
        }
        self.assertEqual(set(manifest["targets"].keys()), expected_targets)
        self.assertEqual(set(manifest["archives"].keys()), expected_archives)
        for target in manifest["targets"].values():
            self.assertNotIn("signature", target)
            self.assertTrue(target["url"].startswith("https://github.com/Reborn288/reborn/releases/download/v0.1.16/"))
        for key, arch in manifest["archives"].items():
            self.assertNotIn("signature", arch)
            self.assertTrue(arch["url"].startswith("https://github.com/Reborn288/reborn/releases/download/v0.1.16/"))
            self.assertIn("member", arch)
            self.assertTrue(key.endswith("-cli"), key)
            self.assertIn(arch["member"], ("reborn", "reborn.exe"))

        files = {p.name for p in self.out.iterdir()}
        self.assertEqual(len(files), 14)

        # Direct Desktop targets point straight to the versioned release assets (no duplicate aliases).
        self.assertTrue(
            manifest["targets"]["linux-x86_64-appimage"]["url"].endswith(
                "/reborn-desktop_0.1.16_linux-x64.AppImage"
            )
        )
        self.assertTrue(
            manifest["targets"]["linux-aarch64-appimage"]["url"].endswith(
                "/reborn-desktop_0.1.16_linux-arm64.AppImage"
            )
        )
        self.assertTrue(
            manifest["targets"]["windows-x86_64-nsis"]["url"].endswith(
                "/reborn-desktop_0.1.16_windows-x64-setup.exe"
            )
        )

        # Verify archives contain the exact expected binaries
        for name in (
            "reborn-cli_0.1.16_linux-x64.tar.gz",
            "reborn-cli_0.1.16_linux-arm64.tar.gz",
            "reborn-cli_0.1.16_macos-arm64.tar.gz",
            "reborn-cli_0.1.16_macos-x64.tar.gz",
        ):
            with tarfile.open(self.out / name, "r:gz") as tf:
                self.assertEqual(sorted(tf.getnames()), ["reborn"])
        with zipfile.ZipFile(self.out / "reborn-cli_0.1.16_windows-x64.zip") as zf:
            self.assertEqual(sorted(zf.namelist()), ["reborn.exe"])

        # Verify SHA256SUMS.txt covers all 13 other files with accurate hashes
        sum_lines = (self.out / "SHA256SUMS.txt").read_text(encoding="utf-8").splitlines()
        self.assertEqual(len(sum_lines), 13)
        for line in sum_lines:
            digest, fname = line.split("  ", 1)
            self.assertEqual(digest, AR.sha256_file(self.out / fname))

    def test_manual_dispatch_on_main_uses_compiled_version_not_branch(self) -> None:
        manifest = self._run_assemble_with_fake_cli(
            github_ref="refs/heads/main",
            github_ref_name="main",
        )
        self.assertEqual(manifest["version"], "0.1.16")
        self.assertEqual(
            manifest["release_url"],
            "https://github.com/Reborn288/reborn/releases/tag/v0.1.16",
        )
        self.assertTrue(
            manifest["archives"]["linux-x86_64-cli"]["url"].endswith(
                "/releases/download/v0.1.16/reborn-cli_0.1.16_linux-x64.tar.gz"
            )
        )

    def test_signed_release_emits_ed25519_signatures(self) -> None:
        manifest = self._run_assemble_with_fake_cli(
            env_overrides={
                "REBORN_SIGNING_KEY": "deadbeef" * 12,
                "REBORN_UPDATE_PUBKEY": "ab" * 32,
            }
        )
        for target in manifest["targets"].values():
            self.assertIn("signature", target)
            self.assertRegex(target["signature"], r"^[0-9a-f]{128}$")
        for arch in manifest["archives"].values():
            self.assertIn("signature", arch)
            self.assertRegex(arch["signature"], r"^[0-9a-f]{128}$")
        # Archive signatures bind the target key, so each archive has its own.
        signatures = [a["signature"] for a in manifest["archives"].values()]
        self.assertEqual(len(set(signatures)), len(signatures))

    def test_pubkey_without_signing_key_fails(self) -> None:
        with self.assertRaisesRegex(AR.ReleaseError, "REBORN_SIGNING_KEY is missing"):
            self._run_assemble_with_fake_cli(
                env_overrides={"REBORN_UPDATE_PUBKEY": "ab" * 32}
            )

    def test_competing_linuxdeploy_appimage_is_ignored_and_reborn_selected(self) -> None:
        # Place competing linuxdeploy*.AppImage files right beside reborn_*.AppImage
        appimage_dir = self.artifacts / "desktop-ubuntu-22.04/appimage"
        make_squashfs_appimage(
            appimage_dir / "linuxdeploy-x86_64.AppImage",
            AR.EM_X86_64,
            BOGUS_LINUXDEPLOY_APPIMAGE_FILES,
        )
        make_squashfs_appimage(
            appimage_dir / "linuxdeploy-plugin-appimage-x86_64.AppImage",
            AR.EM_X86_64,
            BOGUS_LINUXDEPLOY_APPIMAGE_FILES,
        )
        manifest = self._run_assemble_with_fake_cli()
        expected_sha = AR.sha256_file(appimage_dir / "reborn_0.1.16_amd64.AppImage")
        self.assertEqual(
            manifest["targets"]["linux-x86_64-appimage"]["sha256"], expected_sha
        )

        # stage-desktop must also ignore linuxdeploy and stage only reborn
        staged_dir = self.root / "staged"
        staged = AR.stage_desktop(
            repo_root=self.repo,
            bundle_dir=self.artifacts / "desktop-ubuntu-22.04",
            platform="linux-x64",
            output_dir=staged_dir,
        )
        self.assertEqual(
            sorted(p.name for p in staged),
            ["reborn_0.1.16_amd64.AppImage", "reborn_0.1.16_amd64.deb"],
        )

    def test_only_linuxdeploy_appimage_fails(self) -> None:
        appimage_dir = self.artifacts / "desktop-ubuntu-22.04/appimage"
        (appimage_dir / "reborn_0.1.16_amd64.AppImage").unlink()
        make_squashfs_appimage(
            appimage_dir / "linuxdeploy-x86_64.AppImage",
            AR.EM_X86_64,
            BOGUS_LINUXDEPLOY_APPIMAGE_FILES,
        )
        with self.assertRaisesRegex(AR.ReleaseError, "missing Linux x64 AppImage"):
            self._run_assemble_with_fake_cli()

    def test_ambiguous_duplicate_reborn_appimage_fails(self) -> None:
        appimage_dir = self.artifacts / "desktop-ubuntu-22.04/appimage"
        shutil.copy2(
            appimage_dir / "reborn_0.1.16_amd64.AppImage",
            appimage_dir / "reborn_0.1.16_x86_64.AppImage",
        )
        with self.assertRaisesRegex(AR.ReleaseError, "ambiguous Linux x64 AppImage"):
            self._run_assemble_with_fake_cli()

    def test_linuxdeploy_disguised_as_reborn_appimage_fails_squashfs_check(self) -> None:
        appimage_path = (
            self.artifacts / "desktop-ubuntu-22.04/appimage/reborn_0.1.16_amd64.AppImage"
        )
        make_squashfs_appimage(
            appimage_path, AR.EM_X86_64, BOGUS_LINUXDEPLOY_APPIMAGE_FILES
        )
        with self.assertRaisesRegex(AR.ReleaseError, "linuxdeploy"):
            self._run_assemble_with_fake_cli()

    def test_appimage_missing_mediainfo_fails_squashfs_check(self) -> None:
        appimage_path = (
            self.artifacts / "desktop-ubuntu-22.04/appimage/reborn_0.1.16_amd64.AppImage"
        )
        make_squashfs_appimage(
            appimage_path,
            AR.EM_X86_64,
            {"usr/bin/reborn-desktop": b"reborn-desktop-binary"},
        )
        with self.assertRaisesRegex(AR.ReleaseError, "libmediainfo.so.0"):
            self._run_assemble_with_fake_cli()

    def test_appimage_wrong_elf_architecture_fails(self) -> None:
        arm_path = (
            self.artifacts
            / "desktop-ubuntu-24.04-arm/appimage/reborn_0.1.16_aarch64.AppImage"
        )
        make_squashfs_appimage(arm_path, AR.EM_X86_64, VALID_APPIMAGE_FILES)
        with self.assertRaisesRegex(AR.ReleaseError, "unexpected ELF machine"):
            self._run_assemble_with_fake_cli()

    def test_missing_any_required_artifact_fails(self) -> None:
        v = self.version
        required_paths = [
            "reborn-x86_64-unknown-linux-gnu/reborn",
            "reborn-aarch64-unknown-linux-gnu/reborn",
            "reborn-x86_64-pc-windows-msvc/reborn.exe",
            f"desktop-ubuntu-22.04/appimage/reborn_{v}_amd64.AppImage",
            f"desktop-ubuntu-22.04/deb/reborn_{v}_amd64.deb",
            f"desktop-ubuntu-24.04-arm/appimage/reborn_{v}_aarch64.AppImage",
            f"desktop-ubuntu-24.04-arm/deb/reborn_{v}_arm64.deb",
            f"desktop-windows-latest/nsis/reborn_{v}_x64-setup.exe",
            f"macos-release/reborn-cli_{v}_macos-arm64.tar.gz",
            f"macos-release/reborn-cli_{v}_macos-x64.tar.gz",
            f"macos-release/reborn-desktop_{v}_macos-arm64.dmg",
            f"macos-release/reborn-desktop_{v}_macos-x64.dmg",
        ]
        for rel in required_paths:
            with self.subTest(missing=rel):
                target = self.artifacts / rel
                backup = target.read_bytes()
                target.unlink()
                try:
                    with self.assertRaises(AR.ReleaseError):
                        self._run_assemble_with_fake_cli()
                finally:
                    target.write_bytes(backup)

    def test_tag_mismatch_fails(self) -> None:
        with self.assertRaisesRegex(AR.ReleaseError, "does not match compiled version"):
            self._run_assemble_with_fake_cli(
                github_ref="refs/tags/v0.1.15", github_ref_name="v0.1.15"
            )

    def test_repo_manifest_version_mismatch_fails(self) -> None:
        self._write_repo_manifests("0.1.16", "0.1.16", "0.1.15")
        with self.assertRaisesRegex(AR.ReleaseError, "version mismatch across repo manifests"):
            self._run_assemble_with_fake_cli()

    def test_compiled_binary_version_mismatch_fails(self) -> None:
        with self.assertRaisesRegex(AR.ReleaseError, "compiled binary version mismatch"):
            self._run_assemble_with_fake_cli(cli_version_output="reborn 0.1.15")

    def test_macos_tarball_with_appledouble_metadata_fails(self) -> None:
        make_macos_tarball(
            self.artifacts / "macos-release/reborn-cli_0.1.16_macos-arm64.tar.gz",
            extra_entries={"._reborn": b"appledouble"},
        )
        sums = self.artifacts / "macos-release/SHA256SUMS-macos.txt"
        lines = sums.read_text(encoding="utf-8").splitlines()
        asset = self.artifacts / "macos-release/reborn-cli_0.1.16_macos-arm64.tar.gz"
        lines[0] = f"{AR.sha256_file(asset)}  {asset.name}"
        sums.write_text("\n".join(lines) + "\n", encoding="utf-8")
        with self.assertRaisesRegex(AR.ReleaseError, "AppleDouble"):
            self._run_assemble_with_fake_cli()

    def test_macos_checksum_mismatch_fails(self) -> None:
        asset = self.artifacts / "macos-release/reborn-desktop_0.1.16_macos-arm64.dmg"
        asset.write_bytes(b"changed")
        with self.assertRaisesRegex(AR.ReleaseError, "SHA-256 mismatch"):
            self._run_assemble_with_fake_cli()

    def test_macos_checksum_manifest_must_be_complete_and_well_formed(self) -> None:
        sums = self.artifacts / "macos-release/SHA256SUMS-macos.txt"
        valid = sums.read_text(encoding="utf-8")
        first = valid.splitlines(keepends=True)[0]
        for problem, malformed in (
            ("missing files", first),
            ("invalid format", "not-a-checksum\n"),
            ("duplicate entry", valid + first),
            ("unexpected path", valid.replace("reborn-cli_", "../reborn-cli_", 1)),
        ):
            with self.subTest(problem=problem):
                sums.write_text(malformed, encoding="utf-8")
                with self.assertRaises(AR.ReleaseError):
                    self._run_assemble_with_fake_cli()

    def test_real_cli_helper_subprocess_version_and_sign(self) -> None:
        helper = self.root / "fake-reborn"
        helper.write_text(
            "#!/usr/bin/env python3\n"
            "import os, sys\n"
            "if sys.argv[1:] == ['--version']:\n"
            "    print('reborn 0.1.16')\n"
            "elif sys.argv[1:3] == ['update', 'sign']:\n"
            "    assert os.environ.get('REBORN_SIGNING_KEY') == 'secret-key'\n"
            "    print('a' * 128)\n"
            "else:\n"
            "    sys.exit(2)\n",
            encoding="utf-8",
        )
        os.chmod(helper, 0o755)
        AR.verify_compiled_reborn_version(helper, "0.1.16")
        sig = AR.sign_target(helper, "linux-x86_64-cli", "0.1.16", "b" * 64, "secret-key")
        self.assertEqual(sig, "a" * 128)
        arch_sig = AR.sign_target(
            helper, "linux-x86_64-cli", "0.1.16", "b" * 64, "secret-key", member="reborn"
        )
        self.assertEqual(arch_sig, "a" * 128)


if __name__ == "__main__":
    unittest.main()
