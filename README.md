# pocketsend

A standalone native LocalSend v2 receiver for stock PocketBook e-readers, written in Rust.
This is shamefully a vibe-coded project, but it works so 🤷‍♂️.

> [!WARNING]
> This app has only been tested on a **PocketBook Verse (PB629)**. It may behave differently or require adjustments on other PocketBook models or firmware versions.

## Previews

| Idle | Folder Picker | Incoming Request | Transfer Flow |
| :---: | :---: | :---: | :---: |
| ![Idle screen](docs/previews/idle.png) | ![Folder Picker](docs/previews/folder-picker.png) | ![Incoming request](docs/previews/incoming.png) | ![Transfer flow](docs/previews/transfer.gif) |

## Features

- **LocalSend Protocol v2 (Receive Mode)** over Wi-Fi (IPv4 UDP multicast discovery `224.0.0.167:53317` + HTTPS `:53317`)
- **Pure-Rust TLS** (`rustls` + `ring` + `rcgen`) with persistent ECDSA P-256 certificate & SHA-256 fingerprint (no OpenSSL)
- **Streaming uploads** in ≤16 KiB chunks with SHA-256 verification, `fsync`, atomic collision-safe rename, and `.part` cleanup on cancel/exit
- **SD Card default (`/mnt/ext2`)** with fallback to `/mnt/ext1/LocalSend` if no SD card is mounted
- **In-app folder browser** to switch between SD Card (`/mnt/ext2`) and Internal (`/mnt/ext1`), persist a default folder (`config.json`), or pick a one-off folder per incoming transfer
- **Quick Save** toggle (persisted) to auto-accept transfers straight to your default folder
- **E-ink friendly UI** scaled dynamically from `ScreenWidth()`, `ScreenHeight()`, and `PanelHeight()` with throttled progress updates

## Install on PocketBook

1. Connect your PocketBook via USB and select **PC Link**.
2. Copy `dist/pocketsend.app` into the `applications/` folder on the root of the device.
3. Safely eject and unplug.
4. Open **Applications** and tap **pocketsend**.

> **Tip:** If your router blocks UDP multicast, add your PocketBook manually in LocalSend using the IP address shown on screen (port `53317`, HTTPS). Startup diagnostics are written to `applications/pocketsend.log`.

## Build & Test

```bash
# Run host unit/integration tests and clippy
just host-test

# Run the interactive host mock CLI (for testing against real LocalSend clients)
just host-run

# Cross-compile for ARMv7 glibc 2.23, patch execstack for libinkview.so, check ABI, and package dist/pocketsend.app
just package-app
```