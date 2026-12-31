# Phantty

Emulador de terminal para Linux (Wayland) escrito en Blood (GPU via wgpu) sobre los paquetes de Blood vendorizados en `blood/pkg/`. La version original en Rust (CPU, sin GPU) queda en el tag `v0.1.0-rust`.

## Hecho en Blood (1.0.1)

Todo el codigo propio del terminal vive en `blood/app/` (`main.blood` + `config.blood`) sobre los paquetes vendorizados de `blood/pkg/` (`ui`, `ui.terminal`, `vt`, `pty`, con parches locales):

- Ventana Wayland con renderizado GPU y transparencia de fondo (`background-opacity`).
- Pestanas en la primera fila: nueva/cerrar, cambio con flechas o 1..9, titulo de la carpeta o del proceso.
- Imagenes inline con Kitty Graphics (carga, reuso por ID, borrado con ED/clear), barra de scroll auto-ocultable.
- Bucle dirigido por eventos: despierta por PTY (`watch_fd`), 0% de CPU medible en reposo (poll de 500 ms), salida sincronizada DEC 2026, pegado seguro (`confirm-paste`, apagado por defecto).
- Copiado al seleccionar con aviso `COPIED`, portapapeles, barra de busqueda, recarga de config en vivo y cache del ultimo tamano de ventana.

## Hecho en Rust (legado, tag `v0.1.0-rust`)

La version 0.1.0 (`git checkout v0.1.0-rust`, `cargo build --release`) es el emulador CPU original con `wl_shm`/`softbuffer`, 0% CPU en reposo (~31 MB RSS), render SWAR incremental, imagenes Kitty + iTerm2, OSC 52/133, zoom de fuente y scrollback con teclado. Se conserva como referencia y para comparar rendimiento.

## Compilar y ejecutar (Blood)

Requisitos: blood 0.0.22, clang 16+, cabeceras de desarrollo de `wayland-client`, `xcb`, `xkbcommon`, `fontconfig`, `freetype` y `harfbuzz`, y `libwgpu_native.so` (vendorizada en `blood/pkg/ui/linux/third_party/libs` o instalada en `/usr/local/lib`).

```bash
blood/scripts/build.sh
```

Compila e instala en `~/.local/bin/phantty` (podes pasar otra ruta como argumento). Si la libreria no esta en `/usr/local/lib`:

```bash
LD_LIBRARY_PATH="$PWD/blood/pkg/ui/linux/third_party/libs" ~/.local/bin/phantty
```

CLI: `-e <cmd>`, `--config <ruta>`, `+show-config`, `+list-themes`, `-v`, `-h`.

## Configuracion (`~/.config/phantty/config`)

Archivo plano `clave = valor` (recarga en vivo con `Ctrl+Shift+R`):

```ini
font-family = "OpenMono Nerd"
font-size = 11.25
theme = phantty-default    # phantty-default | phantty-light
background = #000000
foreground = #ffffff
background-opacity = 0.75
window-width = 960
window-height = 600
scrollback-limit = 10000
confirm-paste = false
```

Tambien acepta `cursor-color`, `selection-background`, `palette = N=#rrggbb`, `window-padding-x/y` y `shell`. El ultimo tamano se recuerda en `~/.cache/phantty/last-size` y pisa `window-width`/`window-height` al arrancar.

## Atajos

- `Ctrl+Shift+T` / `Q`: nueva pestana / cerrar pestana
- `Ctrl+Shift+Izq` / `Der` / `1..9`: cambiar de pestana
- `Ctrl+Shift+C` / `V` / `A` / `F`: copiar / pegar / copiar todo / buscar
- `Ctrl+Shift+R`: recargar configuracion

## Versiones

SemVer desde `1.0.0`: `MAJOR` cambios incompatibles o de arquitectura, `MINOR` funciones nuevas compatibles y `PATCH` correcciones y rendimiento. Cada version lleva su tag `vX.Y.Z`.
