//! Injects version at build time so release packages can pass VERSION and the admin UI
//! shows the correct release (e.g. 0.2.29). Falls back to Cargo.toml when unset.
//!
//! Prefer `PERTISK_PROXY_VERSION` env (set by package/Docker builds). Also reads
//! `.PERTISK_PROXY_VERSION` so Docker cargo target caches cannot keep a stale
//! `env!("…")` after VERSION changes.

fn main() {
    println!("cargo:rerun-if-env-changed=PERTISK_PROXY_VERSION");
    println!("cargo:rerun-if-changed=.PERTISK_PROXY_VERSION");
    // Legacy lowercase name (pre-0.2.29 builds / caches).
    println!("cargo:rerun-if-env-changed=pertisk_proxy_VERSION");

    let version = std::env::var("PERTISK_PROXY_VERSION")
        .ok()
        .filter(|s| !s.is_empty())
        .or_else(|| {
            std::env::var("pertisk_proxy_VERSION")
                .ok()
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            std::fs::read_to_string(".PERTISK_PROXY_VERSION")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .or_else(|| {
            std::fs::read_to_string(".pertisk_proxy_VERSION")
                .ok()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| env!("CARGO_PKG_VERSION").to_string());
    println!("cargo:rustc-env=PERTISK_PROXY_VERSION={version}");
}
