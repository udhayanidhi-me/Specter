# Specter - ArchWatcher

A headless Arch Linux system watcher and Telegram bot built in Rust with [`teloxide`](https://github.com/teloxide/teloxide), `sysinfo`, and direct Linux `hwmon` telemetry.

## Features

- **Headless Boot & Shutdown Notifications**: Runs as a system-level `systemd` daemon (`multi-user.target`, `After=network-online.target`) independently of monitor state or user login. Sends a boot report with local time, system overview, storage, network IPs, and hardware temperatures, and sends an offline notice on `SIGTERM` / `SIGINT` / `SIGHUP` (system shutdown, reboot, or service stop).
- **Modern Telegram Bot UI**: HTML-formatted telemetry blocks, registered `/` command menu, and inline keyboard buttons (`Refresh`, `Temps`, `Top Procs`, `Help`) with in-place message updates.
- **Owner-Only Guard**: Commands and callback interactions are restricted to `OWNER_CHAT_ID`.
- **Extensible Structure**: Modular separation across `config`, `telemetry`, `ui`, and `bot` so additional custom watchers and commands can be added cleanly.

## Commands

- `/start` — Greeting and live host overview
- `/status` — Full system status, storage, network, and temperatures
- `/temps` — Detailed Linux `hwmon` temperature, power, and clock sensors
- `/procs` — Top processes by CPU and memory usage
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
