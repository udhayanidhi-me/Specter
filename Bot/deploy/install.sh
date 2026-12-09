#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BOT_DIR="$(cd "${SCRIPT_DIR}/.." && pwd)"
SERVICE_NAME="specter-archwatcher.service"
BIN_DEST="/usr/local/bin/specter-archwatcher"
ENV_DIR="/etc/specter-archwatcher"
ENV_DEST="${ENV_DIR}/bot.env"
UNIT_DEST="/etc/systemd/system/${SERVICE_NAME}"

if [[ "${EUID}" -ne 0 ]]; then
  echo "Please run as root (e.g. sudo ${0})" >&2
  exit 1
fi

BUILD_USER="${SUDO_USER:-neo}"

echo "[1/4] Building release binary as ${BUILD_USER}..."
su -s /bin/bash "${BUILD_USER}" -c "cd '${BOT_DIR}' && cargo build --release"

echo "[2/4] Installing binary to ${BIN_DEST}..."
install -Dm755 "${BOT_DIR}/target/release/specter-archwatcher" "${BIN_DEST}"

echo "[3/4] Installing environment config to ${ENV_DEST}..."
install -d -m750 -o "${BUILD_USER}" -g "${BUILD_USER}" "${ENV_DIR}"
if [[ -f "${BOT_DIR}/.env" ]]; then
  install -Dm600 -o "${BUILD_USER}" -g "${BUILD_USER}" "${BOT_DIR}/.env" "${ENV_DEST}"
elif [[ ! -f "${ENV_DEST}" ]]; then
  install -Dm600 -o "${BUILD_USER}" -g "${BUILD_USER}" "${BOT_DIR}/.env.example" "${ENV_DEST}"
  echo "WARNING: Copied .env.example to ${ENV_DEST}. Update TELOXIDE_TOKEN and OWNER_CHAT_ID before starting."
fi

echo "[4/4] Installing polkit rule and enabling ${SERVICE_NAME}..."
install -Dm644 "${SCRIPT_DIR}/50-specter-archwatcher.rules" "/etc/polkit-1/rules.d/50-specter-archwatcher.rules"
install -Dm644 "${SCRIPT_DIR}/specter-archwatcher.service" "${UNIT_DEST}"
systemctl daemon-reload
systemctl enable "${SERVICE_NAME}"
systemctl restart "${SERVICE_NAME}"

if command -v ufw >/dev/null 2>&1 && ufw status | grep -q "Status: active"; then
  ufw allow in on tailscale0 to any port 8765 proto tcp >/dev/null || true
fi

echo "Done. Check logs with: journalctl -u ${SERVICE_NAME} -f"
