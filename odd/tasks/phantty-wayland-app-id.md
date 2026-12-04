# phantty — Wayland app_id / window matching

Feature: give the phantty window a stable Wayland `app_id` so Niri (and the desktop entry) match it.

## Specs

- **S1** — User request, verbatim: "arregla eso y que lo matchee".
- **S2** — The reported defect being fixed: `niri msg --json windows` lists the phantty window with `app_id = None` (window `pid` correctly matches the phantty process). The window must instead report `app_id = "phantty"`.
- **S3** — `~/.local/share/applications/phantty.desktop` must declare `StartupWMClass=phantty` so a compositor or launcher groups the window with the desktop entry. Existing keys and values stay unchanged; only the new key is added.
- **S4** — No behavior regression: `cargo test` stays fully green, `cargo build --release` stays warning-free, and the installed binary stays identical to `target/release/phantty`.

## Tasks

- T1 — Apply S1-S4: set the winit window name (`"phantty"`) so Wayland publishes `app_id`, add `StartupWMClass=phantty` to the desktop entry, rebuild the release binary, reinstall it to `~/.local/bin/phantty`, relaunch, and prove with real commands that Niri reports `app_id = "phantty"`. Surfaces: `src/main.rs`, `~/.local/share/applications/phantty.desktop` (outside the repo; the writer may edit it directly). No commit (small task).

## Log

- **L1** — User: "arregla eso y que lo matchee" (after the orchestrator reported the `app_id = None` finding and offered the `set_app_id` + `StartupWMClass` fix).
