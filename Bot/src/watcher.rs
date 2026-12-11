use std::{collections::HashMap, process::Stdio, sync::Arc, time::Duration};

use chrono::{DateTime, Local};
use serde::Deserialize;
use teloxide::{prelude::*, types::InputFile};
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::Command,
    sync::{mpsc, watch},
    time::{Instant, sleep},
};

use crate::{bot, camera::CameraCapture, config::Config, ui};

/// Parsed GDM authentication event.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthEvent {
    LoginSuccess {
        user: String,
        tty: Option<String>,
        timestamp: DateTime<Local>,
    },
    UnlockSuccess {
        timestamp: DateTime<Local>,
    },
    AuthFailure {
        user: String,
        tty: Option<String>,
        timestamp: DateTime<Local>,
    },
}

#[derive(Debug, Deserialize)]
struct JournalRecord {
    #[serde(rename = "SYSLOG_IDENTIFIER")]
    syslog_identifier: Option<String>,
    #[serde(rename = "_PID")]
    pid: Option<String>,
    #[serde(rename = "MESSAGE")]
    message: Option<String>,
}

/// Stateful parser that turns `gdm-password` journal records into deduplicated [`AuthEvent`]s.
#[derive(Default)]
pub struct GdmEventParser {
    recent_session_pids: HashMap<String, Instant>,
    alert_on_unlock: bool,
}

impl GdmEventParser {
    pub fn new(alert_on_unlock: bool) -> Self {
        Self {
            recent_session_pids: HashMap::new(),
            alert_on_unlock,
        }
    }

    pub fn parse_json_line(
        &mut self,
        line: &str,
        now: Instant,
        timestamp: DateTime<Local>,
    ) -> Option<AuthEvent> {
        let record: JournalRecord = serde_json::from_str(line).ok()?;
        let ident = record.syslog_identifier.as_deref()?;
        if !ident.starts_with("gdm-password") {
            return None;
        }

        let msg = record.message.as_deref()?;
        let pid = record.pid.unwrap_or_default();

        self.recent_session_pids
            .retain(|_, seen_at| now.saturating_duration_since(*seen_at) < Duration::from_secs(5));

        if msg.contains("pam_unix(gdm-password:auth): authentication failure") {
            let user = extract_kv_field(msg, "user=").unwrap_or_else(|| "unknown".to_string());
            let tty = extract_kv_field(msg, "tty=");
            return Some(AuthEvent::AuthFailure {
                user,
                tty,
                timestamp,
            });
        }

        if let Some(rest) =
            msg.strip_prefix("pam_unix(gdm-password:session): session opened for user ")
        {
            let user = rest
                .split('(')
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("unknown")
                .to_string();

            if user == "gdm-greeter" {
                return None;
            }

            if !pid.is_empty() {
                self.recent_session_pids.insert(pid, now);
            }

            return Some(AuthEvent::LoginSuccess {
                user,
                tty: None,
                timestamp,
            });
        }

        if self.alert_on_unlock && msg.contains("gkr-pam: unlocked login keyring") {
            if !pid.is_empty() && self.recent_session_pids.contains_key(&pid) {
                return None;
            }
            return Some(AuthEvent::UnlockSuccess { timestamp });
        }

        None
    }
}

fn extract_kv_field(msg: &str, key: &str) -> Option<String> {
    msg.split_whitespace()
        .find_map(|token| token.strip_prefix(key))
        .map(str::trim)
        .filter(|val| !val.is_empty())
        .map(str::to_string)
}

