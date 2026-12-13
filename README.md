# hypr-desk

> **Archived — 2026-12-13**
>
> This project is no longer maintained. I no longer use Hyprland, and without
> hypr-peek the desktop-icons workflow this was built around no longer works
> for me. The code and release history remain available for reference.

> **Personal project, written with AI.** The code was written by AI coding
> agents under my direction. I set the requirements, supervised the work, and
> tested the result on my own desktop. I use it daily and share it because
> others may find it useful.
>
> This is not a product, and it is not intended for production or critical
> systems. Use it at your own risk.

hypr-desk draws desktop icons on a Wayland layer surface. I built it for my own
Hyprland + Noctalia + Luciole setup and share it in case it is useful to others
who want desktop icons without giving up their compositor.

## Status

`0.7.1` — drag-preview and cleanup release, built and tested on the setup
described below. Other wlr-layer-shell compositors may work, but they are not
supported.

## Tested on

- CachyOS/Arch Linux
- Hyprland 0.57.2
- GTK 4.24.2
- Noctalia shell
- Luciole file manager
- one `eDP-1` display at 1920x1200, scale factor 1

**Not tested:** fractional scaling, physical multi-monitor hotplug, screen
readers, or desktops other than mine. Expect rough edges if your setup differs.

## Performance

Measured on the setup above with the 0.7.1 release build:

- Idle CPU: **0.00%** in repeated 5-second samples (a 10-second sample can show
  a single scheduler tick).
- Resident memory: about **77 MB** at idle.
- No periodic icon-theme or layout polling. Icon-theme updates use a filesystem
  monitor, and blur or rename layout work only runs while those surfaces are
  visible.
- Quick Look peaks around 100 MB while stepping through large images and returns
  to about 80 MB after closing. Preview decodes use one allocator arena, bypass
  the shared thumbnail cache, and are trimmed on close.
- A release-mode synthetic layout benchmark at 1,000 items completes the pure
  assignment/order pass in about 0.5 ms; widget creation is limited to the
  visible page.
- Automatic cleanup and sort-direction checks only run on filesystem-change
  notifications; idle behavior is unchanged.
- The release build passes 36 tests, `cargo fmt --check`, and a clean
  `cargo clippy --all-targets --locked -- -D warnings`.

## What this is

- A desktop-icons layer for Hyprland and wlr-layer-shell, built for my
  own setup and shared because others may find it useful.
- A practical way to keep files, folders, launchers, thumbnails, drag-and-drop,
  and Noctalia theming on the desktop.
- An opinionated project that is still evolving; expect rough edges outside the
  tested setup.

## What this is not

- A general-purpose desktop environment or file-manager replacement.
- A product or production-critical component.

## Features

- Grid of desktop files, themed icons, thumbnails, and readable labels.
- Click, Ctrl/Shift selection, rubber-band selection, and keyboard navigation.
- Quick Look preview with large images, rendered PDF pages, read-only text, and
  thumbnail or metadata fallbacks for other formats.
- Open, Open With, rename, trash, copy/cut/paste, properties, and context menus.
- Drag to reposition within the grid; occupied cells swap.
- Drag files out to other apps (`GdkFileList` + `text/uri-list`).
- Drop files in; copy by default, move when the source advertises a move.
- Drop onto a folder icon to move/copy into that folder.
- Hover an internal drag over a folder for about 650 ms to arm a folder drop;
  the folder pulses, and releasing then moves the selection into it instead of
  swapping grid cells.
- Create folders/text files, sort by name/kind/modified/size, clean up, icon size,
  hidden-file toggle.
- `config.toml` settings with live reload; `layout.json` stores positions only.
- Multi-monitor: `primary`, `all`, or an explicit connector list, with hotplug.
- Configurable right-click menu transparency, border opacity, and border width.
- Configurable selection-glow padding.
- Filename shortening with a maximum length and end/middle ellipsis; file
  extensions, including `.tar.gz`, are preserved.
- Clean Up alignment: top, bottom, left, or right.
- Optional Noctalia palette theming, live wallpaper updates, and frosted menu
  blur through GTK's `backdrop-filter`.

## Requirements

- Linux/Wayland with `wlr-layer-shell` (Hyprland tested).
- GTK 4.24 or newer.
- `gtk4-layer-shell` development files.
- Rust 1.93 or newer.
- Optional: `pdftocairo` from Poppler utilities for sharp PDF previews. Without
  it, PDFs fall back to a cached thumbnail or metadata.

### Recommended companion: hypr-peek

