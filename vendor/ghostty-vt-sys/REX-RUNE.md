# Rex Rune patch

This is the crates.io `ghostty-vt-sys` 0.8.0+ghostty.1.4.0-main.83fb956 source, the sys
crate under [`../ghostty-vt`](../ghostty-vt/REX-RUNE.md), with its `Cargo.lock`, `.cargo-ok`
and `.cargo_vcs_info.json` left out. The original README and license files are preserved,
and the pinned Ghostty source (`GHOSTTY.lock`), the bindings and the ABI are unchanged.

The build script names a Zig target for each Rust target it supports and refuses the rest.
`zig_target` adds FreeBSD: `x86_64-unknown-freebsd` builds with `-Dtarget=x86_64-freebsd`
and `aarch64-unknown-freebsd` with `-Dtarget=aarch64-freebsd`. Ghostty's VT library builds
for both with Zig 0.17 unchanged; only the x86_64 target has been built and run (on
HardenedBSD 15.2, see [docs/building.md](../../docs/building.md#freebsd-and-hardenedbsd)).

Remove this copy, and its line under `[patch.crates-io]` in the root `Cargo.toml`, when a
published `ghostty-vt-sys` knows the FreeBSD targets.
