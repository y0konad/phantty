# Phantty

Terminal emulator ultraligero en Rust, diseñado para consumir **0.0% de CPU en reposo** y **mínima RAM** (~10-20 MB RSS).

## Por qué consume tan pocos recursos
- **0% CPU en reposo**: `winit` con `ControlFlow::Wait` + hilo lector de PTY bloqueado en `libc::poll` del kernel (sin timers ni bucles activos).
- **Sin overhead de drivers GPU**: renderizado nativo por framebuffer `softbuffer` (Wayland `wl_shm` / X11 MIT-SHM), evitando los 60-150 MB extra de Mesa/OpenGL/Vulkan.
- **Parser VT100 sin asignaciones**: usa `vte`, un parser de máquina de estados diferencial que no asigna memoria por byte procesado.
- **Celdas compactas y caché de glifos acotada**: `ab_glyph` + `memmap2` rasterizan solo los glifos usados con `fc-match` y escala estándar 96 DPI.
- **Sincronización sin parpadeo (DEC Mode 2026 + DECRQM)**: agrupa actualizaciones atómicas de apps TUI modernas (Neovim, Helix, Zellij) con timeout de seguridad.
- **Binario release optimizado**: `opt-level = 3`, `lto = "fat"`, `strip = true`.

## Uso

```bash
# Abrir terminal
phantty

# Listar temas incluidos
phantty +list-themes

# Ver configuración efectiva
phantty +show-config

# Ejecutar un comando directamente
phantty -e htop
```

## Configuración (`~/.config/phantty/config`)

Sintaxis propia `key = value` de Phantty:

```ini
font-family = "JetBrainsMono Nerd Font Mono"
font-size = 14
theme = phantty-default
background-opacity = 0.75
# Otros temas: catppuccin-mocha, tokyo-night, gruvbox-dark, dracula, nord
cursor-style = block
window-padding-x = 8
window-padding-y = 8
scrollback-limit = 10000
```

## Atajos de teclado
- `Ctrl + Shift + T`: Abrir una ventana nueva (pestaña) con su propia shell
- `Ctrl + Shift + Q`: Cerrar la ventana activa; el foco pasa a la vecina
- `Ctrl + Shift + →` / `Ctrl + Shift + ←`: Ventana siguiente / anterior
- `Ctrl + Shift + 1..9`: Saltar a la ventana N
- Seleccionar con el mouse (arrastrar / doble clic / triple clic): Copia automáticamente y muestra `Copied` arriba a la derecha (también ante copias OSC 52 desde `pi`, `opencode`, `nvim`)
- `Ctrl + Shift + C` / `Ctrl + Shift + V`: Copiar / Pegar
- `Ctrl + =` / `Ctrl + -` / `Ctrl + 0`: Aumentar / Reducir / Restablecer tamaño de fuente
- `Shift + RePág` / `Shift + AvPág`: Navegar por el historial (scrollback)
- `Ctrl + Shift + R`: Recargar configuración en caliente
- Doble clic / Triple clic: Seleccionar palabra / línea

Cada pestaña muestra lo que corre en ella: `claude` (naranja), `pi` (rosa), `agy` (azul) o, para cualquier otra cosa, el nombre de la carpeta actual (`~` para el home), con un color propio por ventana.