/// Continuously stream GDM password events from journald until shutdown.
pub async fn run_gdm_watcher(
    tg_bot: Bot,
    cfg: Arc<Config>,
    camera: CameraCapture,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut parser = GdmEventParser::new(cfg.alert_on_unlock);
    log::info!(
        "GDM auth watcher active (alert_on_unlock={}, camera={})",
        cfg.alert_on_unlock,
        cfg.camera_device
    );

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let mut child = match Command::new("journalctl")
            .args([
                "-f",
                "-n",
                "0",
                "-o",
                "json",
                "_EXE=/usr/lib/gdm-session-worker",
            ])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
        {
            Ok(child) => child,
            Err(err) => {
                log::error!("Failed to start journalctl watcher: {err}. Retrying in 5s...");
                tokio::select! {
                    _ = sleep(Duration::from_secs(5)) => continue,
                    _ = shutdown_rx.changed() => break,
                }
            }
        };

        let Some(stdout) = child.stdout.take() else {
            log::error!("journalctl watcher missing stdout handle");
            break;
        };

        let mut lines = BufReader::new(stdout).lines();

        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() {
                        let _ = child.kill().await;
                        return;
                    }
                }
                res = lines.next_line() => {
                    match res {
                        Ok(Some(line)) => {
                            if let Some(event) = parser.parse_json_line(&line, Instant::now(), Local::now()) {
                                let bot_clone = tg_bot.clone();
                                let cfg_clone = Arc::clone(&cfg);
                                let cam_clone = camera.clone();
                                tokio::spawn(async move {
                                    dispatch_auth_alert(bot_clone, cfg_clone, cam_clone, event).await;
                                });
                            }
                        }
                        Ok(None) => {
                            log::warn!("journalctl stream ended; restarting in 2s...");
                            break;
                        }
                        Err(err) => {
                            log::warn!("Error reading journalctl output: {err}; restarting in 2s...");
                            break;
                        }
                    }
                }
            }
        }

        let _ = child.kill().await;
        tokio::select! {
            _ = sleep(Duration::from_secs(2)) => {},
            _ = shutdown_rx.changed() => break,
        }
    }
}

/// Monitor `video4linux` udev events (with polling fallback) and notify when a webcam is connected/unplugged.
pub async fn run_camera_hotplug_watcher(
    camera: CameraCapture,
    hotplug_tx: mpsc::UnboundedSender<Option<String>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let mut last_seen = camera.probe_device();
    log::info!(
        "Camera hot-plug watcher active (initial={})",
        last_seen.as_deref().unwrap_or("none")
    );

    loop {
        if *shutdown_rx.borrow() {
            break;
        }

        let spawn_res = Command::new("udevadm")
            .args(["monitor", "--udev", "--subsystem-match=video4linux"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn();

        match spawn_res {
            Ok(mut child) => {
                if let Some(stdout) = child.stdout.take() {
                    let mut lines = BufReader::new(stdout).lines();
                    loop {
                        tokio::select! {
                            _ = shutdown_rx.changed() => {
                                if *shutdown_rx.borrow() {
                                    let _ = child.kill().await;
                                    return;
                                }
                            }
                            line_res = lines.next_line() => {
                                match line_res {
                                    Ok(Some(line)) => {
                                        if line.contains(" add ") || line.contains(" remove ") {
                                            if line.contains(" add ") {
                                                // Let udev finish creating /dev/video* and /dev/snd* permissions.
                                                sleep(Duration::from_millis(450)).await;
                                            }
                                            let current = camera.probe_device();
                                            if current != last_seen {
                                                log::info!(
                                                    "Webcam hot-plug state changed: {:?} -> {:?}",
                                                    last_seen,
                                                    current
                                                );
                                                last_seen = current.clone();
                                                let _ = hotplug_tx.send(current);
                                            }
                                        }
                                    }
                                    Ok(None) | Err(_) => break,
                                }
                            }
                        }
                    }
                }
                let _ = child.kill().await;
            }
            Err(err) => {
                log::debug!("udevadm monitor unavailable ({err}); using 2s camera poll fallback.");
            }
        }

        // Fallback poll (or retry delay after udevadm exits)
        tokio::select! {
            _ = sleep(Duration::from_secs(2)) => {
                let current = camera.probe_device();
                if current != last_seen {
                    log::info!(
                        "Webcam state changed: {:?} -> {:?}",
                        last_seen,
                        current
                    );
                    last_seen = current.clone();
                    let _ = hotplug_tx.send(current);
                }
            }
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    break;
                }
            }
        }
    }
}

