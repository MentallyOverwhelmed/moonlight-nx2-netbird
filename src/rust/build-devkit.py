#!/usr/bin/env python3

import argparse
import os
from pathlib import Path
import platform
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request
import zipfile

from build import (APP, BUILDS, SDK, SDK_PACKAGES, SDK_VERSION_FILE, digest, git, output,
                   release_error, utc_stamp, write_json)


OUNCE_REPO = "https://pkg.ouncebrew.org"
# The [ounce] signing key, as ounce-devkit's install.sh pins it.
OUNCE_KEY = "DFEAE7FA965D1E6C0D41D4D75DB9FDBFA4A4DE29"
DKP_REPO = "https://pkg.devkitpro.org/packages"
# Where the pinned packages stay once their repository moves on; {arch} is the builder's.
PACKAGE_URLS = {
    "devkitA64": DKP_REPO + "/{name}-{version}-any.pkg.tar.zst",
    "devkita64-binutils": DKP_REPO + "/linux/{arch}/{name}-{version}-{arch}.pkg.tar.zst",
    "devkita64-gcc": DKP_REPO + "/linux/{arch}/{name}-{version}-{arch}.pkg.tar.zst",
    "libounce": OUNCE_REPO + "/{name}-{version}-any.pkg.tar.zst",
    "ouncevk": OUNCE_REPO + "/{name}-{version}-any.pkg.tar.zst",
    "libkaihen": OUNCE_REPO + "/{name}-{version}-any.pkg.tar.zst",
}
OUNCE_PACKAGES = ("libounce", "ouncevk", "libkaihen")
# What an earlier devkit archive unpacked, which the packages replace.
ARCHIVE_FILES = ("libounce/*", "portlibs/switch2/*", "switch2vars.sh")
TOOLCHAIN = "nightly-2026-02-09"


def fetch(url):
    request = urllib.request.Request(url, headers={"User-Agent": "moonlight-nx2-ci"})
    with urllib.request.urlopen(request, timeout=60) as response:
        return response.read()


def add_ounce_repo(devkitpro):
    """A copy of pacman.conf with [ounce] as its only repository, so nothing syncs from devkitPro."""
    config = devkitpro / "pacman/etc/pacman.conf"
    ounce = config.with_name("ounce.conf")
    if not ounce.is_file():
        with tempfile.NamedTemporaryFile(suffix=".gpg") as key:
            key.write(fetch(f"{OUNCE_REPO}/ounce.gpg"))
            key.flush()
            subprocess.run(["dkp-pacman-key", "--add", key.name], check=True)
        subprocess.run(["dkp-pacman-key", "--lsign-key", OUNCE_KEY], check=True)
        options = config.read_text().split("\n[", 1)[0]
        ounce.write_text(f"{options}\n[ounce]\nServer = {OUNCE_REPO}\n")
    return ounce


def repo_versions(ounce):
    lines = output("dkp-pacman", "--config", ounce, "-Sp", "--print-format", "%n %v",
                   *OUNCE_PACKAGES).splitlines()
    return {name: version for name, version in map(str.split, lines) if name in OUNCE_PACKAGES}


def installed_versions(names):
    lines = subprocess.run(["dkp-pacman", "-Q", *names], capture_output=True, text=True).stdout
    return dict(map(str.split, lines.splitlines()))


def install_toolchain(devkitpro, install):
    """devkitPro's pinned packages, unless the image already has them; only these need devkitPro."""
    toolchain = {name: version for name, version in SDK_PACKAGES.items() if name not in OUNCE_PACKAGES}
    if installed_versions(toolchain) == toolchain:
        return
    if not (devkitpro / "devkitA64/bin/aarch64-none-elf-gcc").is_file():
        raise ValueError(f"{devkitpro} has no devkitA64; use the devkitpro/devkita64 image")
    subprocess.run(["dkp-pacman", "-Sy"], check=True)
    arch = platform.machine()
    subprocess.run([*install, "-U", *(PACKAGE_URLS[name].format(name=name, version=version, arch=arch)
                                      for name, version in toolchain.items())], check=True)


def install_sdk(devkitpro, install, ounce, latest):
    """Installs the pinned SDK packages, or the newest [ounce] ones, and returns their versions."""
    install_toolchain(devkitpro, install)
    if latest:
        subprocess.run([*install, "--config", str(ounce), "-S", *OUNCE_PACKAGES], check=True)
    else:
        subprocess.run([*install, "--config", str(ounce), "-U",
                        *(PACKAGE_URLS[name].format(name=name, version=SDK_PACKAGES[name])
                          for name in OUNCE_PACKAGES)], check=True)
    installed = installed_versions(SDK_PACKAGES)
    if not latest:
        if installed != SDK_PACKAGES:
            raise ValueError(f"Installed {installed}, expected the pinned {SDK_PACKAGES}")
        (devkitpro / SDK_VERSION_FILE).write_text("".join(f"{name} {value}\n" for name, value in SDK.items()))
    return installed


