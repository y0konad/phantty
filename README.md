# Phantty

Emulador de terminal para Linux (Wayland) en un solo binario: nucleo en Blood (GPU via wgpu, con los paquetes de Blood vendorizados en `blood/pkg/`) y un componente en Rust (`rust/`, staticlib enlazada por FFI).

## Hecho en Blood (1.1.0)

El codigo propio del terminal vive en `blood/app/` (`main.blood` + `config.blood`) sobre `blood/pkg/` (`ui`, `ui.terminal`, `vt`, `pty`, con parches locales):

- Ventana Wayland con renderizado GPU y transparencia de fondo (`background-opacity`).
- Pestanas en la primera fila: nueva/cerrar, cambio con flechas o 1..9, nombre del agente o carpeta activa.
- Imagenes inline con Kitty Graphics (carga, reuso por ID, borrado con ED/clear), barra de scroll auto-ocultable.
- Bucle dirigido por eventos: despierta por PTY (`watch_fd`), 0% de CPU medible en reposo (poll de 500 ms), salida sincronizada DEC 2026, pegado seguro (`confirm-paste`, apagado por defecto).
- Copiado al seleccionar con aviso `COPIED`, portapapeles, barra de busqueda y recarga de config en vivo.

## Hecho en Rust (mismo binario)

- `rust/` compila `phantty_rs_tab_label`: lee `/proc` del proceso en primer plano del PTY y devuelve el agente (`claude`, `pi`, `agy`) o la carpeta actual (`~` para home).
- `blood/scripts/build.sh` compila la staticlib Rust y Blood la enlaza (`blood/app/package.blood`); el bucle de eventos la llama solo tras actividad, como maximo cada 200 ms.
- Tests propios: `cargo test --manifest-path rust/Cargo.toml`.

## Compilar y ejecutar

Requisitos: blood 0.0.22, clang 16+, toolchain de Rust (cargo), cabeceras de desarrollo de `wayland-client`, `xcb`, `xkbcommon`, `fontconfig`, `freetype` y `harfbuzz`, y `libwgpu_native.so` (vendorizada en `blood/pkg/ui/linux/third_party/libs` o instalada en `/usr/local/lib`).

```bash
blood/scripts/build.sh
```

Compila Rust + Blood e instala el binario unico en `~/.local/bin/phantty` (podes pasar otra ruta como argumento). Si la libreria no esta en `/usr/local/lib`:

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

SemVer desde `1.0.0`: `MAJOR` cambios incompatibles o de arquitectura, `MINOR` funciones nuevas compatibles y `PATCH` correcciones y rendimiento. Cada version lleva su tag `vX.Y.Z`. `1.1.0` suma el componente Rust enlazado al binario Blood y las etiquetas inteligentes de pestana.
