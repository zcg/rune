//! Guarded live hot-patching loop powered by Dioxus CLI (`dx` 0.7.10) and the embedded AST guard.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;

use crate::CliError;
use crate::config::ResolvedDevConfig;
use crate::dev::mirror::{
    atomic_write, discover_layout, join_posix, mirror_dir_for, sync_mirror,
    touch_bin_entries,
};
use crate::dev::proc::ChildGuard;
use crate::glob;
use crate::guard::{self, GuardOutcome};
use crate::watch::{FileCache, Snapshot, diff_snapshots, scan_sources};

const POLL_INTERVAL: Duration = Duration::from_millis(120);

const RUNE_HOT_PROFILE_CONFIG: &[&str] = &[
    r#"profile.rune-hot.inherits="dev""#,
    "profile.rune-hot.debug=0",
    "profile.rune-hot.incremental=true",
    "profile.rune-hot.package.png.opt-level=3",
    "profile.rune-hot.package.fdeflate.opt-level=3",
];

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChangeDecision {
    Patch { files: Vec<String> },
    WaitForSyntax { file: String, error: String },
    Restart { reason: String },
}

/// Evaluates a snapshot diff against `patch_globs` and the embedded AST guard.
pub fn classify_change(
    crate_key: &str,
    patch_globs: &[String],
    before: &Snapshot,
    after: &Snapshot,
) -> Option<ChangeDecision> {
    let diff = diff_snapshots(before, after);
    if diff.is_empty() {
        return None;
    }

    if !diff.added.is_empty() || !diff.removed.is_empty() {
        let mut names = diff.added;
        names.extend(diff.removed);
        names.sort();
        return Some(ChangeDecision::Restart {
            reason: format!("files added/removed: {}", names.join(", ")),
        });
    }

    let prefix = format!("{}/", crate_key.trim_end_matches('/'));
    let mut non_patchable = Vec::new();
    for key in &diff.modified {
        let is_patchable = key.strip_prefix(&prefix).is_some_and(|rel| {
            rel.ends_with(".rs") && glob::matches_any(rel, patch_globs)
        });
        if !is_patchable {
            non_patchable.push(key.clone());
        }
    }
    if !non_patchable.is_empty() {
        return Some(ChangeDecision::Restart {
            reason: format!("outside --patch globs: {}", non_patchable.join(", ")),
        });
    }

    for key in &diff.modified {
        let old_bytes = before.get(key).map(Vec::as_slice).unwrap_or(&[]);
        let new_bytes = after.get(key).map(Vec::as_slice).unwrap_or(&[]);
        let (Ok(old_src), Ok(new_src)) =
            (std::str::from_utf8(old_bytes), std::str::from_utf8(new_bytes))
        else {
            return Some(ChangeDecision::Restart {
                reason: format!("non-UTF-8 edit in {key}"),
            });
        };
        match guard::check_edit(old_src, new_src) {
            GuardOutcome::Compatible => {}
            GuardOutcome::RestartNeeded => {
                return Some(ChangeDecision::Restart {
                    reason: format!(
                        "{key} (declaration, state schema, signature, startup code, or persistent macro changed)"
                    ),
                });
            }
            GuardOutcome::SyntaxError(err) => {
                return Some(ChangeDecision::WaitForSyntax {
                    file: key.clone(),
                    error: err,
                });
            }
        }
    }

    Some(ChangeDecision::Patch {
        files: diff.modified,
    })
}

/// Returns whether a restart reason names a manifest whose edit can change the feature set.
fn touches_manifest(reason: &str) -> bool {
    reason.contains("Cargo.toml") || reason.contains("Cargo.lock")
}

