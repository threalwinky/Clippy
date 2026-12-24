# Clippy

Clipboard history for Linux (X11), like `Windows + V` on Windows. Written in Rust; needs no GTK or X11 development packages.

## Install

```bash
cargo build --release
./target/release/clippy-history install
```

No sudo needed. `install` copies the app to `~/.local/bin`, starts it at login and binds `Super + V` (Cinnamon only). On other desktops, bind a shortcut to `~/.local/bin/clippy-history toggle` yourself. Run it again to upgrade.

To remove it: `~/.local/bin/clippy-history uninstall`

## Keys

| Key | Action |
| --- | --- |
| Type | Search, ignoring diacritics ("xin chao" finds "Xin chào") |
| `↑` `↓` | Select an entry |
| `Enter` or click | Paste into the current window |
| `Ctrl + P` | Pin / unpin |
| `Delete` | Delete the entry |
| `Esc` or click outside | Close |

## Data

- Stored in `~/.local/share/clippy-history/history.db`, readable only by you, **not encrypted**.
- Keeps the latest 100 entries; pinned entries never expire.
- Skips content that password managers mark as secret (`x-kde-passwordManagerHint`). Passwords copied from apps that do not mark them are saved.

## Limitations

- X11 only, no Wayland support yet.
- Copying files in a file manager saves only their paths as text.
- The search box does not work with input methods (IBus, Fcitx).
