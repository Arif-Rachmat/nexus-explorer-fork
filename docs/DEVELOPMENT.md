# Development and validation

Work from the repository root. Use a short branch from the reviewed base and record the output of `git rev-parse HEAD`, `git status -sb` and `rustc -Vv`. Keep unrelated upgrades, generated files and bulk formatting separate. Use a separate branch to bring in upstream changes. Preserve the MIT notice. Every change needs a review, test evidence, limitations and a rollback plan. Revert dependent commits newest first. Never force-push shared history.

## Build

Use rustup with the repository's `rust-toolchain.toml`. The pinned compiler is the supported development baseline, not a claim about the oldest possible compiler. The old Rust 1.75 declaration predates the lockfile v4 and dependencies including home 0.5.12 (requires 1.88). GPUI, adabraka-ui and portable-pty are pinned to the versions this fork integrates. Review changes to these and Cargo.lock together.

- Linux needs a C toolchain, pkg-config and the development packages in [CI](../.github/workflows/ci.yml). To display the application, use an authorized X11 or Wayland session and a working Vulkan driver. Software Vulkan is suitable for smoke tests only.
- macOS needs Xcode Command Line Tools. Windows needs the MSVC Rust target, Visual Studio C++ build tools and Windows SDK. Use native runners for terminal tests.

Build with `cargo build --locked`. Launch with `cargo run --locked`. Internal SVG icons are embedded in debug and release builds. Staging the desktop launcher and application icon is a separate packaging step. Use an isolated account or disposable profile for GUI checks. Keep production data, credentials, shell startup files and real disks out of test fixtures.

## Checks

```sh
cargo build --locked --all-targets
cargo test --locked --all-targets
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
```

Read each result separately. The binary links the same library as the integration suite. A binary harness reporting zero tests is normal only when the library and integration suites actually ran. Run `cargo test --locked --lib` and `cargo test --locked --test smart_folders_integration` to isolate failures. Keep proptest regression seeds for real failures. Use bounded waits for asynchronous assertions. Never make tests pass by reducing their assertions.

**Baseline at 3fea2ac on Debian 13 x86-64.** The debug build and 12 smart-folder tests passed. All-target tests failed to compile because test builds excluded WindowManager. The library failed the whole-disk NVMe case and intermittently failed the injected search property. Formatting had extensive pre-existing drift. With the foundation changes and Rust 1.92.0 the first clean all-target run passed 773 library and 12 integration tests. The format job remains independent and strict. Clippy is advisory while inherited warnings are addressed.

## Automation audit

| Workflow | Trigger and boundary |
|---|---|
| ci.yml | PRs and pushes targeting main/master. Read-only contents, locked builds and tests on three native operating systems. Inspect the job logs before claiming a pass. |
| build.yml | Main/master pushes or manual dispatch. Inherited artifact builds use floating stable, unlocked commands and hardcoded bundle metadata. Artifacts are unverified. |
| version-bump.yml | Manual, contents write. Pushes main and tags. Do not dispatch. |
| release.yml | Version tags or dispatch. Writes releases and references Apple signing, keychain and notarization credentials. Linux packaging can omit internal icons. |
| update-homebrew.yml | Published release or dispatch. Fetches upstream DMGs and pushes formula updates. Unsuitable for this fork. |

Keep release paths dormant. Before any release, require explicit owner approval, review trigger and token scope, replace upstream destinations and unsafe input interpolation, lock builds, verify signing credentials privately, and test archives and rollback. No permission or secret settings are implied by workflow files.

## Terminal checks

See [the design decision](adr/0001-terminal.md) for process ownership, limitations and rollback.

```sh
cargo test --locked --lib models::pty_service
cargo test --locked --lib models::terminal_engine
cargo test --locked --lib views::terminal
cargo test --locked --lib terminal_settings_are_backwards_compatible
```

The Unix stress test starts 100 disposable shells, waits for each result and checks that no direct child remains waitable. It does not measure memory or prove that all descendants exited. The headless fixtures cover split UTF-8, CJK, emoji, combining marks, color, style, history, selection, private modes, synchronized updates, replies and clipboard policy.

For a manual run, launch from the checkout under a clean profile. Use native runner results for each OS and record shell version, display server, font and renderer.

1. Open the toolbar terminal or **Open Terminal Here**. On a POSIX shell, run `printf '\033[1;31mred\033[0m normal\n'`, then `stty size`. Resize the panel and compare the new size.
2. Type `echo pending` without Enter. Navigate to a different folder. Confirm input is unchanged. Hide and reopen the panel. Run `pwd` and compare the next launch directory in the header.
3. Run `echo final; exit 7`. Confirm output and status persist. Restart and check `pwd`. Repeat with normal exit, Ctrl+D and Terminate. Interrupt a foreground command with Ctrl+C. Open two tabs and verify independent prompts and process cleanup after each kind of tab close. On Windows use `echo final & exit 7` in CMD.
4. Check wheel and Shift+PageUp/PageDown, drag selection, Ctrl+Shift+C/V or Command+C/V, multiline paste into an editor and alternate-screen restoration. Use Shift to select locally during mouse reporting. Compare with Neovim, tmux, btop and fzf.
5. Verify themed prompts on Wayland and X11 using an existing Oh My Zsh, Powerlevel10k or Starship profile with and without the preferred font. Record missing glyphs separately from cursor alignment errors. Do not alter a user's profile to run the test.

The optional `terminal` object in `nexus-explorer/settings.json` under the platform config directory defaults to the following values. Existing files may omit any of these fields. Restart the app to apply changes.

```json
{
  "terminal": {
    "shell": null,
    "shell_args": [],
    "cursor": "block",
    "font_family": "JetBrains Mono",
    "font_size": 13,
    "line_height": 1.4,
    "scrollback": 10000
  }
}
```

Use a monospaced family with the glyphs your prompt needs. Size is in logical pixels (8–48), line height is a multiplier (1–3, at least the font height) and history is capped at 100,000 rows. On Unix an absolute `SHELL` pointing to a file takes precedence over the account shell. Windows uses the system command interpreter.

Set `shell` to an absolute executable path and `shell_args` to an array of literal strings. For example, use `"/bin/zsh"` and `["-l"]` on a system with Zsh at that path. Arguments require an explicit executable. Select `block`, `beam` or `underline` for the steady cursor. Applications can override its shape. Treat the settings file as trusted executable configuration.

With the terminal focused, Ctrl+Shift+F6 moves focus to the header action. Enter or Space activates it. Escape or Tab returns to the shell. Test with a disposable session because Terminate interrupts active work.

## Regression checks and release gates

Run `cargo test --locked --lib sustained_output -- --nocapture` to time 384 KiB of styled Unicode text in a headless engine and check history eviction. Compare like build profiles on the same hardware. Measure GUI responsiveness separately. Use `cargo test --locked --bin nexus-explorer` for an empty installation directory fixture.

Before release, check the native matrix at the exact candidate commit. Verify Wayland, X11, macOS and Windows with real keyboards, screen readers, themed prompts, hardware rendering and staged installs from arbitrary working directories. Confirm rollback and data recovery using disposable files. No signing or publication is implied by a successful test run.