/// Drops the fingerprints of the Rune crates after a manifest edit.
///
/// `Cargo.toml` and `Cargo.lock` decide which features each crate compiles with, and a feature
/// change is exactly the kind of edit cargo records in a fingerprint. Restarting `dx` alone is
/// not enough here: the mirror keeps its own lock, so the new feature set can miss the rebuild
/// and the app keeps running the previous build (a `segmenter-dictionaries` addition, say, then
/// never takes effect). Removing the Rune crates' fingerprints forces them to recompile while
/// leaving third-party dependencies cached.
fn invalidate_rune_fingerprints(target_dir: &Path) {
    for profile in profile_dirs(target_dir) {
        let build_dir = profile.join("build");
        for entry in std::fs::read_dir(&build_dir).into_iter().flatten().flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_string) else {
                continue;
            };
            if !name.starts_with("rune") {
                continue;
            }
            for unit in std::fs::read_dir(entry.path()).into_iter().flatten().flatten() {
                let unit_path = unit.path();
                // A unit with a sibling `run` directory is a build script; keep it so build
                // scripts are not re-run.
                if !unit_path.join("run").exists() {
                    drop(std::fs::remove_dir_all(unit_path.join("fingerprint")));
                }
            }
        }
    }
}

/// Collects `<target>/<profile>` and `<target>/<triple>/<profile>` directories that exist.
fn profile_dirs(target_dir: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for entry in std::fs::read_dir(target_dir).into_iter().flatten().flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        dirs.push(path.clone());
        for inner in std::fs::read_dir(&path).into_iter().flatten().flatten() {
            if inner.path().is_dir() {
                dirs.push(inner.path());
            }
        }
    }
    dirs
}

/// Quotes one argument so `shell_words::split` reads it back as a single value.
///
/// `dx` re-parses `--cargo-args` with `shell_words`, which strips quotes unless they survive in
/// the string itself.
fn shell_quote(arg: &str) -> String {
    // Only characters that would otherwise change how the string splits or interpolates.
    let needs_quotes = arg.is_empty()
        || arg.chars().any(|c| {
            c.is_whitespace() || matches!(c, '\u{22}' | '\u{5C}' | '\u{24}' | '\u{60}')
        });
    if !needs_quotes {
        return arg.to_string();
    }
    // Backslashes stay as they are; only an embedded quote needs escaping inside quotes.
    let escaped = arg.replace('\u{22}', "\\\"");
    let quote = '\u{22}';
    format!("{quote}{escaped}{quote}")
}

/// Constructs the exact `dx serve` command-line arguments for a guarded Rune hot-patch session.
pub fn build_dx_args(cfg: &ResolvedDevConfig) -> Vec<String> {
    let mut features = vec!["hot".to_string()];
    for f in &cfg.features {
        if f != "hot" && !features.contains(f) {
            features.push(f.clone());
        }
    }

    let mut args = vec![
        "serve".to_string(),
        "--hot-patch".to_string(),
        "--platform".to_string(),
        "server".to_string(),
        "--open".to_string(),
        "false".to_string(),
        // Keep dx's TUI: it draws the build progress list and per-crate `Compiling` lines, and
        // with a cold target dir that build runs for minutes. Its raw-mode teardown is handled
        // by `ChildGuard::stop`, which asks dx to exit the way `ctrl+c` would before falling
        // back to a tree kill and an explicit terminal restore.
        "--interactive".to_string(),
        "true".to_string(),
        "--addr".to_string(),
        "127.0.0.1".to_string(),
        "--port".to_string(),
        cfg.port.to_string(),
        "--package".to_string(),
        cfg.package.clone(),
        "--features".to_string(),
        features.join(","),
        "--profile".to_string(),
        "rune-hot".to_string(),
    ];

    if let Some(bin) = &cfg.bin {
        args.push("--bin".to_string());
        args.push(bin.clone());
    }

    if !cfg.meta.has_hot_profile {
        let mut cargo_args = Vec::new();
        for item in RUNE_HOT_PROFILE_CONFIG {
            cargo_args.push("--config".to_string());
            cargo_args.push((*item).to_string());
        }
        // dx re-splits this with `shell_words`, so each item must keep the quotes a shell would
        // give it. A plain space-join drops the quotes around `inherits="dev"` and cargo rejects
        // the profile with `string values must be quoted, expected literal string`.
        let joined = cargo_args
            .iter()
            .map(|arg| shell_quote(arg))
            .collect::<Vec<_>>()
            .join(" ");
        args.push(format!("--cargo-args={joined}"));
    }

    if !cfg.app_args.is_empty() {
        args.push(format!("--args={}", cfg.app_args.join(" ")));
    }

    args
}

