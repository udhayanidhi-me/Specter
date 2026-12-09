use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup};

use crate::telemetry::{
    SensorReading, ShutdownReason, SystemSnapshot, extract_key_temps, format_bytes, format_duration,
};

/// Callback identifiers used by inline keyboard actions.
/// Future custom modules can add new variants here cleanly.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UiAction {
    RefreshHome,
    Status,
    Temps,
    Procs,
    Help,
}

impl UiAction {
    pub const fn as_callback_data(self) -> &'static str {
        match self {
            Self::RefreshHome => "view:home",
            Self::Status => "view:status",
            Self::Temps => "view:temps",
            Self::Procs => "view:procs",
            Self::Help => "view:help",
        }
    }

    pub fn from_callback_data(data: &str) -> Option<Self> {
        match data {
            "view:home" => Some(Self::RefreshHome),
            "view:status" => Some(Self::Status),
            "view:temps" => Some(Self::Temps),
            "view:procs" => Some(Self::Procs),
            "view:help" => Some(Self::Help),
            _ => None,
        }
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

/// Compact inline keyboard attached to boot greeting and quick status.
pub fn home_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback("🔄 Refresh", UiAction::RefreshHome.as_callback_data()),
        InlineKeyboardButton::callback("🌡️ Temps", UiAction::Temps.as_callback_data()),
        InlineKeyboardButton::callback("💻 Details", UiAction::Status.as_callback_data()),
    ]])
}

/// Full inline keyboard attached to detailed views.
pub fn main_keyboard() -> InlineKeyboardMarkup {
    InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback("🔄 Refresh", UiAction::Status.as_callback_data()),
            InlineKeyboardButton::callback("🌡️ Temps", UiAction::Temps.as_callback_data()),
        ],
        vec![
            InlineKeyboardButton::callback("📊 Top Procs", UiAction::Procs.as_callback_data()),
            InlineKeyboardButton::callback("ℹ️ Help", UiAction::Help.as_callback_data()),
        ],
    ])
}

/// Render the clean, concise boot greeting sent when the PC turns on.
pub fn render_boot_message(bot_name: &str, snap: &SystemSnapshot) -> String {
    let now_str = snap.timestamp.format("%d %b %Y, %I:%M %p").to_string();
    let mem_pct = percentage(snap.mem_used_bytes, snap.mem_total_bytes);
    let temps = extract_key_temps(&snap.sensors);

    let mut lines = vec![
        format!("<b>Time:</b> <code>{}</code>", escape_html(&now_str)),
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

    format!(
        "🟢 <b>{}</b>\n\
        Hi! Your PC was turned on.\n\n\
        <blockquote>{}</blockquote>",
        escape_html(bot_name),
        lines.join("\n")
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

    #[test]
    fn escapes_html_entities() {
        assert_eq!(escape_html("a & b <c>"), "a &amp; b &lt;c&gt;");
    }

    #[test]
    fn boot_message_is_concise_and_friendly() {
        let snap = SystemSnapshot {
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
        };

        let rendered = render_boot_message("Specter - ArchWatcher", &snap);
        assert!(rendered.contains("Your PC was turned on."));
        assert!(rendered.contains("49.5 °C"));
        assert!(!rendered.contains("gigabyte_wmi"));
    }
}