async fn dispatch_auth_alert(
    tg_bot: Bot,
    cfg: Arc<Config>,
    camera: CameraCapture,
    event: AuthEvent,
) {
    let caption = ui::render_auth_alert_caption(&cfg.bot_name, &event);

    match camera.capture_jpeg().await {
        Ok(jpeg) => {
            let filename = format!("gdm_snap_{}.jpg", Local::now().format("%Y%m%d_%H%M%S"));
            let input = InputFile::memory(jpeg).file_name(filename);
            if let Err(err) =
                bot::send_photo_html(&tg_bot, cfg.owner_chat_id, input, caption.clone()).await
            {
                log::error!("Failed to send GDM photo alert: {err}; falling back to text alert");
                let _ = bot::send_html(&tg_bot, cfg.owner_chat_id, caption, None).await;
            } else {
                log::info!("Sent GDM auth alert with webcam capture.");
            }
        }
        Err(cam_err) => {
            log::warn!("Webcam capture failed ({cam_err}); sending text-only GDM alert.");
            let reason = if cam_err == "No webcam connected." {
                "Not connected".to_string()
            } else {
                cam_err
            };
            let fallback = format!(
                "{caption}\n\n<i>Camera: {}</i>",
                ui::escape_html(&reason)
            );
            if let Err(err) = bot::send_html(&tg_bot, cfg.owner_chat_id, fallback, None).await {
                log::error!("Failed to send fallback GDM text alert: {err}");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gdm_auth_failure() {
        let mut parser = GdmEventParser::new(false);
        let line = r#"{"SYSLOG_IDENTIFIER":"gdm-password]","_PID":"3389","MESSAGE":"pam_unix(gdm-password:auth): authentication failure; logname= uid=0 euid=0 tty=/dev/tty1 ruser= rhost=  user=neo"}"#;

        let ev = parser
            .parse_json_line(line, Instant::now(), Local::now())
            .expect("should parse failure");

        match ev {
            AuthEvent::AuthFailure { user, tty, .. } => {
                assert_eq!(user, "neo");
                assert_eq!(tty.as_deref(), Some("/dev/tty1"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn parses_fresh_login_and_deduplicates_keyring_unlock() {
        let mut parser = GdmEventParser::new(true);
        let now = Instant::now();
        let ts = Local::now();

        let session_line = r#"{"SYSLOG_IDENTIFIER":"gdm-password]","_PID":"3696","MESSAGE":"pam_unix(gdm-password:session): session opened for user neo(uid=1000) by neo(uid=0)"}"#;
        let keyring_line = r#"{"SYSLOG_IDENTIFIER":"gdm-password]","_PID":"3696","MESSAGE":"gkr-pam: unlocked login keyring"}"#;

        let ev = parser
            .parse_json_line(session_line, now, ts)
            .expect("should parse login");
        assert!(matches!(ev, AuthEvent::LoginSuccess { user, .. } if user == "neo"));

        assert!(
            parser
                .parse_json_line(keyring_line, now + Duration::from_millis(20), ts)
                .is_none(),
            "keyring unlock from same PID right after session open must be deduplicated"
        );
    }

    #[test]
    fn respects_alert_on_unlock_flag() {
        let keyring_line = r#"{"SYSLOG_IDENTIFIER":"gdm-password]","_PID":"86874","MESSAGE":"gkr-pam: unlocked login keyring"}"#;

        let mut disabled = GdmEventParser::new(false);
        assert!(
            disabled
                .parse_json_line(keyring_line, Instant::now(), Local::now())
                .is_none()
        );

        let mut enabled = GdmEventParser::new(true);
        assert!(matches!(
            enabled.parse_json_line(keyring_line, Instant::now(), Local::now()),
            Some(AuthEvent::UnlockSuccess { .. })
        ));
    }

    #[test]
    fn ignores_gdm_launch_environment_greeter() {
        let mut parser = GdmEventParser::new(true);
        let greeter_line = r#"{"SYSLOG_IDENTIFIER":"gdm-launch-environment]","_PID":"841","MESSAGE":"pam_unix(gdm-launch-environment:session): session opened for user gdm-greeter(uid=60578) by (uid=0)"}"#;
        assert!(
            parser
                .parse_json_line(greeter_line, Instant::now(), Local::now())
                .is_none()
        );
    }
}