/// Runs the guarded hot-patching loop, automatically rebuilding and relaunching on restart-needed
/// edits.
pub fn run_hot(cfg: &ResolvedDevConfig, dx_path: &Path) -> Result<(), CliError> {
    let mirror_dir = mirror_dir_for(&cfg.meta.manifest_path);
    // `dx` runs from the source mirror, so cargo's own default would put the build inside the
    // mirror and each project would rebuild from scratch under a cache path. Point it at the real
    // crate's `target/` instead: that is where a plain `cargo build` or `dx serve` in the project
    // writes, and it is the one place the hot-patch wrapper's captures are looked for.
    let target_dir = cfg
        .target_dir
        .clone()
        .unwrap_or_else(|| cfg.meta.crate_dir.join("target"));

    println!(
        "rune dev: guarded hot reload for `{}` (port {}, patch: {})",
        cfg.package,
        cfg.port,
        cfg.patch.join(", ")
    );

    let mut cache = FileCache::default();

    loop {
        let layout = discover_layout(&cfg.meta.manifest_path)?;
        let sources = layout.source_entries();
        let mut baseline = scan_sources(&mut cache, &sources).map_err(|err| {
            CliError::new(format!("failed to scan project files: {err}"))
        })?;
        sync_mirror(&mirror_dir, &layout.crate_key, &baseline)?;
        touch_bin_entries(
            &mirror_dir,
            &layout.crate_key,
            &baseline,
            Some(&cfg.package),
            cfg.bin.as_deref(),
        )?;

        // A build writes `Cargo.lock` into the mirror. If the project has none, copy it back:
        // a git dependency without a lock re-resolves its whole graph on every cold start, which
        // is minutes for a Rune app.
        restore_lock_file(&mirror_dir, &layout.crate_key, &cfg.meta.crate_dir);

        let dx_cwd = join_posix(&mirror_dir, &layout.crate_key);
        let dx_args = build_dx_args(cfg);

        let mut cmd = Command::new(dx_path);
        cmd.args(&dx_args)
            .current_dir(&dx_cwd)
            .env("RUSTC_WRAPPER", "")
            .env("CARGO_INCREMENTAL", "1")
            .env("CARGO_BUILD_JOBS", cfg.jobs.to_string())
            .env("RUNE_DEV_GUARDED", "1")
            .env("RUNE_HOT", "1");
        cmd.env("CARGO_TARGET_DIR", &target_dir);

        let mut child = ChildGuard::spawn(&mut cmd).map_err(|err| {
            CliError::new(format!(
                "failed to start {}: {err}",
                dx_path.display()
            ))
        })?;

        let mut last_syntax_notice: Option<String> = None;

        loop {
            if let Some(status) = child
                .try_wait()
                .map_err(|err| CliError::new(format!("failed waiting on dx: {err}")))?
            {
                if status.success() {
                    return Ok(());
                }
                return Err(CliError::with_code(
                    format!("dx exited with status {}", status.code().unwrap_or(1)),
                    status.code().unwrap_or(1),
                ));
            }

            thread::sleep(POLL_INTERVAL);

            let current_sources = layout.source_entries();
            let Ok(current) = scan_sources(&mut cache, &current_sources) else {
                // An editor is mid-save; retry on the next tick.
                continue;
            };

            let Some(decision) =
                classify_change(&layout.crate_key, &cfg.patch, &baseline, &current)
            else {
                continue;
            };

            match decision {
                ChangeDecision::Patch { files } => {
                    last_syntax_notice = None;
                    for key in &files {
                        if let Some(bytes) = current.get(key) {
                            let dest = join_posix(&mirror_dir, key);
                            atomic_write(&dest, bytes)?;
                        }
                    }
                    baseline = current;
                    println!("rune dev: patched {}", files.join(", "));
                }
                ChangeDecision::WaitForSyntax { file, error } => {
                    let msg = format!("{file}: {error}");
                    if last_syntax_notice.as_deref() != Some(msg.as_str()) {
                        eprintln!("rune dev: edit not ready in {file}: {error}");
                        last_syntax_notice = Some(msg);
                    }
                }
                ChangeDecision::Restart { reason } => {
                    println!("rune dev: restart needed: {reason}");
                    println!("rune dev: rebuilding and relaunching...");
                    // A manifest edit can change which features every crate compiles with,
                    // and the mirror's own lock would otherwise let cargo reuse the previous
                    // build. Invalidate the Rune crates so the new feature set takes effect.
                    if touches_manifest(&reason) {
                        invalidate_rune_fingerprints(&target_dir);
                    }
                    child.stop();
                    break;
                }
            }
        }
    }
}

