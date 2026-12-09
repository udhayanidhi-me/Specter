use std::{env, path::PathBuf};
use teloxide::types::ChatId;

/// Runtime configuration loaded from environment variables (and optional `.env`).
#[derive(Clone, Debug)]
pub struct Config {
    pub bot_token: String,
    pub owner_chat_id: ChatId,
    pub bot_name: String,
    pub boot_retry_attempts: u32,
    pub boot_retry_base_delay_secs: u64,
    pub camera_device: String,
    pub camera_resolution: String,
    pub alert_on_unlock: bool,
    pub drm_device: Option<String>,
    pub pulse_runtime_dir: String,
    pub max_recording_secs: u64,
    pub file_manager_home: PathBuf,
    pub live_bind_addr: String,
    pub live_public_base_url: Option<String>,
    pub live_max_secs: u64,
    pub telegram_rtmp_url: Option<String>,
}

impl Config {
    /// Load configuration from `.env` (if present) and process environment variables.
    pub fn from_env() -> Result<Self, String> {
        dotenvy::dotenv().ok();

        let bot_token = env::var("TELOXIDE_TOKEN")
            .map_err(|_| "TELOXIDE_TOKEN is not set".to_string())?
            .trim()
            .to_string();
        if bot_token.is_empty() {
            return Err("TELOXIDE_TOKEN cannot be empty".to_string());
        }

        let owner_raw =
            env::var("OWNER_CHAT_ID").map_err(|_| "OWNER_CHAT_ID is not set".to_string())?;
        let owner_id: i64 = owner_raw
            .trim()
            .parse()
            .map_err(|_| format!("OWNER_CHAT_ID '{owner_raw}' is not a valid integer"))?;

        let bot_name = env::var("BOT_NAME")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "Specter - ArchWatcher".to_string());

        let boot_retry_attempts = env::var("BOOT_RETRY_ATTEMPTS")
            .ok()
            .and_then(|v| v.trim().parse::<u32>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(5);

        let boot_retry_base_delay_secs = env::var("BOOT_RETRY_BASE_DELAY_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(2);

        let camera_device = env::var("CAMERA_DEVICE")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "/dev/video0".to_string());

        let camera_resolution = env::var("CAMERA_RESOLUTION")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "1280x720".to_string());

        let alert_on_unlock = env::var("ALERT_ON_UNLOCK")
            .ok()
            .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
            .unwrap_or(false);

        let drm_device = env::var("DRM_DEVICE")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        let pulse_runtime_dir = env::var("XDG_RUNTIME_DIR")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(default_runtime_dir);

        let max_recording_secs = env::var("MAX_RECORDING_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(300);

        let file_manager_home = env::var("FILE_MANAGER_HOME")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("/home/neo"));

        let live_bind_addr = env::var("LIVE_BIND_ADDR")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
            .unwrap_or_else(|| "0.0.0.0:8765".to_string());

        let live_public_base_url = env::var("LIVE_PUBLIC_BASE_URL")
            .ok()
            .map(|v| v.trim().trim_end_matches('/').to_string())
            .filter(|v| !v.is_empty());

        let live_max_secs = env::var("LIVE_MAX_SECS")
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&n| n > 0)
            .unwrap_or(1800);

        let telegram_rtmp_url = env::var("TELEGRAM_RTMP_URL")
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty());

        Ok(Self {
            bot_token,
            owner_chat_id: ChatId(owner_id),
            bot_name,
            boot_retry_attempts,
            boot_retry_base_delay_secs,
            camera_device,
            camera_resolution,
            alert_on_unlock,
            drm_device,
            pulse_runtime_dir,
            max_recording_secs,
            file_manager_home,
            live_bind_addr,
            live_public_base_url,
            live_max_secs,
            telegram_rtmp_url,
        })
    }
}

fn default_runtime_dir() -> String {
    let uid = std::fs::read_to_string("/proc/self/loginuid")
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        .filter(|&id| id != u32::MAX)
        .unwrap_or(1000);
    format!("/run/user/{uid}")
}
