use chrono::Local;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};

use crate::{
    capture::CaptureStatus,
    telemetry::{
        SensorReading, ShutdownReason, SystemSnapshot, extract_key_temps, format_bytes,
        format_duration,
    },
    watcher::AuthEvent,
};

/// Tracks whether a navigation flow started from the automatic boot alert or `/start` hub.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Origin {
    Boot,
    Start,
}

impl Origin {
    const fn code(self) -> &'static str {
        match self {
            Self::Boot => "b",
            Self::Start => "s",
        }
    }

    fn from_code(code: &str) -> Option<Self> {
        match code {
            "b" => Some(Self::Boot),
            "s" => Some(Self::Start),
            _ => None,
        }
    }
}

/// Logical screens reachable via commands and inline buttons.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Screen {
    Home,
    Status,
    Temps,
    Procs,
    Capture,
    Help,
}

impl Screen {
    const fn code(self) -> &'static str {
        match self {
            Self::Home => "h",
            Self::Status => "st",
            Self::Temps => "t",
            Self::Procs => "p",
            Self::Capture => "cap",
            Self::Help => "hp",
        }
    }

    fn from_code(code: &str) -> Option<Self> {
        match code {
            "h" => Some(Self::Home),
            "st" => Some(Self::Status),
            "t" => Some(Self::Temps),
            "p" => Some(Self::Procs),
            "cap" => Some(Self::Capture),
            "hp" => Some(Self::Help),
            _ => None,
        }
    }
}

/// Interactive actions inside the `/capture` toolkit (`cap:<origin>:<action>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureAction {
    Screenshot,
    WebcamPic,
    ScreenStart,
    ScreenStop,
    WebcamStart,
    WebcamStop,
    MicStart,
    MicStop,
}

impl CaptureAction {
    const fn code(self) -> &'static str {
        match self {
            Self::Screenshot => "ss",
            Self::WebcamPic => "wp",
            Self::ScreenStart => "srs",
            Self::ScreenStop => "srx",
            Self::WebcamStart => "wrs",
            Self::WebcamStop => "wrx",
            Self::MicStart => "mrs",
            Self::MicStop => "mrx",
        }
    }

    fn from_code(code: &str) -> Option<Self> {
        match code {
            "ss" => Some(Self::Screenshot),
            "wp" => Some(Self::WebcamPic),
            "srs" => Some(Self::ScreenStart),
            "srx" => Some(Self::ScreenStop),
            "wrs" => Some(Self::WebcamStart),
            "wrx" => Some(Self::WebcamStop),
            "mrs" => Some(Self::MicStart),
            "mrx" => Some(Self::MicStop),
            _ => None,
        }
    }
}

/// Callback payload for `/capture` toolkit actions (`cap:<origin>:<action>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptureCallback {
    pub origin: Origin,
    pub action: CaptureAction,
}

impl CaptureCallback {
    pub const fn new(origin: Origin, action: CaptureAction) -> Self {
        Self { origin, action }
    }

    pub fn to_callback_data(self) -> String {
        format!("cap:{}:{}", self.origin.code(), self.action.code())
    }

    pub fn from_callback_data(data: &str) -> Option<Self> {
        let rest = data.strip_prefix("cap:")?;
        let (origin_code, action_code) = rest.split_once(':')?;
        Some(Self {
            origin: Origin::from_code(origin_code)?,
            action: CaptureAction::from_code(action_code)?,
        })
    }
}

/// Callback navigation payload (`nav:<origin>:<screen>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct NavTarget {
    pub origin: Origin,
    pub screen: Screen,
}

impl NavTarget {
    pub const fn new(origin: Origin, screen: Screen) -> Self {
        Self { origin, screen }
    }

    pub fn to_callback_data(self) -> String {
        format!("nav:{}:{}", self.origin.code(), self.screen.code())
    }

    pub fn from_callback_data(data: &str) -> Option<Self> {
        let rest = data.strip_prefix("nav:")?;
        let (origin_code, screen_code) = rest.split_once(':')?;
        Some(Self {
            origin: Origin::from_code(origin_code)?,
            screen: Screen::from_code(screen_code)?,
        })
    }
}

