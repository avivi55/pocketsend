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

## Custom App Icons

Pre-made grayscale and inverted icons are included in [`assets/icons/`](assets/icons/):
`desktop_app_pocketsend.bmp` & `desktop_app_pocketsend_f.bmp` (`55×55`, 8-bit grayscale BMP)

> [!NOTE]
> These icons are derived from the [LocalSend](https://github.com/localsend/localsend) logo (`Copyright 2022-2026 Tien Nam Do`), licensed under the [Apache License 2.0](assets/icons/LICENSE-APACHE-2.0). Modifications: recolored to high-contrast black-on-white grayscale and pixel-inverted white-on-black, trimmed, and resized/centered to `55×55` 8-bit uncompressed BMP for PocketBook e-ink displays (see [`assets/icons/NOTICE`](assets/icons/NOTICE)).

To set them up on your PocketBook, follow the guide in [PocketBook-Desktop-and-App-Customizations](https://github.com/FrameXX/PocketBook-Desktop-and-App-Customizations).

## Build & Test

```bash
# Run host unit/integration tests and clippy
just host-test

# Run the interactive host mock CLI (for testing against real LocalSend clients)
just host-run

# Cross-compile for ARMv7 glibc 2.23, patch execstack for libinkview.so, check ABI, and package dist/pocketsend.app
just package-app
```

## Emulating with eink-emulator

You can test `pocketsend.app` on stock PocketBook firmware using [katadelos/eink-emulator](https://github.com/katadelos/eink-emulator) (defaulting to PocketBook Verse `pocketbook-629`).

1. **Install/build the emulator** (cloned into `.eink-emulator/`, gitignored):
   ```bash
   just emu-setup
   ```
2. **Import official PocketBook firmware** (download the official update `.zip` or `SWUPDATE.BIN` for your model from PocketBook Support):
   ```bash
   just emu-import /path/to/sw_20260902_U629_6.11.2020_user.zip
   ```
3. **Create the emulator instance**:
   ```bash
   just emu-create
   ```
4. **Build and deploy `dist/pocketsend.app`** (make sure the emulator is stopped first):
   ```bash
   just emu-deploy
   ```
5. **Run the emulator** (forwards `127.0.0.1:53317` to guest TCP port `53317`):
   ```bash
   just emu-run
   ```

Inside the emulator, open Wi-Fi settings and connect to the open `PocketBook-QEMU` access point, then launch **Applications → pocketsend**. Because UDP multicast discovery does not cross QEMU user-mode networking, add the device manually in LocalSend at `127.0.0.1` port `53317` (HTTPS). When no SD card is mounted at `/mnt/ext2`, `pocketsend` automatically saves to `/mnt/ext1/LocalSend/`.

Closing the QEMU window directly leaves `/mnt/ext1` unmounted (dirty), which can trigger a PocketBook "File system error" popup on the next boot. To shut down cleanly, run `poweroff` in the emulator's serial console; if you already see the error, stop QEMU and repair the image with:

```bash
just emu-fsck
```

(`just emu-deploy` also runs this check/repair automatically.) After stopping the emulator, inspect logs with:

```bash
just emu-log
```

## License

- Application source code: [WTFPL](LICENSE) (Version 2).
- Derived icon assets in [`assets/icons/`](assets/icons/): [Apache License 2.0](assets/icons/LICENSE-APACHE-2.0) — see [`assets/icons/NOTICE`](assets/icons/NOTICE) for copyright attribution and statement of changes.