//! Emits `cfg(free_unix)` for Rex Rune's FreeBSD port.

fn main() {
    free_unix_cfg();
}

// Rex Rune: free_unix (scripts/vendor-rune-free-unix.py).
/// `cfg(free_unix)`: the desktop Unix targets whose code Rune writes for Linux, Linux and
/// FreeBSD. Everywhere `target_os = "linux"` stood, `free_unix` stands.
fn free_unix_cfg() {
    println!("cargo::rustc-check-cfg=cfg(free_unix)");
    let os = std::env::var("CARGO_CFG_TARGET_OS").unwrap_or_default();
    if os == "linux" || os == "freebsd" {
        println!("cargo::rustc-cfg=free_unix");
    }
}
