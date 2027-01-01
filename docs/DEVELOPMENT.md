# Development and validation

Work from the repository root. Use a short branch from the reviewed base and record the output of `git rev-parse HEAD`, `git status -sb` and `rustc -Vv`. Keep unrelated upgrades, generated files and bulk formatting separate. Use a separate branch to bring in upstream changes. Preserve the MIT notice. Every change needs a review, test evidence, limitations and a rollback plan. Revert dependent commits newest first. Never force-push shared history.

## Build

Use rustup with the repository's `rust-toolchain.toml`. The pinned compiler is the supported development baseline, not a claim about the oldest possible compiler. The old Rust 1.75 declaration predates the lockfile v4 and dependencies including home 0.5.12 (requires 1.88). GPUI, adabraka-ui and portable-pty are pinned to the versions this fork integrates. Review changes to these and Cargo.lock together.

- Linux needs a C toolchain, pkg-config and the development packages in [CI](../.github/workflows/ci.yml). To display the application, use an authorized X11 or Wayland session and a working Vulkan driver. Software Vulkan is suitable for smoke tests only.
- macOS needs Xcode Command Line Tools. Windows needs the MSVC Rust target, Visual Studio C++ build tools and Windows SDK. Use native runners for terminal tests.

Build with `cargo build --locked`. Launch with `cargo run --locked` from the checkout so the filesystem asset loader finds `assets/`. Use an isolated account or disposable profile for GUI checks. Keep production data, credentials, shell startup files and real disks out of test fixtures.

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
    "font_family": "JetBrains Mono",
    "font_size": 13,
    "line_height": 1.4,
    "scrollback": 10000
  }
}
```

Use a monospaced family with the glyphs your prompt needs. Size is in logical pixels (8–48), line height is a multiplier (1–3, at least the font height) and history is capped at 100,000 rows. On Unix an absolute `SHELL` pointing to a file takes precedence over the account shell. Windows uses the system command interpreter.

## Current evidence

On the Phase 00 branch, the locked all-target build passed on Debian 13 x86-64 with Rust 1.92.0. The local run executed 777 library and 12 integration tests with no failures or ignored tests. Focused rustfmt checks passed for the PTY, engine, terminal view and search tests. Repository-wide formatting still reports differences in 98 Rust files, and strict Clippy fails. Keep cleanup separate from behavior changes.

X11 with software Vulkan showed colored text, a 13×113 PTY, retained final output and status 7, mouse restart, unchanged pending input during directory navigation, and Zsh exit, Enter restart and Ctrl+D. The manual smoke run preceded the final synchronized-update timer change. The PTY module and its tests also type-checked in isolation for x86_64-pc-windows-msvc and aarch64-apple-darwin. These checks do not cover native execution or full application builds on those platforms. Wayland, themed prompts, hardware performance and packaged installations remain unverified.