/// Copies a `Cargo.lock` the build wrote in the mirror back into the project.
///
/// Only when the project has no lock of its own: an existing one is the user's, and overwriting
/// it would change versions they pinned. Mirrors are throwaway, so this is the only file worth
/// bringing back.
fn restore_lock_file(mirror_dir: &Path, crate_key: &str, crate_dir: &Path) {
    let dest = crate_dir.join("Cargo.lock");
    if dest.exists() {
        return;
    }
    let src = join_posix(&join_posix(mirror_dir, crate_key), "Cargo.lock");
    if !src.is_file() {
        return;
    }
    if let Ok(bytes) = std::fs::read(&src) {
        drop(std::fs::write(&dest, bytes));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_edits_are_recognised_by_their_restart_reason() {
        assert!(touches_manifest("outside --patch globs: external/app/Cargo.toml"));
        assert!(touches_manifest("files added/removed: external/app/Cargo.lock"));
        assert!(!touches_manifest(
            "outside --patch globs: external/app/src/view.rs"
        ));
    }

    #[test]
    fn invalidating_keeps_third_party_fingerprints() {
        let root = std::env::temp_dir().join(format!(
            "rune-cli-fingerprints-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let profile = root.join("x86_64-pc-windows-msvc").join("rune-hot");
        for name in ["rune-text", "wgpu"] {
            let unit = profile.join("build").join(name).join("abc");
            std::fs::create_dir_all(unit.join("fingerprint")).unwrap();
        }

        invalidate_rune_fingerprints(&root);

        assert!(
            !profile
                .join("build/rune-text/abc/fingerprint")
                .exists(),
            "a Rune crate must lose its fingerprint"
        );
        assert!(
            profile.join("build/wgpu/abc/fingerprint").exists(),
            "a third-party crate must keep its fingerprint"
        );
        drop(std::fs::remove_dir_all(&root));
    }
    #[test]
    fn restores_a_lock_only_when_the_project_has_none() {
        let root = std::env::temp_dir().join(format!(
            "rune-cli-lock-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let mirror = root.join("mirror");
        let crate_dir = root.join("app");
        std::fs::create_dir_all(mirror.join("app")).unwrap();
        std::fs::create_dir_all(&crate_dir).unwrap();
        std::fs::write(mirror.join("app").join("Cargo.lock"), b"generated").unwrap();

        restore_lock_file(&mirror, "app", &crate_dir);
        assert_eq!(
            std::fs::read(crate_dir.join("Cargo.lock")).unwrap(),
            b"generated",
            "a project without a lock receives the one the build made"
        );

        // An existing lock is the user's: pinning versions is the point of it.
        std::fs::write(crate_dir.join("Cargo.lock"), b"mine").unwrap();
        std::fs::write(mirror.join("app").join("Cargo.lock"), b"generated").unwrap();
        restore_lock_file(&mirror, "app", &crate_dir);
        assert_eq!(std::fs::read(crate_dir.join("Cargo.lock")).unwrap(), b"mine");

        drop(std::fs::remove_dir_all(&root));
    }
}