/// Escape special characters for Telegram HTML parse mode.
pub fn escape_html(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for ch in input.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

/// Build the inline keyboard appropriate for the current `(origin, screen)`.
pub fn keyboard_for(target: NavTarget) -> InlineKeyboardMarkup {
    let origin = target.origin;
    match (origin, target.screen) {
        (Origin::Boot, Screen::Home) => InlineKeyboardMarkup::new(vec![vec![
            InlineKeyboardButton::callback(
                "🔄 Refresh",
                NavTarget::new(Origin::Boot, Screen::Home).to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "🌡️ Temps",
                NavTarget::new(Origin::Boot, Screen::Temps).to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "💻 Status",
                NavTarget::new(Origin::Boot, Screen::Status).to_callback_data(),
            ),
        ]]),
        (Origin::Start, Screen::Home) => InlineKeyboardMarkup::new(vec![
            vec![
                InlineKeyboardButton::callback(
                    "💻 Status",
                    NavTarget::new(Origin::Start, Screen::Status).to_callback_data(),
                ),
                InlineKeyboardButton::callback(
                    "🌡️ Temps",
                    NavTarget::new(Origin::Start, Screen::Temps).to_callback_data(),
                ),
            ],
            vec![
                InlineKeyboardButton::callback(
                    "📊 Top Procs",
                    NavTarget::new(Origin::Start, Screen::Procs).to_callback_data(),
                ),
                InlineKeyboardButton::callback(
                    "🧰 Capture",
                    NavTarget::new(Origin::Start, Screen::Capture).to_callback_data(),
                ),
            ],
            vec![
                InlineKeyboardButton::callback(
                    "🔄 Refresh",
                    NavTarget::new(Origin::Start, Screen::Home).to_callback_data(),
                ),
                InlineKeyboardButton::callback(
                    "ℹ️ Help",
                    NavTarget::new(Origin::Start, Screen::Help).to_callback_data(),
                ),
            ],
        ]),
        (_, Screen::Status) => InlineKeyboardMarkup::new(vec![
            vec![
                InlineKeyboardButton::callback(
                    "🔄 Refresh",
                    NavTarget::new(origin, Screen::Status).to_callback_data(),
                ),
                InlineKeyboardButton::callback(
                    "🌡️ Temps",
                    NavTarget::new(origin, Screen::Temps).to_callback_data(),
                ),
            ],
            vec![
                InlineKeyboardButton::callback(
                    "📊 Top Procs",
                    NavTarget::new(origin, Screen::Procs).to_callback_data(),
                ),
                InlineKeyboardButton::callback(
                    "⬅️ Back",
                    NavTarget::new(origin, Screen::Home).to_callback_data(),
                ),
            ],
        ]),
        (_, screen @ (Screen::Temps | Screen::Procs | Screen::Help)) => {
            InlineKeyboardMarkup::new(vec![vec![
                InlineKeyboardButton::callback(
                    "🔄 Refresh",
                    NavTarget::new(origin, screen).to_callback_data(),
                ),
                InlineKeyboardButton::callback(
                    "⬅️ Back",
                    NavTarget::new(origin, Screen::Home).to_callback_data(),
                ),
            ]])
        }
        (_, Screen::Capture) => capture_keyboard(origin, &CaptureStatus::default()),
    }
}

/// Build the dynamic `/capture` toolkit keyboard reflecting active Start/Stop states.
pub fn capture_keyboard(origin: Origin, status: &CaptureStatus) -> InlineKeyboardMarkup {
    let screen_btn = match status.screen_elapsed_secs {
        Some(secs) => InlineKeyboardButton::callback(
            format!("⏹️ Stop Screen Rec ({})", format_duration(secs)),
            CaptureCallback::new(origin, CaptureAction::ScreenStop).to_callback_data(),
        ),
        None => InlineKeyboardButton::callback(
            "🎥 Start Screen Rec",
            CaptureCallback::new(origin, CaptureAction::ScreenStart).to_callback_data(),
        ),
    };

    let webcam_btn = match status.webcam_elapsed_secs {
        Some(secs) => InlineKeyboardButton::callback(
            format!("⏹️ Stop Webcam Rec ({})", format_duration(secs)),
            CaptureCallback::new(origin, CaptureAction::WebcamStop).to_callback_data(),
        ),
        None => InlineKeyboardButton::callback(
            "📹 Start Webcam Rec",
            CaptureCallback::new(origin, CaptureAction::WebcamStart).to_callback_data(),
        ),
    };

    let mic_btn = match status.mic_elapsed_secs {
        Some(secs) => InlineKeyboardButton::callback(
            format!("⏹️ Stop Mic Rec ({})", format_duration(secs)),
            CaptureCallback::new(origin, CaptureAction::MicStop).to_callback_data(),
        ),
        None => InlineKeyboardButton::callback(
            "🎙️ Start Mic Rec",
            CaptureCallback::new(origin, CaptureAction::MicStart).to_callback_data(),
        ),
    };

    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(
                "🖥️ Screenshot",
                CaptureCallback::new(origin, CaptureAction::Screenshot).to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "📸 Webcam Pic",
                CaptureCallback::new(origin, CaptureAction::WebcamPic).to_callback_data(),
            ),
        ],
        vec![screen_btn],
        vec![webcam_btn],
        vec![mic_btn],
        vec![
            InlineKeyboardButton::callback(
                "🔄 Refresh",
                NavTarget::new(origin, Screen::Capture).to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "⬅️ Back",
                NavTarget::new(origin, Screen::Home).to_callback_data(),
            ),
        ],
    ])
}

