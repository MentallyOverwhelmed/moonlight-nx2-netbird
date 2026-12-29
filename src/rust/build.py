#!/usr/bin/env python3

import argparse
import datetime
import hashlib
import json
import os
from pathlib import Path
import platform
import re
import subprocess


ROOT = Path(__file__).resolve().parent
APP = ROOT.parents[1]
BUILDS = Path(os.environ.get("MOONLIGHT_BUILDS", "~/moonlight-builds")).expanduser()
TARGET = "aarch64-unknown-none"
RUST_COMMIT = "6efa357bff60d192688e02de0c78cae24a7f3a55"
SDK = {
    "ounce-sdk": "20261127",
    "libounce": "00c83479",
    "ouncevk": "97d70925",
    "kaihen": "605b6ba6",
    "devkitA64": "r30",
}
# The packages of SDK, as devkitPro's pacman installs them from its repositories and [ounce].
SDK_PACKAGES = {
    "devkitA64": "r30-1",
    "devkita64-binutils": "2.46.0-1",
    "devkita64-gcc": "16.1.0-1",
    "libounce": "20261127-1",
    "ouncevk": "20261123.1-1",
    "libkaihen": "20261201.1-1",
}
# The files the NRO takes from the pinned SDK, and their SHA-256.
SDK_FILES = {
    "libounce/switch2_rules": "d2e301f93c51c61700ad6972f55619afb956b07ff7cdebfb7bf2353011bd3dc1",
    "libounce/switch.specs": "d2b3eade111d8067e9b5b7382c58ff7ff40aef2d3bd6db9c520673b7f8e4310a",
    "libounce/include/switch2/services/gsv.h": "d60268e7b1e97737130cf776bf82946eaa08bb13e21f0bf8641afb1f3e79cd46",
    "libounce/lib/libnx.a": "371e42ce7ddf34169b86adc52180fe08c7c1727e2f462008c51963296e36a1d4",
    "libounce/lib/libounce.a": "9fe82953a070a69ed04331d7e44a89356f221dd7455f68edaa57b6758df2f990",
    "libounce/lib/libounce_core.a": "435118921ece5c7f0aec2f2ddd7c33a5294f7fcfd3a2489e841b6ac8df81dbb3",
    "libounce/lib/libounce_malloc.a": "1dcd6cdbba31dfd68b0849de64180038e1b6460ef5f079c1bdf2ccf2b1968ff9",
    "portlibs/switch2/include/vulkan/vulkan.h": "72b952cc6de70ee12d118d3095e80346b42ff01cfc6f2bbb37ec01800eab1da6",
    "portlibs/switch2/lib/libvulkan.a": "9aba20c1ad32b3df8fdbcba8d459df222d36fbc8e39173f2a81bd4a477683ea4",
    "portlibs/switch2/lib/libouncevk.a": "b7d2d6ed957a1e5139b445fdf1c59327e12666a0d41ce5474b42c805e7615ce6",
    "portlibs/switch2/include/kaihen.h": "9af7de945bab32b9025c90d23948506e5208c08a844e61eb3952e86478626f93",
}
SDK_VERSION_FILE = "ounce-sdk-version.txt"
# The builds users and testers get, and the runtime features each one turns on.
PRODUCTION = {
    "production": "frontend",
    "production-tcp": "frontend,video-tcp",
    "production-120-decode": "frontend,sdk-video-120-decode",
    "production-pattern": "frontend,ui-pattern,ui-page-check",
    "production-uncached": "frontend,ui-pattern,ui-page-check,ui-uncached",
}
# Diagnostics of the SDK video decoder: the frontend with reference clips replayed first.
SDK_DIAGNOSTICS = ("sdk-decode", "sdk-modes")
# The session sets of sdk-modes (runtime/src/ref_replay.rs).
TRIALS = ("sizes", "4k", "rate", "paced")


def digest(path):
    result = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            result.update(block)
    return result.hexdigest()


def output(*command):
    return subprocess.check_output([str(word) for word in command], text=True).strip()


def git(*arguments):
    return output("git", "-C", APP, *arguments)


def utc_stamp():
    return datetime.datetime.now(datetime.timezone.utc).strftime("%Y%m%dT%H%M%SZ")


