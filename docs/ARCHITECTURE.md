# Architecture and platform status

The application is a native Rust/GPUI file manager. Preserve recoverability and data integrity before optimizing for speed. Avoid relying on a distribution, desktop, shell, font or privileged daemon. Prefer existing platform conventions and tested protocol libraries.

| Boundary | Current code and constraints |
|---|---|
| Presentation | `src/views` owns GPUI input, layout and painting. Keep OS calls out of views. |
| Coordination | `src/app/workspace.rs` owns tabs, active path and per-tab views. `src/main.rs` wires the runtime, settings and window restoration. |
| Domain and I/O | `src/models` owns state and operations. `src/io` handles traversal and batching. Workspace still receives batches and joins traversal on the UI thread. Move that work off-thread with stale-request checks before claiming latency guarantees. |
| OS integration | Extend `models/platform_adapter.rs`, `models/device_monitor*` and `io/platform/` where appropriate. Detect optional capabilities and report unavailable, denied and failed operations separately. |
| Settings and resources | Migrate existing JSON via serde defaults. The asset loader serves internal SVGs from rust-embed and probes bundle resources, executable siblings and the working directory for other assets. Internal SVGs and desktop icons have different deployment requirements. |

The verified starting point is Debian 13 x86-64 with X11 and Mesa software Vulkan. Arch/Hyprland is the first physical Wayland target. Other Linux desktops, macOS, Windows 10/11, ARM64, hardware acceleration and installed packages require native evidence. A CI definition is not a support guarantee.

## Roadmap

| Phase | Acceptance gate |
|---|---|
| 00 Foundation | Reproducible locked builds and tests, documented baseline, workflow review. [Development](DEVELOPMENT.md) tracks the checks. |
| 03–04 Terminal, advanced in priority | Supervised shell lifecycle and a tested terminal engine, followed by shell/theme, selection, input and native-platform validation. |
| 01 Distribution | Embed essential SVGs. Verify arbitrary launch directories, user and system installs, symlinks, complete staged updates and rollback without touching unmanaged files. |
| 02 Platform contracts | Consolidate existing adapters around capabilities, asynchronous work and explicit failures. |
| 05 Storage | Reconcile udev and mountinfo by major/minor and multiple mounts. Support optional UDisks2, unmounted devices, hotplug and unknown capacity. Use native Windows and macOS adapters. Check fixtures first, then safe media and permission failures. |
| 06 Filesystem | Fault-inject interrupted copies, cross-device moves, collisions, links, unusual paths, full disks, archive traversal and recovery in disposable directories. |
| 07–08 Desktop and accessibility | Verify open-with, XDG/portal and native shell integration, clipboard, keyboard access, settings migration and assistive technology. |
| 09 Performance | Profile frame times, memory, traversal and input latency under named workloads. 16.7/8.3 ms frame budgets and 16 ms input latency remain targets. |
| 10 Readiness | Verify native builds, signed package contents, recovery and documentation before owner-approved publication. |

## Storage and extraction boundaries

Linux SMART queries resolve the cached mount through its kernel device number and sysfs partition parent. The adapter exposes an on-demand synchronous read. Keep it off the UI thread. Unavailable data may return `None`. The reader does not elevate privileges or infer good health from an online disk. Device identity across remounts, process timeouts, real media and permission reporting still require validation.

ZIP, tar.gz and 7z bulk extraction reject rooted paths, parent components and existing symbolic links in entry paths. ZIP and 7z files are staged beside their destination and published individually after successful decoding. Replacements use new file metadata and require space for a temporary copy. Use a private destination. Path checks alone do not guarantee containment during concurrent filesystem changes, prevent hard-link aliasing or provide decompression limits. Extraction is not transactional.
