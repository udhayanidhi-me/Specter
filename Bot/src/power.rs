use std::{path::Path, process::Stdio, sync::Arc, time::Duration};

use chrono::{DateTime, Local};
use sysinfo::System;
use tokio::{
    process::Command,
    sync::Mutex,
    task::JoinHandle,
    time::{Instant, sleep, timeout},
};

use crate::config::Config;

/// Power action types managed by `/power`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduledKind {
    Shutdown,
    Reboot,
}

impl ScheduledKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Shutdown => "Shutdown",
            Self::Reboot => "Restart",
        }
    }
}

#[derive(Clone, Debug)]
pub struct ScheduledInfo {
    pub kind: ScheduledKind,
    pub remaining_secs: u64,
    pub fires_at: DateTime<Local>,
}

/// Live host power & session status shown in `/power`.
#[derive(Clone, Debug)]
pub struct PowerStatus {
    pub uptime_secs: u64,
    pub session_count: usize,
    pub screen_locked: Option<bool>,
    pub display_off: Option<bool>,
    pub suspend_available: bool,
    pub scheduled: Option<ScheduledInfo>,
}

struct ActiveTimer {
    kind: ScheduledKind,
    fires_at: DateTime<Local>,
    deadline: Instant,
    handle: JoinHandle<()>,
}

/// Coordinates power commands, display power-save, screen locking, and countdown timers.
#[derive(Clone)]
pub struct PowerManager {
    cfg: Arc<Config>,
    timer: Arc<Mutex<Option<ActiveTimer>>>,
}

