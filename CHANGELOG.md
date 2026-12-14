# Changelog

## Unreleased

## 0.4.1 — 2026-12-14

- The host key question has no default button any more: the focus is on "Cancel", so an `Enter` typed while it appears does not accept the key.
- SFTP uploads go to a temporary file first. A cancelled or failed upload no longer deletes or truncates an existing file, links stay links and permissions are kept. The folder has to be writable, and a new file replaces the old one (hard links are not updated).
- SFTP: an error reported when an uploaded file is closed is shown. Two downloads with the same base name no longer share a temporary file.
- A `known_hosts` that is a symbolic link stays one. Keys recorded by two tabs at the same time are both kept.
- `sessions.json` and `settings.json` are readable only by the user from the moment they are written.
- Import: references to a jump host that already exists are kept, colors other than hex values are dropped, and warnings are translated.

## 0.4.0 — 2026-12-13

- Hyperlinks set by the server (OSC 8) open with `Ctrl`+click, after a dialog that shows the full address. Only `http` and `https` addresses without a user name are opened.
