#!/usr/bin/env python3
"""Build a FreeBSD binary package (.pkg) of Rex Rune, without root.

Run on the FreeBSD or HardenedBSD machine the package is for, from any directory:

    python3 packaging/freebsd/build-pkg.py [--no-build] [--out DIR]

It builds the release binary (`cargo build --locked --release`, honouring
CARGO_TARGET_DIR), stages it under PREFIX /usr/local with the launcher, icons, README,
changelog and every license the Linux release ships, derives the runtime dependencies from
the installed packages that provide the binary's libraries, fills
`packaging/freebsd/+MANIFEST.in` and runs `pkg create`. The package lands in `dist/` (or
--out). Installing it (`pkg add`) needs root; nothing here does.

Rex Rune needs no PaX exemption on HardenedBSD (docs/building.md#hardenedbsd), so the
package has no install scripts.
"""

import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import tomllib

ROOT = Path(__file__).resolve().parent.parent.parent
PREFIX = "/usr/local"
APP_ID = "dev.shuv.rex-rune"

# Libraries the binary opens at run time (Rune, winit, wgpu and fontique dlopen them), so
# `readelf -d` does not list them. Each is turned into the package that installed it here.
# Vulkan or EGL drivers (mesa-dri, a GPU vendor's) are left to the machine: with none,
# Rune draws on the CPU.
RUNTIME_SONAMES = [
    "libvulkan.so.1",
    "libEGL.so.1",
    "libwayland-client.so.0",
    "libwayland-cursor.so.0",
    "libwayland-egl.so.1",
    "libxkbcommon.so.0",
    "libxkbcommon-x11.so.0",
    "libX11.so.6",
    "libX11-xcb.so.1",
    "libXcursor.so.1",
    "libXi.so.6",
    "libXrandr.so.2",
    "libxcb.so.1",
    "libfontconfig.so.1",
]


def run(*args, **kwargs):
    return subprocess.check_output(args, text=True, **kwargs).strip()


def needed(binary):
    """The sonames `readelf -d` lists as NEEDED."""
    out = run("readelf", "-d", str(binary))
    return [line.split("[", 1)[1].split("]", 1)[0] for line in out.splitlines() if "(NEEDED)" in line]


def library_paths():
    """soname -> path from the run-time linker's hints (`ldconfig -r`)."""
    paths = {}
    for line in run("ldconfig", "-r").splitlines():
        if "=>" in line:
            path = line.split("=>", 1)[1].strip()
            paths.setdefault(Path(path).name, path)
    return paths


def dependencies(binary):
    """{name: (origin, version)} for the packages providing the binary's libraries."""
    paths = library_paths()
    deps = {}
    for soname in needed(binary) + RUNTIME_SONAMES:
        # The base system's copy is what every FreeBSD machine has (`libgcc_s.so.1` too, even
        # where a GCC package puts another first in the hints).
        if any(Path(base, soname).exists() for base in ("/lib", "/usr/lib")):
            continue
        path = paths.get(soname)
        if path is None:
            raise SystemExit(f"{soname} is not installed; install the package that provides it first")
        owner = subprocess.run(["pkg", "which", "-q", path], capture_output=True, text=True).stdout.strip()
        if not owner:
            continue  # the base system
        name, origin, version = run("pkg", "query", "%n %o %v", owner).split()
        deps[name] = (origin, version)
    return deps


