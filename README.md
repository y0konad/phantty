# Phantty

Emulador de terminal ultraligero en Rust para Linux (Wayland / X11), pensado para **0.0% de CPU en reposo**, **mínima RAM** y alta fluidez sin dependencias de GPU.

## Qué trae

- **Pestañas inteligentes**: barra integrada en la primera fila; muestra automáticamente el agente en primer plano (`claude`, `pi`, `agy`) o la carpeta actual (`~` para home) con color por ventana.
- **Imágenes inline**: protocolos **Kitty Graphics** (`a=T/t/p/d/q`, recortes y caché por ID) e **iTerm2** (`OSC 1337`) con renderizado parcial para no penalizar el teclado.
- **Transparencia real en Wayland**: superficie nativa `wl_shm` ARGB8888 con fondo translúcido y texto/imágenes 100% opacos.
- **Animaciones sin parpadeo**: soporte completo de **DEC Mode 2026** (salida sincronizada), coalescing de frames TUI, TrueColor 24-bit, `OSC 10/11`, `OSC 52` (portapapeles), `OSC 133` (tinte de comando por código de salida) y `CSI REP`.
- **Reflow seguro**: preserva el historial y el prompt intacto al redimensionar la ventana.
- **Copiado inmediato**: seleccionar con mouse copia automáticamente (con aviso `COPIED` arriba a la derecha).

## Por qué consume tan poco

- **0% CPU en reposo**: `winit` duerme en el kernel (`ControlFlow::Wait`) y cada PTY usa un hilo bloqueado en `poll(-1)` sin timers activos; los frames sin cambios y las pestañas ocultas hacen `0` commits.
- **Sin drivers GPU**: renderizado directo por CPU a `wl_shm` / `softbuffer`, evitando los ~60–150 MB extra de Mesa/OpenGL/Vulkan.
- **Renderizado incremental + SWAR**: solo repinta las bandas modificadas (~50 µs por fila a 1080p), mezcla ARGB en paralelo sin divisiones y usa caché ASCII directa `O(1)` más fuentes mmap bajo demanda (`ab_glyph` + `memmap2`).
- **Memoria compacta y acotada**: celdas empaquetadas en 12 bytes, scrollback recortado sin espacios vacíos al final, buffers SHM que devuelven RAM al reducir la ventana y limpieza inmediata de hilos/procesos al cerrar pestañas.

## Compilar e instalar

```bash
cargo build --release
install -Dm755 target/release/phantty ~/.local/bin/phantty
```

Comandos útiles: `phantty +list-themes` · `phantty +show-config` · `phantty --config <ruta>` · `phantty -e <cmd>`

## Configúralo a tu modo (`~/.config/phantty/config`)

Archivo plano `clave = valor` (recarga en vivo con `Ctrl+Shift+R`):

```ini
font-family = "JetBrainsMono Nerd Font Mono"
font-size = 14
line-trim = 0              # recorta 0..8 px del margen superior de la celda

theme = phantty-default    # catppuccin-mocha, tokyo-night, gruvbox-dark, dracula, nord
background = #000000
background-opacity = 0.75  # 0.0..1.0 o porcentaje (ej. 85%)
foreground = #ffffff
cursor-color = #ffffff
cursor-style = block       # block | bar | underline
# palette = 0=#1d1f21      # personaliza colores 0..15

window-width = 960
window-height = 600
window-padding-x = 8
window-padding-y = 8
scrollback-limit = 10000
shell = /bin/bash
```

## Atajos

| Atajo | Acción |
|---|---|
| `Ctrl+Shift+T` / `Q` | Nueva pestaña / cerrar pestaña |
| `Ctrl+Shift+←` / `→` / `1..9` | Cambiar o saltar de pestaña |
| `Ctrl+Shift+C` / `V` / `A` | Copiar selección / pegar / copiar todo |
| `Ctrl+=` / `-` / `0` | Zoom de fuente (+ / - / restablecer) |
| `Shift+RePág` / `AvPág` | Navegar el scrollback |
| `Ctrl+Shift+R` | Recargar configuración en vivo |