def write_json(path, value):
    path.write_text(json.dumps(value, indent=2) + "\n")


def sources():
    result = {str(path.relative_to(ROOT)): digest(path)
              for path in sorted(ROOT.rglob("*")) if path.is_file()
              and path.name != "Cargo.lock"
              and not {"target", "__pycache__", ".git"}.intersection(path.relative_to(ROOT).parts)}
    manifest = json.loads((ROOT / "runtime/prebuilt/renderer.json").read_text())
    blob = ROOT / "runtime/prebuilt/shaders.bin"
    if (manifest["format"] != "moonlight.civ7.renderer" or manifest["version"] != 2
            or manifest["blob"]["path"] != blob.name
            or manifest["blob"]["bytes"] != blob.stat().st_size
            or manifest["blob"]["sha256"] != digest(blob)):
        raise ValueError("Shader bundle differs from its manifest")
    record = json.loads((ROOT / "runtime/prebuilt/ui-text.json").read_text())
    shader = ROOT / "runtime/prebuilt/ui-text.spv"
    if (record["format"] != "moonlight.rust.ui-text" or record["version"] != 1
            or record["shader"]["path"] != shader.name
            or record["shader"]["bytes"] != shader.stat().st_size
            or record["shader"]["sha256"] != digest(shader)):
        raise ValueError("Rust UI shader differs from its manifest")
    return result


def features(diagnostic):
    return PRODUCTION.get(diagnostic, f"diagnostic-{diagnostic}")


def build_name(args):
    if args.diagnostic == "sdk-modes" and args.trials != TRIALS[0]:
        return f"sdk-modes-{args.trials}"
    return args.diagnostic


def nacp_title(name):
    return "Super Moonlight NX2" if name == "production" else f"Super Moonlight NX2 Rust {name}"


def installed_sdk(path, pinned=True):
    files = {name: digest(path / name) for name in SDK_FILES}
    if not pinned:
        return {"files": files}
    rows = [line.split() for line in (path / SDK_VERSION_FILE).read_text().splitlines() if line.strip()]
    if any(len(row) != 2 for row in rows):
        raise ValueError(f"Unreadable {SDK_VERSION_FILE}")
    version = dict(rows)
    if version != SDK:
        raise ValueError(f"Expected the pinned SDK {SDK}")
    changed = [name for name, sha256 in SDK_FILES.items() if files[name] != sha256]
    if changed:
        raise ValueError(f"The pinned SDK has a different {', '.join(changed)}")
    return {"version": version, "files": {SDK_VERSION_FILE: digest(path / SDK_VERSION_FILE), **files}}


def release_error(version):
    """Why hbmenu cannot show VERSION as a release, or None."""
    if not re.fullmatch(r"\d+\.\d+\.\d+(-[a-z0-9.]+)?", version):
        return "--release takes a version like 1.0.0 or 1.0.0-test1"
    if len(version) > 15:
        return "--release is at most 15 characters, the NACP limit"
    return None


def remap_paths(prefixes):
    """--remap-path-prefix flags that keep the build paths out of the binary."""
    flags = []
    for path, name in prefixes.items():
        if any(char.isspace() for char in str(path)):
            raise ValueError(f"{path} has whitespace, which RUSTFLAGS cannot carry")
        flags.append(f"--remap-path-prefix={path}={name}")
    return flags


def source_revision(override):
    if override:
        if len(override) != 40 or any(char not in "0123456789abcdef" for char in override):
            raise ValueError("--revision must be a full Git commit hash")
        return override
    return git("rev-parse", "HEAD")


def run(command, env, log, commands):
    commands.append([str(value) for value in command])
    log.write(json.dumps(commands[-1]) + "\n")
    log.flush()
    subprocess.run(command, env=env, stdout=log, stderr=subprocess.STDOUT, check=True)