/// Render the `/capture` toolkit message showing active recording states.
pub fn render_capture_menu(bot_name: &str, status: &CaptureStatus) -> String {
    let now_str = Local::now().format("%d %b %Y, %I:%M:%S %p").to_string();
    let format_state = |elapsed: Option<u64>| match elapsed {
        Some(secs) => format!(
            "🔴 Recording · <code>{}</code>",
            escape_html(&format_duration(secs))
        ),
        None => "Idle".to_string(),
    };

    format!(
        "🧰 <b>{} — Capture Toolkit</b>\n\
        <b>Updated:</b> <code>{}</code>\n\n\
        <blockquote>\
        <b>Screen Rec:</b> {}\n\
        <b>Webcam Rec:</b> {}\n\
        <b>Mic Audio:</b> {}\
        </blockquote>",
        escape_html(bot_name),
        escape_html(&now_str),
        format_state(status.screen_elapsed_secs),
        format_state(status.webcam_elapsed_secs),
        format_state(status.mic_elapsed_secs),
    )
}

/// Render the automatic boot notification sent when the PC powers on.
pub fn render_boot_message(bot_name: &str, snap: &SystemSnapshot) -> String {
    let now_str = snap.timestamp.format("%d %b %Y, %I:%M %p").to_string();
    let summary = render_summary_block(&now_str, snap);

    format!(
        "🟢 <b>{}</b>\n\
        Hi! Your PC was turned on.\n\n\
        <blockquote>{}</blockquote>",
        escape_html(bot_name),
        summary
    )
}

/// Render the interactive `/start` hub message (distinct from the boot alert).
pub fn render_start_message(bot_name: &str, snap: &SystemSnapshot) -> String {
    let now_str = snap.timestamp.format("%d %b %Y, %I:%M %p").to_string();
    let summary = render_summary_block(&now_str, snap);

    format!(
        "🛡️ <b>{}</b>\n\
        Monitoring <code>{}</code> · Choose an action below.\n\n\
        <blockquote>{}</blockquote>",
        escape_html(bot_name),
        escape_html(&snap.hostname),
        summary
    )
}