def stage_files(stage, binary, metadata):
    root = stage / PREFIX.lstrip("/")
    (root / "bin").mkdir(parents=True)
    shutil.copy2(binary, root / "bin/rex-rune")
    (root / "share/applications").mkdir(parents=True)
    shutil.copy2(ROOT / f"resources/{APP_ID}.desktop", root / "share/applications")
    for size in (32, 128, 256):
        icons = root / f"share/icons/hicolor/{size}x{size}/apps"
        icons.mkdir(parents=True)
        shutil.copy2(ROOT / f"resources/icons/{size}x{size}/apps/{APP_ID}.png", icons)
    doc = root / "share/doc/rex-rune"
    doc.mkdir(parents=True)
    for filename in ("README.md", "CHANGELOG.md"):
        shutil.copy2(ROOT / filename, doc)
    # The licenses the Linux release carries (scripts/package-release.py), where ports put them.
    licenses = root / "share/licenses/rex-rune"
    licenses.mkdir(parents=True)
    shutil.copy2(ROOT / "LICENSE", licenses / "LICENSE")
    third = licenses / "third-party"
    third.mkdir()
    index = []
    for package in sorted(metadata["packages"], key=lambda p: p["id"]):
        source = Path(package["manifest_path"]).parent
        dest = third / f'{package["name"]}-{package["version"]}'
        dest.mkdir(exist_ok=True)
        candidates = set()
        for pattern in ("LICENSE*", "LICENCE*", "COPYING*", "NOTICE*", "*LICENSE*", "licenses/*"):
            candidates.update(source.glob(pattern))
        if package.get("license_file"):
            candidates.add(source / package["license_file"])
        for path in sorted(candidates):
            if path.is_file():
                shutil.copy2(path, dest / path.name)
        if not any(dest.iterdir()):
            dest.rmdir()
        index.append({"name": package["name"], "version": package["version"], "license": package["license"], "source": package["source"]})
    (third / "dependencies.json").write_text(json.dumps(index, indent=2) + "\n")
    shutil.copy2(ROOT / "vendor/rune/LICENSE", third / "Rune-LICENSE")
    shutil.copy2(ROOT / "vendor/ghostty-vt/LICENSE-GHOSTTY", third / "Ghostty-LICENSE")
    shutil.copytree(ROOT / "resources/fonts", third / "symbols-nerd-font", ignore=shutil.ignore_patterns("*.ttf"))
    shutil.copy2(ROOT / "resources/icons/README.md", third / "ICON-PROVENANCE.md")
    return root


def plist(root):
    """Every staged file relative to PREFIX, owned by root, the binary executable."""
    lines = []
    for path in sorted(p for p in root.rglob("*") if p.is_file()):
        rel = path.relative_to(root).as_posix()
        mode = "0755" if rel == "bin/rex-rune" else "0644"
        lines.append(f"@(root,wheel,{mode}) {rel}")
    return "\n".join(lines) + "\n"


def main():
    parser = argparse.ArgumentParser(description=__doc__.split("\n")[0])
    parser.add_argument("--no-build", action="store_true", help="package the binary already built")
    parser.add_argument("--out", type=Path, default=ROOT / "dist", help="where the .pkg goes (default: dist/)")
    args = parser.parse_args()
    if os.uname().sysname != "FreeBSD":
        raise SystemExit("Build the FreeBSD package on FreeBSD or HardenedBSD")
    version = tomllib.loads((ROOT / "Cargo.toml").read_text())["package"]["version"]
    target = Path(os.environ.get("CARGO_TARGET_DIR", ROOT / "target"))
    if not target.is_absolute():
        target = ROOT / target
    binary = target / "release/rex-rune"
    if not args.no_build:
        subprocess.check_call(["cargo", "build", "--locked", "--release", "--bin", "rex-rune"], cwd=ROOT)
    actual = run(str(binary), "--version")
    if actual != f"rex-rune {version}":
        raise SystemExit(f"Rebuild before packaging: {actual!r}, expected rex-rune {version}")
    metadata = json.loads(run("cargo", "metadata", "--locked", "--format-version=1", cwd=ROOT))
    epoch = os.environ.get("SOURCE_DATE_EPOCH") or run("git", "show", "-s", "--format=%ct", cwd=ROOT)
    deps = dependencies(binary)
    manifest = (ROOT / "packaging/freebsd/+MANIFEST.in").read_text()
    for key, value in {
        "@VERSION@": version,
        "@ABI@": run("pkg", "config", "abi"),
        "@COMMIT@": run("git", "rev-parse", "--short=12", "HEAD", cwd=ROOT),
        "@RUSTC@": run("rustc", "--version"),
        "@ZIG@": run(os.environ.get("ZIG", "zig"), "version"),
        "@DEPS@": "\n".join(
            f'  {name}: {{ origin: "{origin}", version: "{dep_version}" }}'
            for name, (origin, dep_version) in sorted(deps.items())
        ),
    }.items():
        manifest = manifest.replace(key, value)
    args.out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(prefix="rex-pkg-") as temp:
        temp = Path(temp)
        stage = temp / "stage"
        root = stage_files(stage, binary, metadata)
        (temp / "+MANIFEST").write_text(manifest)
        (temp / "pkg-plist").write_text(plist(root))
        subprocess.check_call([
            "pkg", "create", "-t", epoch, "-M", str(temp / "+MANIFEST"), "-r", str(stage),
            "-p", str(temp / "pkg-plist"), "-o", str(args.out),
        ])
    package = args.out / f"rex-rune-{version}.pkg"
    print(package)
    for name, (origin, dep_version) in sorted(deps.items()):
        print(f"  depends on {name}-{dep_version} ({origin})")


if __name__ == "__main__":
    main()