def build(args):
    directory = args.directory
    if not directory.is_absolute() or any(char.isspace() for char in str(directory)):
        raise ValueError("Use an absolute output directory without whitespace")
    if directory == APP or APP in directory.parents:
        raise ValueError("Keep output outside the app checkout")
    env = dict(os.environ)
    info = {"created_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
            "source_revision": source_revision(args.revision), "sources": sources(),
            "builder": os.environ.get("MOONLIGHT_BUILDER", platform.node()),
            "builder_architecture": platform.machine(), "stage": args.stage,
            "status": "building", "streaming": False, "commands": []}
    info["diagnostic"] = args.diagnostic
    if args.diagnostic == "sdk-modes":
        info["trials"] = args.trials
        env["MOONLIGHT_SDK_MODES_TRIALS"] = args.trials
    env["MOONLIGHT_REVISION"] = info["source_revision"]
    info["source_branch"] = args.branch
    if info["source_branch"] is None:
        try:
            info["source_branch"] = git("branch", "--show-current") or "detached"
        except subprocess.CalledProcessError:
            info["source_branch"] = "unknown"
    commands = []
    artifact = None
    if args.stage in ("host", "rust"):
        rustc = output("rustc", "--version", "--verbose")
        info["rustc"] = rustc
        info["cargo"] = output("cargo", "--version")
        env["CARGO_TARGET_DIR"] = str(directory / "cargo")
        if args.cargo_home:
            if not args.cargo_home.is_absolute():
                raise ValueError("--cargo-home must be absolute")
            env["CARGO_HOME"] = str(args.cargo_home)
        if args.stage == "rust":
            if f"commit-hash: {RUST_COMMIT}" not in rustc:
                raise ValueError("Device builds require nightly-2026-02-09 and rust-src")
            sysroot = Path(output("rustc", "--print", "sysroot"))
            cargo_home = Path(env.get("CARGO_HOME", "~/.cargo")).expanduser()
            env["RUSTFLAGS"] = " ".join([
                "-C relocation-model=pic -C target-feature=+aes,+sha2",
                *remap_paths({APP: "/moonlight-nx2", cargo_home: "/cargo", sysroot: "/rustc",
                              directory / "cargo": "/target"})])
            info["rustflags"] = env["RUSTFLAGS"]
            info["target"] = TARGET
            manifest = sysroot / "lib/rustlib/multirust-channel-manifest.toml"
            info["rust_distribution_sha256"] = digest(manifest)
            commands = [["cargo", "build", "--manifest-path", str(ROOT / "Cargo.toml"),
                         "--package", "moonlight-nx2-runtime", "--target", TARGET, "--release",
                         "-Zbuild-std=core,alloc", "-Zbuild-std-features=",
                         "--features", features(args.diagnostic)]]
            artifact = directory / "cargo" / TARGET / "release/libmoonlight_nx2_runtime.a"
        else:
            dev = args.dev or APP.parent / "moonlight-nx2-dev"
            tests = dev / "src/rust/tests/Cargo.toml"
            packages = ["-p", "moonlight-nx2-core", "-p", "moonlight-nx2-runtime"]
            commands = [["cargo", "fmt", "--manifest-path", str(ROOT / "Cargo.toml"), *packages, "--check"],
                        ["cargo", "clippy", "--manifest-path", str(ROOT / "Cargo.toml"), *packages, "--all-targets", "--locked", "--offline", "--", "-D", "warnings"],
                        ["cargo", "fmt", "--manifest-path", str(tests), "--check"],
                        ["cargo", "clippy", "--manifest-path", str(tests), "--all-targets", "--locked", "--offline", "--", "-D", "warnings"],
                        ["cargo", "test", "--manifest-path", str(tests), "--locked", "--offline"]]
            reference_files = [dev / f"reference/native/{name}" for name in
                               ("input.c", "native.h", "control/wire.c", "control/wire.h", "media/parser.c", "media.h", "audio/queue.c", "audio/queue.h", "codec/untile.c", "codec/untile.h", "codec/wire.c", "codec/wire.h", "renderer/frame.c", "renderer/frame.h", "renderer/layout.h", "renderer/cache.h", "renderer.h")]
            reference_files.append(dev / "legacy/src/streamer/input/controller.js")
            reference_files.append(dev / "legacy/package.json")
            info["node"] = output("node", "--version")
            info["cc"] = output("cc", "--version").splitlines()[0]
            test_files = [path for path in tests.parent.rglob("*") if path.is_file()]
            info["reference_sources"] = {str(path.relative_to(dev)): digest(path) for path in reference_files}
            info["test_sources"] = {str(path.relative_to(dev)): digest(path) for path in test_files}
    else:
        if args.rust_directory is None or not args.rust_directory.is_absolute():
            raise ValueError("NRO stage needs an absolute --rust-directory")
        if not 0 < len(args.nacp_version) <= 15:
            raise ValueError("NACP version must fit its 15-byte version field")
        rust = json.loads((args.rust_directory / "BUILD-INFO.json").read_text())
        if rust["status"] != "built" or rust["stage"] != "rust" or rust["target"] != TARGET:
            raise ValueError("Expected a completed device Rust build")
        if rust["sources"] != info["sources"] or rust["source_revision"] != info["source_revision"]:
            raise ValueError("The Rust archive was built from different source")
        if rust["diagnostic"] != args.diagnostic or rust.get("trials") != info.get("trials"):
            raise ValueError("The Rust archive uses a different diagnostic mode")
        library = args.rust_directory / rust["artifact"]["name"]
        if digest(library) != rust["artifact"]["sha256"]:
            raise ValueError("Rust archive checksum mismatch")
        info["rust_build"] = rust
        info["sdk"] = installed_sdk(args.devkitpro, not args.unpinned_sdk)
        compiler = args.devkitpro / "devkitA64/bin/aarch64-none-elf-gcc"
        info["compiler"] = output(compiler, "--version").splitlines()[0]
        info["target"] = "aarch64-none-elf"
        env["DEVKITPRO"] = str(args.devkitpro)
        env["PATH"] = str(args.devkitpro / "tools/bin") + os.pathsep + env.get("PATH", "")
        commands = [["make", "--no-print-directory", "-C", directory, "-f", str(ROOT / "nro/Makefile"),
                     f"BUILD_DIR={directory}", f"RUST_LIBRARY={library}",
                     "NACP_TITLE=" + nacp_title(build_name(args)),
                     "NACP_VERSION=" + args.nacp_version]]
        if args.diagnostic in SDK_DIAGNOSTICS:
            commands[0].append("BREADCRUMBS=1")
        artifact = directory / "moonlight-nx2.nro"

    directory.mkdir(parents=True, exist_ok=False)
    try:
        with (directory / "build.log").open("w") as log:
            for command in commands:
                run(command, env, log, info["commands"])
        if sources() != info["sources"]:
            raise ValueError("Rust source changed during the build")
        if artifact:
            if args.stage == "nro" and artifact.read_bytes()[16:20] != b"NRO0":
                raise ValueError("Missing NRO header")
            info["artifact"] = {"name": str(artifact.relative_to(directory)),
                                "bytes": artifact.stat().st_size, "sha256": digest(artifact)}
        info["status"] = "built" if artifact else "passed"
        print(artifact or directory)
    except BaseException:
        info["status"] = "failed"
        print((directory / "build.log").read_text())
        raise
    finally:
        write_json(directory / "BUILD-INFO.json", info)


def main():
    parser = argparse.ArgumentParser(description="Build and verify the Rust Moonlight application")
    parser.add_argument("stage", choices=("host", "rust", "nro"))
    parser.add_argument("--directory", type=Path, required=True)
    parser.add_argument("--revision")
    parser.add_argument("--branch")
    parser.add_argument("--nacp-version", default="0.1.0")
    parser.add_argument("--diagnostic", default="production",
                        choices=(*PRODUCTION, *SDK_DIAGNOSTICS))
    parser.add_argument("--trials", choices=TRIALS, default=TRIALS[0],
                        help="the sessions an sdk-modes build runs")
    parser.add_argument("--rust-directory", type=Path)
    parser.add_argument("--cargo-home", type=Path)
    parser.add_argument("--dev", type=Path)
    parser.add_argument("--devkitpro", type=Path, default=Path(os.environ.get("DEVKITPRO", "/opt/devkitpro")))
    parser.add_argument("--unpinned-sdk", action="store_true",
                        help="record the SDK in --devkitpro without checking it against the pins")
    build(parser.parse_args())


if __name__ == "__main__":
    main()