/// Render the concise shutdown / kill notice sent when `SIGTERM`/`SIGINT`/`SIGHUP` is received.
pub fn render_shutdown_message(
    bot_name: &str,
    signal_name: &str,
    reason: &ShutdownReason,
    bot_uptime_secs: u64,
    snap: &SystemSnapshot,
) -> String {
    let now_str = snap.timestamp.format("%d %b %Y, %I:%M %p").to_string();
    let temps = extract_key_temps(&snap.sensors);

    let headline = match reason {
        ShutdownReason::SystemShutdownOrReboot => {
            "Your PC is shutting down / rebooting.".to_string()
        }
        ShutdownReason::ServiceStoppedOrKilled => {
            format!(
                "Watcher was stopped or killed (<code>{}</code>).",
                escape_html(signal_name)
            )
        }
    };

    let mut lines = vec![
        format!("<b>Time:</b> <code>{}</code>", escape_html(&now_str)),
        format!(
            "<b>PC Uptime:</b> <code>{}</code>",
            escape_html(&format_duration(snap.uptime_secs))
        ),
        format!(
            "<b>Session:</b> <code>{}</code>",
            escape_html(&format_duration(bot_uptime_secs))
        ),
    ];

    if let Some(cpu_c) = temps.cpu_c {
        if let Some(gpu_c) = temps.gpu_c {
            lines.push(format!(
                "<b>Temps:</b> CPU <code>{cpu_c:.1} °C</code> · GPU <code>{gpu_c:.1} °C</code>"
            ));
        } else {
            lines.push(format!("<b>CPU Temp:</b> <code>{cpu_c:.1} °C</code>"));
        }
    }

    format!(
        "🔴 <b>{}</b>\n\
        {}\n\n\
        <blockquote>{}</blockquote>",
        escape_html(bot_name),
        headline,
        lines.join("\n")
    )
}

/// Render a full live `/status` report.
pub fn render_status_message(bot_name: &str, snap: &SystemSnapshot) -> String {
    let now_str = snap.timestamp.format("%d %b %Y, %I:%M:%S %p").to_string();
    let mem_pct = percentage(snap.mem_used_bytes, snap.mem_total_bytes);
    let temps = extract_key_temps(&snap.sensors);

    let mut msg = format!(
        "💻 <b>{} — Status</b>\n\
        <b>Updated:</b> <code>{}</code>\n\n\
        <blockquote>\
        <b>Host:</b> <code>{}</code> | <b>OS:</b> {}\n\
        <b>Kernel:</b> <code>{}</code> | <b>Uptime:</b> <code>{}</code>\n\
        <b>CPU:</b> {} ({} cores) — <code>{:.1}%</code> | Load <code>{:.2}, {:.2}, {:.2}</code>\n\
        <b>RAM:</b> <code>{} / {}</code> (<code>{:.0}%</code>)\n",
        escape_html(bot_name),
        escape_html(&now_str),
        escape_html(&snap.hostname),
        escape_html(&snap.os_name),
        escape_html(&snap.kernel_version),
        escape_html(&format_duration(snap.uptime_secs)),
        escape_html(&snap.cpu_brand),
        snap.cpu_cores,
        snap.cpu_usage_percent,
        snap.load_avg.0,
        snap.load_avg.1,
        snap.load_avg.2,
        escape_html(&format_bytes(snap.mem_used_bytes)),
        escape_html(&format_bytes(snap.mem_total_bytes)),
        mem_pct,
    );

    if snap.swap_total_bytes > 0 {
        let swap_pct = percentage(snap.swap_used_bytes, snap.swap_total_bytes);
        msg.push_str(&format!(
            "<b>Swap:</b> <code>{} / {}</code> (<code>{:.0}%</code>)\n",
            escape_html(&format_bytes(snap.swap_used_bytes)),
            escape_html(&format_bytes(snap.swap_total_bytes)),
            swap_pct
        ));
    }

    if let Some(cpu_c) = temps.cpu_c {
        if let Some(gpu_c) = temps.gpu_c {
            msg.push_str(&format!(
                "<b>Temps:</b> CPU <code>{cpu_c:.1} °C</code> · GPU <code>{gpu_c:.1} °C</code>\n"
            ));
        } else {
            msg.push_str(&format!("<b>CPU Temp:</b> <code>{cpu_c:.1} °C</code>\n"));
        }
    }
    msg.push_str("</blockquote>\n");

    append_disks(&mut msg, snap);
    append_networks(&mut msg, snap);

    msg
}

