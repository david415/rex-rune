#!/usr/bin/env python3
"""Vendor Rune crates with their Linux desktop code widened to FreeBSD.

Rune gates its desktop-Unix code (Wayland and X11 windows, the clipboard, fonts, the GL
fallback, ...) on `target_os = "linux"`, although almost all of it is Wayland, X11, Vulkan
and POSIX code that FreeBSD runs as well. This script makes the mechanical part of Rex
Rune's FreeBSD port reproducible (see `vendor/rune/README.md#freebsd`):

1. `copy` copies a Rune crate from a checkout at the pinned revision into
   `vendor/rune/crates/<name>` and expands its `workspace = true` manifest entries the way
   `vendor/rune/crates/rune/Cargo.toml` already is (internal crates become git
   dependencies at the same revision, which the root `[patch]` points back at the
   vendored copies), then runs `widen` on it.
2. `widen` rewrites, in place, every `target_os = "linux"` in a crate's Rust sources
   (including the escaped ones inside strings that a `build.rs` generates) to the
   `free_unix` cfg, adds `free_unix` to the crate's `build.rs` (making one if needed), and
   rewrites `target_os = "linux"` in the manifest's target tables to
   `any(target_os = "linux", target_os = "freebsd")`, since Cargo cannot read a cfg a
   build script sets.

`free_unix` is set on Linux and FreeBSD only, so a Linux build compiles exactly what it did
before. The handful of places that call Linux-only kernel interfaces are then fixed by
hand on top; `vendor/rune/README.md#freebsd` lists each one, and a Rune bump re-runs
this script on fresh upstream crates and re-applies them.

Usage:
  scripts/vendor-rune-free-unix.py copy --rune-src <checkout> --rev <sha> <crate>...
  scripts/vendor-rune-free-unix.py widen <crate dir>...
"""

import argparse
import pathlib
import re
import shutil
import sys
import tomllib

ROOT = pathlib.Path(__file__).resolve().parent.parent
VENDOR = ROOT / 'vendor' / 'rune' / 'crates'
RUNE_GIT = 'https://github.com/anomalyco/rune.git'

MARK = '// Rex Rune: free_unix (scripts/vendor-rune-free-unix.py).'
CFG_FN = '''
{mark}
/// `cfg(free_unix)`: the desktop Unix targets whose code Rune writes for Linux, Linux and
/// FreeBSD. Everywhere `target_os = "linux"` stood, `free_unix` stands.
fn free_unix_cfg() {{
    println!("cargo::rustc-check-cfg=cfg(free_unix)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "linux" || os == "freebsd" {{
        println!("cargo::rustc-cfg=free_unix");
    }}
}}
'''.format(mark=MARK)

LINUX_RS = re.compile(r'target_os\s*=\s*"linux"')
LINUX_ESCAPED = re.compile(r'target_os\s*=\s*\\"linux\\"')
LINUX_TOML = re.compile(r'target_os\s*=\s*"linux"')
FREE_TOML = 'any(target_os = "linux", target_os = "freebsd")'


def widen_sources(crate: pathlib.Path) -> int:
    changed = 0
    for path in sorted(crate.rglob('*.rs')):
        text = path.read_text(encoding='utf-8')
        new = LINUX_RS.sub('free_unix', text)
        new = LINUX_ESCAPED.sub('free_unix', new)
        if new != text:
            path.write_text(new, encoding='utf-8')
            changed += 1
    return changed


def widen_build_script(crate: pathlib.Path) -> None:
    build = crate / 'build.rs'
    if not build.exists():
        build.write_text(
            '//! Emits `cfg(free_unix)` for Rex Rune\'s FreeBSD port.\n\n'
            'fn main() {\n    free_unix_cfg();\n}\n' + CFG_FN,
            encoding='utf-8',
        )
        return
    text = build.read_text(encoding='utf-8')
    if MARK in text:
        return
    main = re.search(r'^fn main\(\) \{\n', text, re.M)
    if not main:
        sys.exit(f'{build}: no `fn main() {{` to add free_unix_cfg() to')
    text = text[: main.end()] + '    free_unix_cfg();\n' + text[main.end():]
    build.write_text(text.rstrip('\n') + '\n' + CFG_FN, encoding='utf-8')