def install_rust():
    if not shutil.which("rustup"):
        script = fetch("https://sh.rustup.rs")
        subprocess.run(["sh", "-s", "--", "-y", "--no-modify-path", "--profile", "minimal",
                        "--default-toolchain", "none"], input=script, check=True)
        cargo_home = Path(os.environ.get("CARGO_HOME", "~/.cargo")).expanduser()
        os.environ["PATH"] = str(cargo_home / "bin") + os.pathsep + os.environ["PATH"]
    subprocess.run(["rustup", "toolchain", "install", TOOLCHAIN, "--profile", "minimal",
                    "--component", "rust-src"], check=True)
    os.environ["RUSTUP_TOOLCHAIN"] = TOOLCHAIN


def package(directory, nro, version):
    """moonlight-nx2-VERSION.zip with the NRO and the release notes, and its .sha256."""
    notes = APP / "CHANGELOG.md"
    if not notes.read_text().startswith(f"# moonlight-nx2 {version}\n"):
        raise ValueError(f"CHANGELOG.md does not start with the notes of {version}")
    stamp = time.gmtime(int(git("log", "-1", "--format=%ct")))[:6]
    archive = directory / f"moonlight-nx2-{version}.zip"
    with zipfile.ZipFile(archive, "w") as bundle:
        for path in (nro, notes, APP / "FEATURES.md"):
            entry = zipfile.ZipInfo(path.name, stamp)
            entry.compress_type = zipfile.ZIP_DEFLATED
            entry.create_system = 3
            entry.external_attr = 0o644 << 16
            bundle.writestr(entry, path.read_bytes(), compresslevel=9)
    (directory / f"{archive.name}.sha256").write_text(f"{digest(archive)}  {archive.name}\n")
    return archive


def main():
    parser = argparse.ArgumentParser(
        description="Build the production NRO against the pinned SDK, from devkitPro's pacman")
    parser.add_argument("--latest", action="store_true",
                        help="build against the newest [ounce] packages instead of the pinned ones")
    parser.add_argument("--toolchain-only", action="store_true",
                        help="only install devkitPro's pinned packages, as the builder image does")
    parser.add_argument("--release", metavar="VERSION",
                        help="the release build, shown in hbmenu as VERSION, and its zip")
    parser.add_argument("--newer-only", action="store_true",
                        help="with --latest, build only when an [ounce] package is newer than its pin")
    parser.add_argument("--directory", type=Path,
                        help="a new absolute output directory, by default one under MOONLIGHT_BUILDS")
    parser.add_argument("--cache", type=Path, default=Path("~/.cache/dkp-pacman").expanduser(),
                        help="where downloaded packages are kept")
    parser.add_argument("--devkitpro", type=Path,
                        default=Path(os.environ.get("DEVKITPRO", "/opt/devkitpro")))
    args = parser.parse_args()
    if args.release and release_error(args.release):
        parser.error(release_error(args.release))
    if args.release and args.latest:
        parser.error("--release builds against the pinned SDK")

    args.cache.mkdir(parents=True, exist_ok=True)
    install = ["dkp-pacman", "--noconfirm", "--needed", "--cachedir", str(args.cache.resolve()),
               *(f"--overwrite={args.devkitpro / path}" for path in ARCHIVE_FILES)]
    if args.toolchain_only:
        install_toolchain(args.devkitpro, install)
        return
    ounce = add_ounce_repo(args.devkitpro)
    subprocess.run(["dkp-pacman", "--config", str(ounce), "-Sy"], check=True)
    if args.latest and args.newer_only and repo_versions(ounce) == {
            name: SDK_PACKAGES[name] for name in OUNCE_PACKAGES}:
        print("The [ounce] packages are the pinned ones; the push builds cover them")
        return
    packages = install_sdk(args.devkitpro, install, ounce, args.latest)
    install_rust()

    revision = git("rev-parse", "HEAD")
    sdk = "latest" if args.latest else SDK["ounce-sdk"]
    name = f"release-{args.release}" if args.release else f"sdk-{sdk}"
    directory = args.directory or BUILDS / f"{utc_stamp()}-{revision[:7]}-{name}"
    branch = os.environ.get("CI_COMMIT_REF_NAME") or git("branch", "--show-current") or "detached"
    what = ["--revision", revision, "--branch", branch]
    build = [sys.executable, "-B", str(APP / "src/rust/build.py")]
    rust = directory / "rust"
    nro = directory / "nro"
    directory.mkdir(parents=True, exist_ok=False)
    subprocess.run([*build, "rust", "--directory", rust, *what], check=True)
    subprocess.run([*build, "nro", "--directory", nro, "--rust-directory", rust, *what,
                    "--nacp-version", args.release or f"ci-{revision[:8]}",
                    "--devkitpro", args.devkitpro, *(["--unpinned-sdk"] if args.latest else [])],
                   check=True)

    artifact = nro / "moonlight-nx2.nro"
    result = {
        "revision": revision,
        "sdk": sdk,
        "sdk_packages": packages,
        "artifact": "nro/moonlight-nx2.nro",
        "bytes": artifact.stat().st_size,
        "sha256": digest(artifact),
        "build_info": "nro/BUILD-INFO.json",
    }
    if args.release:
        bundle = package(directory, artifact, args.release)
        result["release"] = {"version": args.release, "zip": bundle.name, "sha256": digest(bundle)}
        print(bundle)
    write_json(directory / "BUILD-RESULT.json", result)


if __name__ == "__main__":
    main()
