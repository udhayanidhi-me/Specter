use std::env;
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

        Ok(Self {
            bot_token,
            owner_chat_id: ChatId(owner_id),
            bot_name,
            boot_retry_attempts,
            boot_retry_base_delay_secs,
            camera_device,
            camera_resolution,
            alert_on_unlock,
        })
    }
}