impl PowerManager {
    pub fn new(cfg: Arc<Config>) -> Self {
        Self {
            cfg,
            timer: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn status(&self) -> PowerStatus {
        let session_bus = self.session_bus_addr();
        let (session_count, screen_locked, display_mode, suspend_available) = tokio::join!(
            count_sessions(),
            query_screen_locked(&session_bus),
            query_display_power_save(&session_bus),
            query_can_suspend(),
        );

        let scheduled = {
            let guard = self.timer.lock().await;
            guard.as_ref().map(|t| ScheduledInfo {
                kind: t.kind,
                remaining_secs: t
                    .deadline
                    .saturating_duration_since(Instant::now())
                    .as_secs(),
                fires_at: t.fires_at,
            })
        };

        PowerStatus {
            uptime_secs: System::uptime().unwrap_or(0),
            session_count,
            screen_locked,
            display_off: display_mode.map(|m| m != 0),
            suspend_available,
            scheduled,
        }
    }

    pub async fn lock_screen(&self) -> Result<(), String> {
        let mut locked = false;
        if run_cmd("loginctl", &["lock-sessions"]).await.is_ok() {
            locked = true;
        }
        if let Some(bus) = self.session_bus_addr()
            && run_gdbus(
                &bus,
                &[
                    "call",
                    "--session",
                    "--dest",
                    "org.gnome.ScreenSaver",
                    "--object-path",
                    "/org/gnome/ScreenSaver",
                    "--method",
                    "org.gnome.ScreenSaver.Lock",
                ],
            )
            .await
            .is_ok()
        {
            locked = true;
        }

        if locked {
            Ok(())
        } else {
            Err("Unable to lock screen (no active session or ScreenSaver bus).".to_string())
        }
    }

    pub async fn set_display_power(&self, off: bool) -> Result<(), String> {
        let Some(bus) = self.session_bus_addr() else {
            return Err("No active graphical user session found.".to_string());
        };
        let val = if off { "<int32 3>" } else { "<int32 0>" };
        run_gdbus(
            &bus,
            &[
                "call",
                "--session",
                "--dest",
                "org.gnome.Mutter.DisplayConfig",
                "--object-path",
                "/org/gnome/Mutter/DisplayConfig",
                "--method",
                "org.freedesktop.DBus.Properties.Set",
                "org.gnome.Mutter.DisplayConfig",
                "PowerSaveMode",
                val,
            ],
        )
        .await
        .map(|_| ())
    }

    pub async fn shutdown_now(&self) -> Result<(), String> {
        run_cmd("systemctl", &["poweroff"]).await.map(|_| ())
    }

    pub async fn reboot_now(&self) -> Result<(), String> {
        run_cmd("systemctl", &["reboot"]).await.map(|_| ())
    }

    pub async fn suspend_now(&self) -> Result<(), String> {
        run_cmd("systemctl", &["suspend"]).await.map(|_| ())
    }

    pub async fn logout_user(&self) -> Result<(), String> {
        let user = current_login_user();
        run_cmd("loginctl", &["terminate-user", &user])
            .await
            .map(|_| ())
    }

    pub async fn schedule_power(&self, kind: ScheduledKind, delay_mins: u64) -> ScheduledInfo {
        let delay = Duration::from_secs(delay_mins * 60);
        let fires_at = Local::now() + chrono::Duration::seconds((delay_mins * 60) as i64);
        let deadline = Instant::now() + delay;

        let handle = tokio::spawn(async move {
            sleep(delay).await;
            let verb = match kind {
                ScheduledKind::Shutdown => "poweroff",
                ScheduledKind::Reboot => "reboot",
            };
            if let Err(err) = run_cmd("systemctl", &[verb]).await {
                log::error!("Scheduled {verb} failed: {err}");
            }
        });

        let mut guard = self.timer.lock().await;
        if let Some(prev) = guard.take() {
            prev.handle.abort();
        }
        *guard = Some(ActiveTimer {
            kind,
            fires_at,
            deadline,
            handle,
        });

        ScheduledInfo {
            kind,
            remaining_secs: delay_mins * 60,
            fires_at,
        }
    }

    pub async fn cancel_timer(&self) -> bool {
        let mut guard = self.timer.lock().await;
        if let Some(prev) = guard.take() {
            prev.handle.abort();
            true
        } else {
            false
        }
    }

    pub async fn stop_all(&self) {
        let _ = self.cancel_timer().await;
    }

    fn session_bus_addr(&self) -> Option<String> {
        let bus_path = Path::new(&self.cfg.pulse_runtime_dir).join("bus");
        if bus_path.exists() {
            Some(format!("unix:path={}", bus_path.display()))
        } else {
            None
        }
    }
}

fn current_login_user() -> String {
    std::env::var("USER")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or_else(|| "neo".to_string())
}

async fn count_sessions() -> usize {
    let Ok(out) = run_cmd("loginctl", &["list-sessions", "--no-legend"]).await else {
        return 0;
    };
    out.lines().filter(|l| !l.trim().is_empty()).count()
}

async fn query_can_suspend() -> bool {
    let Ok(out) = run_cmd(
        "gdbus",
        &[
            "call",
            "--system",
            "--dest",
            "org.freedesktop.login1",
            "--object-path",
            "/org/freedesktop/login1",
            "--method",
            "org.freedesktop.login1.Manager.CanSuspend",
        ],
    )
    .await
    else {
        return false;
    };
    out.contains("'yes'")
}

async fn query_screen_locked(bus: &Option<String>) -> Option<bool> {
    let bus = bus.as_deref()?;
    let out = run_gdbus(
        bus,
        &[
            "call",
            "--session",
            "--dest",
            "org.gnome.ScreenSaver",
            "--object-path",
            "/org/gnome/ScreenSaver",
            "--method",
            "org.gnome.ScreenSaver.GetActive",
        ],
    )
    .await
    .ok()?;
    parse_gdbus_bool(&out)
}

async fn query_display_power_save(bus: &Option<String>) -> Option<i32> {
    let bus = bus.as_deref()?;
    let out = run_gdbus(
        bus,
        &[
            "call",
            "--session",
            "--dest",
            "org.gnome.Mutter.DisplayConfig",
            "--object-path",
            "/org/gnome/Mutter/DisplayConfig",
            "--method",
            "org.freedesktop.DBus.Properties.Get",
            "org.gnome.Mutter.DisplayConfig",
            "PowerSaveMode",
        ],
    )
    .await
    .ok()?;
    parse_gdbus_variant_i32(&out)
}

async fn run_gdbus(bus_addr: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new("gdbus");
    cmd.env("DBUS_SESSION_BUS_ADDRESS", bus_addr)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let out = timeout(Duration::from_secs(4), cmd.output())
        .await
        .map_err(|_| "gdbus command timed out".to_string())?
        .map_err(|e| format!("Failed to spawn gdbus: {e}"))?;

    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("gdbus exited with {}", out.status)
        } else {
            err
        })
    }
}

async fn run_cmd(program: &str, args: &[&str]) -> Result<String, String> {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let out = timeout(Duration::from_secs(5), cmd.output())
        .await
        .map_err(|_| format!("{program} timed out"))?
        .map_err(|e| format!("Failed to run {program}: {e}"))?;

    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() {
            format!("{program} exited with {}", out.status)
        } else {
            err
        })
    }
}

pub fn parse_gdbus_bool(raw: &str) -> Option<bool> {
    if raw.contains("true") {
        Some(true)
    } else if raw.contains("false") {
        Some(false)
    } else {
        None
    }
}

pub fn parse_gdbus_variant_i32(raw: &str) -> Option<i32> {
    let start = raw.find('<')? + 1;
    let end = raw[start..].find('>')? + start;
    raw[start..end].split_whitespace().last()?.parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gdbus_outputs() {
        assert_eq!(parse_gdbus_bool("(true,)"), Some(true));
        assert_eq!(parse_gdbus_bool("(false,)"), Some(false));
        assert_eq!(parse_gdbus_variant_i32("(<0>,)"), Some(0));
        assert_eq!(parse_gdbus_variant_i32("(<int32 3>,)"), Some(3));
    }
}
