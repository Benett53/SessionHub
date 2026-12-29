# Changelog

## Unreleased

## 0.4.4 — 2026-12-30

- SFTP batch operations keep the original folder and stop on reconnect.
- Multi-file downloads ask before replacing a file, including when different remote names map to the same local name. Choose Skip, Keep both, or Overwrite.
- Filtering the SFTP list deselects hidden entries.

## 0.4.3 — 2026-12-26

- A host key listed on an `@revoked` line in `known_hosts` is refused.
- SFTP: deleting a folder checks each subfolder again before entering it, so a link reported as a folder is not followed.
- Linux: local shells and RDP/VNC viewers no longer inherit the AppImage variables or the WebKit setting of the app.

## 0.4.2 — 2026-12-22

- Linux: the terminal no longer uses WebGL while WebKit's DMA-BUF renderer is off, which is the default of the app. WebGL is slower there and delayed typing. The WebGL setting is hidden in that case; start the app with `WEBKIT_DISABLE_DMABUF_RENDERER=0` to get it back.

## 0.4.1 — 2026-12-14

- The host key question has no default button any more: the focus is on "Cancel", so an `Enter` typed while it appears does not accept the key.
- SFTP uploads go to a temporary file first. A cancelled or failed upload no longer deletes or truncates an existing file, links stay links and permissions are kept. The folder has to be writable, and a new file replaces the old one (hard links are not updated).
- SFTP: an error reported when an uploaded file is closed is shown. Two downloads with the same base name no longer share a temporary file.
- A `known_hosts` that is a symbolic link stays one. Keys recorded by two tabs at the same time are both kept.
- `sessions.json` and `settings.json` are readable only by the user from the moment they are written.
- Import: references to a jump host that already exists are kept, colors other than hex values are dropped, and warnings are translated.

## 0.4.0 — 2026-12-13

- Hyperlinks set by the server (OSC 8) open with `Ctrl`+click, after a dialog that shows the full address. Only `http` and `https` addresses without a user name are opened.