/// Render a detailed `/temps` sensor breakdown.
pub fn render_temps_message(bot_name: &str, snap: &SystemSnapshot) -> String {
    let now_str = snap.timestamp.format("%d %b %Y, %I:%M:%S %p").to_string();
    let mut msg = format!(
        "🌡️ <b>{} — Sensors</b>\n\
        <b>Updated:</b> <code>{}</code>\n\n",
        escape_html(bot_name),
        escape_html(&now_str)
    );

    if snap.sensors.is_empty() {
        msg.push_str("<i>No hwmon sensors detected.</i>\n");
        return msg;
    }

    let mut current_chip = String::new();
    for entry in &snap.sensors {
        if entry.chip != current_chip {
            if !current_chip.is_empty() {
                msg.push('\n');
            }
            current_chip = entry.chip.clone();
            msg.push_str(&format!(
                "<b>{}</b>\n",
                escape_html(friendly_chip_name(&current_chip))
            ));
        }
        let formatted_val = match entry.reading {
            SensorReading::TempC(c) => format!("{c:.1} °C"),
            SensorReading::PowerW(w) => format!("{w:.2} W"),
            SensorReading::FreqMhz(mhz) => format!("{mhz:.0} MHz"),
        };
        msg.push_str(&format!(
            "  • {}: <code>{}</code>\n",
            escape_html(&entry.label),
            escape_html(&formatted_val)
        ));
    }

    msg
}

/// Render top running processes (`/procs`).
pub fn render_procs_message(bot_name: &str, snap: &SystemSnapshot) -> String {
    let now_str = snap.timestamp.format("%d %b %Y, %I:%M:%S %p").to_string();
    let mut msg = format!(
        "📊 <b>{} — Top Processes</b>\n\
        <b>Updated:</b> <code>{}</code>\n\n",
        escape_html(bot_name),
        escape_html(&now_str)
    );

    if snap.top_processes.is_empty() {
        msg.push_str("<i>No process metrics available.</i>\n");
        return msg;
    }

    msg.push_str("<pre>");
    msg.push_str("PID     CPU%   MEM       NAME\n");
    for proc in &snap.top_processes {
        msg.push_str(&format!(
            "{:<7} {:>5.1}% {:<9} {}\n",
            proc.pid,
            proc.cpu_percent,
            escape_html(&format_bytes(proc.memory_bytes)),
            escape_html(&proc.name),
        ));
    }
    msg.push_str("</pre>");
    msg
}

/// Render `/help` message.
pub fn render_help_message(bot_name: &str, commands_text: &str) -> String {
    format!(
        "ℹ️ <b>{}</b>\n\
        Private Arch Linux host watcher.\n\n\
        <b>Commands</b>\n\
        <pre>{}</pre>",
        escape_html(bot_name),
        escape_html(commands_text)
    )
}

/// Render a concise HTML photo caption for GDM login / failure events (<= 1024 chars).
pub fn render_auth_alert_caption(bot_name: &str, event: &AuthEvent) -> String {
    match event {
        AuthEvent::LoginSuccess {
            user,
            tty,
            timestamp,
        } => {
            let time_str = timestamp.format("%d %b %Y, %I:%M:%S %p").to_string();
            let tty_line = tty
                .as_deref()
                .map(|t| format!("\n<b>TTY:</b> <code>{}</code>", escape_html(t)))
                .unwrap_or_default();
            format!(
                "🔓 <b>{}</b>\n\
                Someone logged into your PC.\n\n\
                <blockquote>\
                <b>User:</b> <code>{}</code>\n\
                <b>Time:</b> <code>{}</code>{}\
                </blockquote>",
                escape_html(bot_name),
                escape_html(user),
                escape_html(&time_str),
                tty_line
            )
        }
        AuthEvent::UnlockSuccess { timestamp } => {
            let time_str = timestamp.format("%d %b %Y, %I:%M:%S %p").to_string();
            format!(
                "🔓 <b>{}</b>\n\
                Screen unlocked.\n\n\
                <blockquote><b>Time:</b> <code>{}</code></blockquote>",
                escape_html(bot_name),
                escape_html(&time_str)
            )
        }
        AuthEvent::AuthFailure {
            user,
            tty,
            timestamp,
        } => {
            let time_str = timestamp.format("%d %b %Y, %I:%M:%S %p").to_string();
            let tty_line = tty
                .as_deref()
                .map(|t| format!("\n<b>TTY:</b> <code>{}</code>", escape_html(t)))
                .unwrap_or_default();
            format!(
                "🚨 <b>{}</b>\n\
                Failed GDM password attempt!\n\n\
                <blockquote>\
                <b>User:</b> <code>{}</code>\n\
                <b>Time:</b> <code>{}</code>{}\
                </blockquote>",
                escape_html(bot_name),
                escape_html(user),
                escape_html(&time_str),
                tty_line
            )
        }
    }
}