[hypr-peek](https://github.com/hool1gan-dev/hypr-peek) is not a hard
requirement, but it is the other half of the experience I use. It slides every
window on the active workspace toward the monitor edges, leaving a narrow strip
of each visible. That keeps the desktop, icons, context menus, rename, and
drag-and-drop usable while windows are open. Without it, hypr-desk works like a
normal desktop layer; with it, the desktop becomes part of the active workflow.

Install it with `hyprpm`:

```sh
hyprpm add https://github.com/hool1gan-dev/hypr-peek
hyprpm enable peek
hyprpm reload
```

After a Hyprland update, rebuild it with `hyprpm update`.

## Build

```sh
cargo build --release --locked
```

Install the binary into `~/.local/bin`:

```sh
cargo install --path . --locked --root ~/.local
```

Alternatively, after building:

```sh
install -Dm755 target/release/hypr-desk ~/.local/bin/hypr-desk
```

Make sure `~/.local/bin` is in your `PATH`:

```sh
command -v hypr-desk
```

## Run

```sh
hypr-desk
```

The app is single-instance. Subsequent CLI invocations are forwarded to the
running instance.

### Hyprland autostart

If your Hyprland config uses Lua, add it to the autostart section:

```lua
hl.exec_cmd("hypr-desk")
```

If Hyprland's startup environment does not contain `~/.local/bin`, use the
absolute path to the installed binary instead.

Alternatively, copy `packaging/dev.hyprdesk.HyprDesk.desktop` to
`~/.config/autostart/dev.hyprdesk.HyprDesk.desktop` if your session uses XDG
autostart.

The desktop surface declares its own namespace, layer, keyboard mode, and
exclusive zone.

Menu blur itself comes from GTK's `backdrop-filter`. On some Hyprland builds the
blur can bleed past the menu's rounded box because the layer surface includes
transparent pixels. If that happens, add this optional rule:

```lua
hl.layer_rule({
    name = "hypr-desk-menu-blur",
    match = { namespace = "^hypr-desk-menu$" },
    blur = true,
    ignore_alpha = 0.2
})
```

Then reload Hyprland:

```sh
hyprctl reload
```

`ignore_alpha` is the setting that keeps the blur inside the visible menu
surface. If it still bleeds, try `0.1` or `0.3`.

## Configuration

Config lives at `$XDG_CONFIG_HOME/hypr-desk/config.toml`
(`~/.config/hypr-desk/config.toml` by default):

```toml
icon_size = 64          # 32..160
label_font_size = 12    # 8..24
grid_padding = 16       # 0..64
show_hidden = false
sort = "name"           # name | kind | modified | size
sort_direction = "auto"  # auto | ascending | descending
auto_cleanup = true      # reflow when new files are added
monitors = "primary"    # primary | all | ["eDP-1", "HDMI-A-1"]
                        # "primary" means the first monitor reported by GDK;
                        # an unmatched connector list falls back to it with a warning.

menu_transparency = 50       # 0..90 percent transparent
preview_dim = 58             # 0..100 percent dark overlay behind Quick Look
preview_max_width = 1100     # 520..4096 pixels; caps the preview panel
preview_max_height = 820     # 360..4096 pixels; lower it to clear a dock
menu_border_opacity = 100    # 0..100 percent of the themed border colour
menu_border_width = 1        # 0..4 pixels
selection_padding = 8        # 0..24 pixels around the selection glow
name_max_chars = 24          # 0 disables shortening
name_ellipsis = "end"        # end | middle
label_min_icon_size = 48     # hide labels below this icon size
hide_labels = false          # true hides labels at every icon size
cleanup_alignment = "top"    # top | bottom | left | right
```

Changes are picked up automatically. The context menu and CLI also write this
file.

`sort_direction = "auto"` keeps the historical direction for each sort mode
(name/kind ascending, modified/size descending). Set it to `"ascending"` or
`"descending"` to override that for every mode. The empty-desktop menu exposes
the same choices under **Sort Direction**.

With `auto_cleanup = true`, adding new files reflows the desktop using the
current sort and Clean Up alignment, so a new screenshot appears in its sorted
position. Deletions and renames do not trigger a reflow. Set it to `false` to
keep manual positions on additions.

hypr-desk follows the active GTK icon theme. If that theme is missing a usable
`folder` icon, it falls back to `gtk-icon-theme-name` from
`~/.config/gtk-4.0/settings.ini`. Noctalia folder-color changes are picked up
automatically through the icon-theme cache.

`name_max_chars` is an upper limit. At small icon sizes the visible name may be
shortened further so that the label stays within two lines and the file
extension remains visible.

Labels are hidden below `label_min_icon_size`. Setting `hide_labels = true`
hides them at every icon size; setting it back to `false` restores the size
threshold behaviour.

`selection_padding` is capped by the available cell spacing at small icon
sizes so the icon and label cannot overflow the selection cell. The default
8px is unaffected at the default icon size.

`preview_dim` controls the dark overlay behind Quick Look. `0` leaves the
desktop fully visible, while `100` uses an opaque black backdrop. Changes apply
live.

`preview_max_width` and `preview_max_height` cap the preview panel. Images and
PDFs are fitted inside that cap instead of expanding the panel to their natural
size. Lower `preview_max_height` if the panel overlaps a bottom dock or bar;
the new size is used the next time Quick Look opens.

Changing icon size, label size, or grid padding rehomes icons that no longer
fit on the first page into free cells there and saves the corrected positions.

`layout.json` in the same directory stores per-monitor cell positions and is
managed by the app. It is written atomically; you do not need to edit it by hand.

## CLI

```sh
hypr-desk toggle-hidden
hypr-desk set-size 96       # 32..160
hypr-desk clean-up
hypr-desk reload
```

## Controls

- Click to select; Ctrl+click toggles; Shift+click selects a range.
- Drag on empty canvas to rubber-band select.
- Double-click or Enter opens the selection.
- Space opens Quick Look for the selection; Space or Escape closes it.
- F2 and right-click Rename edit the filename inline; Delete moves to trash.
- Ctrl+A selects all; Ctrl+C/Ctrl+X/Ctrl+V copy, cut, and paste.
- Arrow keys move the selection focus.
- Right-click empty space for New Folder/New Text File, Sort By, Sort Direction,
  Clean Up, Clean Up Direction, Icon Size, hidden files, Hide Labels, and Open
  Desktop Folder.
- Right-click an item for Open, Quick Look, Open With, Rename, Move to Trash,
  Copy, Cut, and Properties.

### Quick Look

Quick Look is a centered layer-shell overlay with a dimmed background. It
previews the first selected item and keeps the selection on the last item you
viewed when it closes.

- Left and Right step through the current desktop page; Up and Down step by a
  grid row. Enter opens the previewed item.
- Images are decoded at preview size. PDFs render their first page with
  `pdftocairo`; without it, or if rendering fails, the existing freedesktop
  thumbnail is used. Video and audio files reuse their thumbnail when one is
  available.
- Preview decodes bypass the shared desktop-thumbnail cache, decode directly at
  preview size, and use one allocator arena. Closing tears down the overlay and
  trims freed decode buffers, so memory returns near the idle baseline instead
  of accumulating per item.
- Regular UTF-8 text files are shown read-only, up to 256 KiB or 2,000 lines.
- Folders and files without a usable image or text preview show their type,
  size, and modification time.

## Drag and drop

- Internal drag snaps to the target cell; dropping on an occupied cell swaps.
- External drag-out offers both a `GdkFileList` and a `text/uri-list`.
- Dropping files in copies them by default.
- If the drag source advertises `MOVE` (for example Luciole with its default
  move preference), the file or folder is moved; across filesystems the app
  copies the complete tree first and removes the source only after success.
- Dropping onto a folder icon routes the files into that folder.
- For an internal drag, hover over a folder for about 650 ms to arm it; the
  folder pulses, and releasing moves the selection into it. Release sooner to
  swap cells as usual.
- Wayland does not deliver keyboard modifiers to drop targets during DnD, so the
  app follows the action advertised by the source rather than reading Shift
  itself.

## Theming

Noctalia users can follow the wallpaper palette for the selection outline,
menus, tooltips, toast, and rename surfaces. The app writes a Noctalia template
to `~/.config/hypr-desk/noctalia-template.css`; Noctalia renders it to
`theme.css`, which the app watches and reloads live.

Setup, overlay installation, and verification are documented in
[`noctalia/README.md`](noctalia/README.md).

## Security notes

- `.desktop` files are application launchers. New or modified launchers are
  untrusted by default: opening one shows its filename and `Exec=` command and
  asks for Open as Text, Launch Once, or Trust and Launch. Trust is bound to the
  file path and a SHA-256 content hash, so editing or replacing the launcher
  requires approval again. A trusted launcher still runs with your user
  privileges; only trust launchers you have reviewed.
- The app itself does not perform network requests and does not use shell
  commands for file operations.
- Non-UTF-8 filenames are skipped (and logged) instead of being displayed with a
  lossy name, which avoids ambiguous file operations.
- Config, layout, and theme-template writes use unique atomic temp files with
  restrictive permissions and refuse to follow symlinks planted at temp paths.
- Config/layout/theme reads are limited to regular files with strict byte caps;
  FIFOs cannot block the UI.
- Symlinks are preserved during transfers, and symlinked folder drop targets are
  rejected rather than silently writing outside the Desktop tree.

## Known limitations

- Cross-monitor internal folder-drop arming is not implemented; dragging a
  selection onto a folder on another monitor uses the external drop path.
- Incoming drops must expose `GdkFileList`; `text/uri-list`-only sources are
  not accepted. Adding a second URI drop target interfered with internal
  icon-arrangement drags, so the file-list target is kept alone.
- Very large grids use pages with mouse-wheel/PageUp/PageDown navigation rather
  than continuous scrolling.
- Config comments and hand formatting are preserved while the config is
  unchanged, but a config change rewrites the file canonically.
- Conflict dialogs during a drag into Luciole can block pointer input on
  Hyprland 0.57.2. This is an upstream Hyprland drag-and-drop bug fixed after
  that release; use a newer Hyprland build or Copy/Paste as a workaround.
- Quick Look does not play media itself; video and audio previews depend on an
  existing freedesktop thumbnail. PDFs render through `pdftocairo` when
  installed and otherwise fall back to a thumbnail.

## License

MIT. See [LICENSE](LICENSE).
