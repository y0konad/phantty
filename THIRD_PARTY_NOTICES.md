# Third-party notices

Phantty vendors third-party code under `blood/pkg/` so the Blood workspace builds offline and reproducibly:

- **Blood official packages** (`ui`, `ui.terminal`, `vt`, `pty`, `abi`, `http`, `image`, `schedule`, `tokens`, `tls`, ...) from https://github.com/anomalyco/blood, toolchain 0.0.22. See the upstream repository for their license and copyright notices.
- **wgpu-native** headers and `libwgpu_native.so` under `blood/pkg/ui/linux/third_party/` from https://github.com/gfx-rs/wgpu-native (MIT / Apache-2.0).
- **Wayland protocol** generated headers under `blood/pkg/ui/linux/` and `third_party/` follow their upstream Wayland / wlroots licenses.

Those files keep their original copyright and license; Phantty's own code under `blood/app/` and `blood/scripts/` is MIT (see `LICENSE`).