fn render_summary_block(now_str: &str, snap: &SystemSnapshot) -> String {
    let mem_pct = percentage(snap.mem_used_bytes, snap.mem_total_bytes);
    let temps = extract_key_temps(&snap.sensors);

    let mut lines = vec![
        format!("<b>Time:</b> <code>{}</code>", escape_html(now_str)),
        format!(
            "<b>Uptime:</b> <code>{}</code>",
            escape_html(&format_duration(snap.uptime_secs))
        ),
        format_cpu_line(snap.cpu_usage_percent, temps.cpu_c),
    ];

    if let Some(gpu_c) = temps.gpu_c {
        lines.push(format!("<b>GPU:</b> <code>{gpu_c:.1} °C</code>"));
    }

    lines.push(format!(
        "<b>RAM:</b> <code>{} / {}</code> (<code>{:.0}%</code>)",
        escape_html(&format_bytes(snap.mem_used_bytes)),
        escape_html(&format_bytes(snap.mem_total_bytes)),
        mem_pct
    ));

    if let Some(root) = snap.disks.iter().find(|d| d.mount_point == "/") {
        let disk_pct = percentage(root.used_bytes, root.total_bytes);
        lines.push(format!(
            "<b>Disk (/):</b> <code>{} / {}</code> (<code>{:.0}%</code>)",
            escape_html(&format_bytes(root.used_bytes)),
            escape_html(&format_bytes(root.total_bytes)),
            disk_pct
        ));
    }

    lines.join("\n")
}

fn format_cpu_line(usage_pct: f32, cpu_temp: Option<f64>) -> String {
    match cpu_temp {
        Some(c) => format!("<b>CPU:</b> <code>{c:.1} °C</code> (<code>{usage_pct:.1}%</code>)"),
        None => format!("<b>CPU:</b> <code>{usage_pct:.1}%</code>"),
    }
}

fn friendly_chip_name(chip: &str) -> &str {
    match chip {
        "k10temp" | "coretemp" | "zenpower" => "CPU",
        "amdgpu" | "nouveau" | "radeon" => "GPU",
        "gigabyte_wmi" => "Motherboard",
        "acpitz" => "ACPI",
        other => other,
    }
}

fn append_disks(msg: &mut String, snap: &SystemSnapshot) {
    if snap.disks.is_empty() {
        return;
    }
    msg.push_str("\n<b>💾 Storage</b>\n");
    for d in &snap.disks {
        let pct = percentage(d.used_bytes, d.total_bytes);
        msg.push_str(&format!(
            "• <code>{}</code> ({}): <code>{} / {}</code> (<code>{:.0}%</code>)\n",
            escape_html(&d.mount_point),
            escape_html(&d.fs_type),
            escape_html(&format_bytes(d.used_bytes)),
            escape_html(&format_bytes(d.total_bytes)),
            pct
        ));
    }
}

fn append_networks(msg: &mut String, snap: &SystemSnapshot) {
    if snap.networks.is_empty() {
        return;
    }
    msg.push_str("\n<b>🌐 Network</b>\n");
    for net in &snap.networks {
        msg.push_str(&format!(
            "• <code>{}</code>: <code>{}</code>\n",
            escape_html(&net.name),
            escape_html(&net.ips.join(", "))
        ));
    }
}

