# Specter - ArchWatcher

A headless Arch Linux system watcher and Telegram bot built in Rust with [`teloxide`](https://github.com/teloxide/teloxide), `sysinfo`, and direct Linux `hwmon` telemetry.

## Features

- **Headless Boot & Shutdown Notifications**: Runs as a system-level `systemd` daemon (`multi-user.target`, `After=network-online.target`) independently of monitor state or user login. Sends a concise greeting when the PC turns on and an offline notice on `SIGTERM` / `SIGINT` / `SIGHUP` (system shutdown, reboot, or service stop).
- **Real-Time GDM Login & Failure Photo Alerts**: Streams `gdm-password` PAM events via `journalctl` and captures an in-memory `MJPG` webcam frame via `ffmpeg` whenever someone logs in or fails a password attempt in GDM.
- **Modern Telegram Bot UI**: HTML-formatted telemetry blocks, registered `/` command menu, and origin-aware inline keyboard navigation with `⬅️ Back` support.
- **Owner-Only Guard**: Commands and callback interactions are restricted to `OWNER_CHAT_ID`.
- **Extensible Structure**: Modular separation across `config`, `telemetry`, `camera`, `watcher`, `ui`, and `bot` so additional custom watchers and commands can be added cleanly.

## Commands

- `/start` — Open the control hub
- `/status` — Full system status, storage, network, and temperatures
- `/temps` — Detailed Linux `hwmon` temperature, power, and clock sensors
- `/procs` — Top processes by CPU and memory usage
- `/capture` — Interactive toolkit for Screenshot, Screen Rec, Webcam Pic & Video, Mic Audio, and Live Streaming (`Live Cam`, `Live Mic`, `Live Cam + Mic`, optional Telegram RTMP)
- `/files` — Interactive full-stack file manager (browse, search, preview, upload/download, copy/cut/paste, rename, zip/extract, reversible corrupt/uncorrupt, delete)
- `/power` — Power manager (Lock PC, Display Off/On, Shutdown, Restart, Log Out, and countdown timers)
- `/help` — Available commands

## Local Development

```bash
cp .env.example .env
# Edit .env with TELOXIDE_TOKEN and OWNER_CHAT_ID
cargo run
```

## Headless Systemd Deployment (Arch Linux)

```bash
sudo ./deploy/install.sh
```

Manage and inspect the service:

```bash
systemctl status specter-archwatcher.service
journalctl -u specter-archwatcher.service -f
```
