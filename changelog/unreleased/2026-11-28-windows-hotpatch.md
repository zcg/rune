- **`rune dev` uses live patching on Windows and survives a manual rebuild.** `DevMode::Auto` no
  longer short-circuits to watch-and-restart when `dx` is installed: the platform check is gone, so
  Windows follows the same path as macOS and Linux (`--mode restart` still forces the old
  behaviour). The target dir now defaults to the app's own `target/` instead of a cache directory
  under the user profile; pointing `CARGO_TARGET_DIR` outside the crate made `dx` scope its
  captured rustc args per workspace, and the hot-patch replay read an empty capture and failed
  with `Missing rustc capture`. Two smaller fixes came out of the same work: `--cargo-args` is now
  quoted per shell rules (an unquoted `inherits="dev"` made cargo reject the profile), and an edit
  to `Cargo.toml` or `Cargo.lock` drops the Rune crates' fingerprints so a new feature set actually
  recompiles rather than silently reusing the previous build.
- **Stopping `dx` restores the terminal.** `dx serve` drives a full-screen TUI, so it holds the
  terminal in raw mode on the alternate screen. `taskkill /F` skipped its teardown and left the
  terminal unusable. The child now runs in its own process group and gets a real ctrl+c
  (`GenerateConsoleCtrlEvent` on Windows, `kill -INT` elsewhere), with an ANSI restore written
  afterwards as a backstop.
