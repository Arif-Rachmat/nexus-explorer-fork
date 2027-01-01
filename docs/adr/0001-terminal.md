# 0001 · Supervise each shell and use Alacritty for terminal state

**Status** — Implemented for evaluation. Native Windows and macOS behavior, Wayland and prompt themes remain release gates.

## Why

At 3fea2ac the host retained the slave end, discarded the child handle and joined a potentially blocked reader from the UI. Shell exit and EOF are different events. A retained slave or a descendant can keep the PTY open. The old parser buffered UTF-8 but discarded private modes. The old grid advanced one cell per scalar, and the view flattened styles and rendered all history using fixed dimensions.

Keeping that grid would require building and maintaining a VT emulator. [gpui-terminal at 51f0292](https://github.com/zortax/gpui-terminal/tree/51f0292938876c8da3de03f0139088591e3be518) uses compatible GPUI but documents missing mouse selection and scrollback navigation. Its manifest declares MIT OR Apache-2.0 and adds other PTY, channel and clipboard dependencies. We inspected its manifest and README only. No code was copied.

Use [alacritty_terminal 0.25.1](https://docs.rs/alacritty_terminal/0.25.1/alacritty_terminal/) directly (Apache-2.0, Rust 1.85, default features off) with the existing [portable-pty 0.8.1](https://docs.rs/portable-pty/0.8.1/portable_pty/). Keep the original MIT notice and include dependency licenses and applicable notices when packaging. Six packages were added to the lockfile without upgrading existing packages. Legacy parser/grid exports still serve existing library tests and the palette helper. Retire them separately after reviewing compatibility. Their tests do not validate the active emulator.

## Ownership and failure behavior

- Workspace creates a terminal lazily per tab. Hiding or switching away keeps it alive and drains output. Closing drops the session. Navigation changes only the next launch directory. Never send an implicit command, edit shell startup files or infer an idle prompt from output.
- A fresh worker, bounded input/output queues and one view task belong to each launch. Created → Starting → Running → Exited or Failed. Terminate disconnects input and enters Stopping until the worker finishes. Restart is available only after a terminal state. Restart clears the previous screen. An old worker cannot send to a new queue.
- The worker owns the direct child, drops the parent slave after spawn and reaps the shell before reporting status. On Unix a nonblocking master lets reads, partial writes, resize and cancellation share one worker. An idle wait wakes on input or after 8 ms. Drain available bytes after exit, with a 1 MiB limit for a continuously writing descendant. Windows uses separate synchronous reader and writer threads for ConPTY. Their joins stay on the worker. Closing a shell can interrupt jobs. Detached descendants are not process-tree managed.
- The GPUI task consumes at most eight packets per dispatch. The engine tracks cursor modes, alternate screen, selection and history. Only visible cells are painted at measured positions. The view handles pointer coordinates relative to the painted content and forwards dimensions to both engine and PTY.
- The compatibility target is xterm-256color. This is not full xterm conformance. OSC 52 clipboard access is disabled. User paste strips escape, C1 CSI and NUL, and uses bracketed paste when negotiated. Unbracketed multiline paste can execute commands. Clipboard access requires a user gesture. Input over 1 MiB or a full input queue produces a visible error.

## Validation and remaining work

Run the [terminal checks](../DEVELOPMENT.md#terminal-checks). Confirm actual Windows ConPTY shutdown, macOS PTYs, screen reader behavior, advanced mouse/key modes, IME, font fallback, ligatures and complex emoji sequences before expanding support claims. Current display uses a steady cursor. Profile idle wakeups, output throughput and per-cell shaping before tuning. An optional absolute executable and literal arguments select the shell. Cursor shape defaults to a block. Blinking and restart policy settings remain follow-up work. There is no automatic restart.

To roll back before merge, keep the prior checkout. After integration, revert the terminal changes in reverse dependency order, including the workspace and view changes before the model and dependency. No settings conversion is necessary. Keep baseline fixes independent.
