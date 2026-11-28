//! Captures Rune's current git revision and `[patch.crates-io]` crate list at compile time so
//! `rune new`, `rune check`, and `rune doctor` stay aligned with the workspace manifest.

use std::fs;
use std::path::PathBuf;
use std::process::Command;

const FALLBACK_PATCHES: &[&str] = &[
    "wgpu-hal",
    "winit",
    "sctk-adwaita",
    "parley_engine",
    "accesskit_windows",
    "accesskit_macos",
];

/// Upstream commit used when the tip cannot be read at build time.
///
/// `rune new` writes this revision into every project it creates, so it has to exist in
/// `https://github.com/anomalyco/rune`. This is a commit that does. It is only a fallback for an
/// offline or rate-limited build: a stale pinned revision still builds, while a revision that is
/// not in the repository makes every generated project fail to resolve its own dependencies.
const FALLBACK_REV: &str = "7e3d2662b4b2ded3d350cbb6cb46db79d2fc2dd3";

fn main() {
    println!("cargo:rerun-if-env-changed=RUNE_CLI_REV");

    let manifest_dir = PathBuf::from(std::env::var_os("CARGO_MANIFEST_DIR").unwrap_or_default());
    let root_manifest = manifest_dir.join("../../Cargo.toml");

    let patches = if root_manifest.is_file() {
        println!("cargo:rerun-if-changed={}", root_manifest.display());
        fs::read_to_string(&root_manifest)
            .ok()
            .map(|text| parse_patch_keys(&text))
            .filter(|keys| !keys.is_empty())
            .unwrap_or_else(|| FALLBACK_PATCHES.iter().map(|s| (*s).to_string()).collect())
    } else {
        FALLBACK_PATCHES.iter().map(|s| (*s).to_string()).collect()
    };

    println!("cargo:rustc-env=RUNE_DEFAULT_PATCHES={}", patches.join(","));

    // Pin generated projects to upstream `dev`, never to this checkout's HEAD.
    //
    // The revision `rune new` writes has to exist in the repository the generated project fetches
    // from. A CLI built from a fork, or from a working tree with uncommitted changes, has a HEAD
    // that is not there, and the new project then fails with `fatal: remote error: upload-pack:
    // not our ref`. Upstream's tip always exists, and an app is not meant to track the CLI's build
    // anyway. The prebuilt binaries in the release workflow avoid the network call entirely.
    //
    // `RUNE_CLI_REV` overrides it for a fork whose projects should follow that fork.
    let rev = std::env::var_os("RUNE_CLI_REV")
        .and_then(|v| v.into_string().ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .or_else(upstream_dev_rev)
        .unwrap_or_else(|| FALLBACK_REV.to_string());

    println!("cargo:rustc-env=RUNE_DEFAULT_REV={rev}");
}

fn parse_patch_keys(toml_text: &str) -> Vec<String> {
    let mut keys = Vec::new();
    let mut in_patch = false;
    for raw in toml_text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.is_empty() {
            continue;
        }
        if line.starts_with('[') {
            in_patch = line == "[patch.crates-io]";
            continue;
        }
        if in_patch && let Some((key, _)) = line.split_once('=') {
            let key = key.trim().trim_matches('"').trim_matches('\'');
            if !key.is_empty() {
                keys.push(key.to_string());
            }
        }
    }
    keys
}

/// The commit at the tip of upstream `dev`, or `None` when the build has no network.
fn upstream_dev_rev() -> Option<String> {
    let out = Command::new("git")
        .args([
            "ls-remote",
            "https://github.com/anomalyco/rune",
            "refs/heads/dev",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let text = String::from_utf8_lossy(&out.stdout);
    text.split_whitespace().next().map(|s| s.to_string())
}