fn percentage(used: u64, total: u64) -> f64 {
    if total == 0 {
        0.0
    } else {
        (used as f64 / total as f64) * 100.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::telemetry::HwmonEntry;
    use chrono::Local;

    fn sample_snapshot() -> SystemSnapshot {
        SystemSnapshot {
            timestamp: Local::now(),
            hostname: "archbox".to_string(),
            os_name: "Arch Linux".to_string(),
            kernel_version: "7.3.6-arch1-1".to_string(),
            uptime_secs: 95,
            cpu_brand: "AMD Ryzen".to_string(),
            cpu_cores: 12,
            cpu_usage_percent: 4.2,
            load_avg: (0.2, 0.1, 0.05),
            mem_used_bytes: 4 * 1024 * 1024 * 1024,
            mem_total_bytes: 16 * 1024 * 1024 * 1024,
            swap_used_bytes: 0,
            swap_total_bytes: 0,
            disks: Vec::new(),
            networks: Vec::new(),
            sensors: vec![
                HwmonEntry {
                    chip: "k10temp".to_string(),
                    label: "Tctl".to_string(),
                    reading: SensorReading::TempC(49.5),
                },
                HwmonEntry {
                    chip: "gigabyte_wmi".to_string(),
                    label: "temp1".to_string(),
                    reading: SensorReading::TempC(38.0),
                },
            ],
            top_processes: Vec::new(),
        }
    }

    #[test]
    fn escapes_html_entities() {
        assert_eq!(escape_html("a & b <c>"), "a &amp; b &lt;c&gt;");
    }

    #[test]
    fn boot_and_start_messages_are_distinct() {
        let snap = sample_snapshot();
        let boot = render_boot_message("Specter - ArchWatcher", &snap);
        let start = render_start_message("Specter - ArchWatcher", &snap);

        assert!(boot.contains("Your PC was turned on."));
        assert!(!start.contains("Your PC was turned on."));
        assert!(start.contains("Monitoring"));
        assert!(start.contains("archbox"));
        assert!(!boot.contains("gigabyte_wmi"));
    }

    #[test]
    fn nav_target_roundtrips_and_subscreens_include_back_button() {
        let target = NavTarget::new(Origin::Boot, Screen::Temps);
        let encoded = target.to_callback_data();
        assert_eq!(NavTarget::from_callback_data(&encoded), Some(target));

        let kb = keyboard_for(NavTarget::new(Origin::Start, Screen::Status));
        let has_back = kb
            .inline_keyboard
            .iter()
            .flatten()
            .any(|b| b.text.contains("Back"));
        assert!(has_back);
    }

    #[test]
    fn auth_alert_caption_fits_telegram_limit() {
        let fail = AuthEvent::AuthFailure {
            user: "neo".to_string(),
            tty: Some("/dev/tty1".to_string()),
            timestamp: Local::now(),
        };
        let caption = render_auth_alert_caption("Specter - ArchWatcher", &fail);
        assert!(caption.contains("Failed GDM password attempt!"));
        assert!(caption.contains("neo"));
        assert!(caption.len() <= 1024);
    }

    #[test]
    fn capture_callback_roundtrips_and_toggles_start_stop() {
        let cb = CaptureCallback::new(Origin::Start, CaptureAction::ScreenStart);
        let data = cb.to_callback_data();
        assert_eq!(CaptureCallback::from_callback_data(&data), Some(cb));

        let idle_kb = capture_keyboard(Origin::Start, &CaptureStatus::default());
        let idle_labels: Vec<_> = idle_kb
            .inline_keyboard
            .iter()
            .flatten()
            .map(|b| b.text.as_str())
            .collect();
        assert!(idle_labels.contains(&"🎥 Start Screen Rec"));
        assert!(idle_labels.contains(&"⬅️ Back"));

        let active_kb = capture_keyboard(
            Origin::Start,
            &CaptureStatus {
                screen_elapsed_secs: Some(12),
                webcam_elapsed_secs: None,
                mic_elapsed_secs: None,
            },
        );
        let active_labels: Vec<_> = active_kb
            .inline_keyboard
            .iter()
            .flatten()
            .map(|b| b.text.as_str())
            .collect();
        assert!(active_labels.iter().any(|l| l.contains("Stop Screen Rec")));
    }
}