def widen_manifest(crate: pathlib.Path) -> None:
    manifest = crate / 'Cargo.toml'
    lines = manifest.read_text(encoding='utf-8').splitlines(keepends=True)
    out = []
    for line in lines:
        if line.startswith("[target.'cfg(") and 'freebsd' not in line:
            line = LINUX_TOML.sub(FREE_TOML, line)
        out.append(line)
    manifest.write_text(''.join(out), encoding='utf-8')


def widen(crate: pathlib.Path) -> None:
    changed = widen_sources(crate)
    widen_build_script(crate)
    widen_manifest(crate)
    print(f'{crate}: {changed} source files widened')


def toml_value(value) -> str:
    if isinstance(value, bool):
        return 'true' if value else 'false'
    if isinstance(value, str):
        return '"' + value.replace('\\', '\\\\').replace('"', '\\"') + '"'
    if isinstance(value, list):
        return '[' + ', '.join(toml_value(v) for v in value) + ']'
    raise TypeError(value)


def expand_dependency(name: str, local: dict, workspace: dict, rev: str) -> str:
    spec = workspace[name]
    spec = {'version': spec} if isinstance(spec, str) else dict(spec)
    if 'path' in spec:
        spec.pop('path')
        spec.pop('version', None)
        spec = {'git': RUNE_GIT, 'rev': rev, **spec}
    for key, value in local.items():
        if key == 'workspace':
            continue
        if key == 'features':
            merged = list(spec.get('features', []))
            merged += [f for f in value if f not in merged]
            spec['features'] = merged
        else:
            spec[key] = value
    order = ['package', 'version', 'git', 'rev', 'default-features', 'optional', 'features']
    keys = [k for k in order if k in spec] + [k for k in spec if k not in order]
    return name + ' = { ' + ', '.join(f'{k} = {toml_value(spec[k])}' for k in keys) + ' }\n'


def expand_manifest(manifest: pathlib.Path, rune_src: pathlib.Path, rev: str) -> None:
    root = tomllib.loads((rune_src / 'Cargo.toml').read_text(encoding='utf-8'))['workspace']
    package = root.get('package', {})
    deps = root['dependencies']
    text = manifest.read_text(encoding='utf-8')
    lines = text.splitlines(keepends=True)
    out = []
    i = 0
    section = ''
    while i < len(lines):
        line = lines[i]
        if line.startswith('['):
            section = line.strip()
            if section == '[lints]':
                # The standalone crate has no workspace lints to inherit.
                i += 1
                while i < len(lines) and not lines[i].startswith('['):
                    i += 1
                continue
        field = re.match(r'^([a-z-]+)\.workspace = true\s*$', line)
        if field and section == '[package]':
            out.append(f'{field[1]} = {toml_value(package[field[1]])}\n')
            i += 1
            continue
        dep = re.match(r'^([A-Za-z0-9_-]+) = \{', line)
        if dep:
            block = line
            while block.count('{') > block.count('}') or block.count('[') > block.count(']'):
                i += 1
                block += lines[i]
            local = tomllib.loads(block)[dep[1]]
            if local.get('workspace'):
                out.append(expand_dependency(dep[1], local, deps, rev))
            elif 'path' in local:
                # A path inside the Rune checkout: the same crate from Rune's git source.
                out.append(expand_dependency(dep[1], {}, {dep[1]: local}, rev))
            else:
                out.append(block)
            i += 1
            continue
        out.append(line)
        i += 1
    manifest.write_text(''.join(out), encoding='utf-8')


def copy(rune_src: pathlib.Path, rev: str, names: list[str]) -> None:
    for name in names:
        source = rune_src / 'crates' / name
        dest = VENDOR / name
        if dest.exists():
            sys.exit(f'{dest} exists; remove it first to re-vendor {name}')
        shutil.copytree(source, dest)
        expand_manifest(dest / 'Cargo.toml', rune_src, rev)
        widen(dest)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__.split('\n')[0])
    sub = parser.add_subparsers(dest='command', required=True)
    c = sub.add_parser('copy', help='copy, expand and widen Rune crates')
    c.add_argument('--rune-src', type=pathlib.Path, required=True)
    c.add_argument('--rev', required=True)
    c.add_argument('crates', nargs='+')
    w = sub.add_parser('widen', help='widen crates already vendored')
    w.add_argument('dirs', nargs='+', type=pathlib.Path)
    args = parser.parse_args()
    if args.command == 'copy':
        copy(args.rune_src, args.rev, args.crates)
    else:
        for d in args.dirs:
            widen(d)


if __name__ == '__main__':
    main()
