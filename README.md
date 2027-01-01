# Phantty

Terminal para Linux (Wayland) en un solo binario que fusiona **Blood** (nucleo, GPU via wgpu) y **Rust** (componente enlazado por FFI).

## Que hace

- Ventana Wayland con GPU y transparencia (`background-opacity`).
- Pestanas en la primera fila (`Ctrl+Shift+T/Q`, flechas, `1..9`): muestran el agente en primer plano (`claude`, `pi`, `agy`) o la carpeta (`~`), via el componente Rust.
- Imagenes inline Kitty, barra de scroll auto-ocultable, copiado al seleccionar (`COPIED`), portapapeles, busqueda y recarga de config en vivo.
- Bajo consumo en reposo: 0% CPU medible (despierta por PTY con `watch_fd`), salida sincronizada DEC 2026 y pegado seguro opcional.

## Blood y Rust

- `blood/app/`: la terminal en Blood sobre `blood/pkg/` (paquetes de Blood vendorizados con parches locales).
- `rust/`: staticlib `phantty_rs` enlazada al binario por FFI; lee `/proc` para la etiqueta de cada pestana.

## Compilar

Requisitos: blood 0.0.22, clang 16+, cargo, cabeceras de desarrollo de `wayland-client`, `xcb`, `xkbcommon`, `fontconfig`, `freetype` y `harfbuzz`, y `libwgpu_native.so` (incluida en `blood/pkg/ui/linux/third_party/libs` o en `/usr/local/lib`).

```bash
blood/scripts/build.sh
```

Compila Rust + Blood y instala en `~/.local/bin/phantty`. Tests: `cargo test --manifest-path rust/Cargo.toml` y `blood test` dentro de `blood/`.

## Configuracion

`~/.config/phantty/config` (`clave = valor`, recarga en vivo con `Ctrl+Shift+R`):

```ini
font-family = "OpenMono Nerd"
font-size = 11.25
theme = phantty-default
background-opacity = 0.75
scrollback-limit = 10000
```

CLI: `-e <cmd>`, `--config <ruta>`, `+show-config`, `+list-themes`, `-v`.

## Versiones

SemVer (`MAJOR.MINOR.PATCH`) con tags `vX.Y.Z`. Version actual: `1.1.2`.
