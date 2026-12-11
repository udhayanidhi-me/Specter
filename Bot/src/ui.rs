use std::path::PathBuf;

use chrono::Local;
use teloxide::types::{InlineKeyboardButton, InlineKeyboardMarkup, WebAppInfo};
use url::Url;

use crate::{
    capture::CaptureStatus,
    filemanager::{ClipboardOp, DirListing, PathDetails, PromptKind, TextPreview},
    live::{LiveMode, LiveStatus},
    power::PowerStatus,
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
    Files,
    Power,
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
            Self::Files => "fm",
            Self::Power => "pwr",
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
            "fm" => Some(Self::Files),
            "pwr" => Some(Self::Power),
            "hp" => Some(Self::Help),
            _ => None,
        }
    }
}

/// Interactive callbacks for `/power` (`pwr:<op>`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PowerCallback {
    Refresh,
    Lock,
    DisplayOff,
    DisplayOn,
    AskShutdown,
    ConfirmShutdown,
    AskReboot,
    ConfirmReboot,
    AskLogout,
    ConfirmLogout,
    Suspend,
    TimerMenu,
    ScheduleShutdown(u64),
    ScheduleReboot(u64),
    CancelTimer,
}

impl PowerCallback {
    pub fn to_callback_data(self) -> String {
        match self {
            Self::Refresh => "pwr:r".to_string(),
            Self::Lock => "pwr:lk".to_string(),
            Self::DisplayOff => "pwr:doff".to_string(),
            Self::DisplayOn => "pwr:don".to_string(),
            Self::AskShutdown => "pwr:sd_a".to_string(),
            Self::ConfirmShutdown => "pwr:sd_c".to_string(),
            Self::AskReboot => "pwr:rb_a".to_string(),
            Self::ConfirmReboot => "pwr:rb_c".to_string(),
            Self::AskLogout => "pwr:lo_a".to_string(),
            Self::ConfirmLogout => "pwr:lo_c".to_string(),
            Self::Suspend => "pwr:sus".to_string(),
            Self::TimerMenu => "pwr:tm".to_string(),
            Self::ScheduleShutdown(m) => format!("pwr:tsd:{m}"),
            Self::ScheduleReboot(m) => format!("pwr:trb:{m}"),
            Self::CancelTimer => "pwr:tc".to_string(),
        }
    }

    pub fn from_callback_data(data: &str) -> Option<Self> {
        let rest = data.strip_prefix("pwr:")?;
        match rest {
            "r" => Some(Self::Refresh),
            "lk" => Some(Self::Lock),
            "doff" => Some(Self::DisplayOff),
            "don" => Some(Self::DisplayOn),
            "sd_a" => Some(Self::AskShutdown),
            "sd_c" => Some(Self::ConfirmShutdown),
            "rb_a" => Some(Self::AskReboot),
            "rb_c" => Some(Self::ConfirmReboot),
            "lo_a" => Some(Self::AskLogout),
            "lo_c" => Some(Self::ConfirmLogout),
            "sus" => Some(Self::Suspend),
            "tm" => Some(Self::TimerMenu),
            "tc" => Some(Self::CancelTimer),
            _ => {
                if let Some(m) = rest.strip_prefix("tsd:") {
                    Some(Self::ScheduleShutdown(m.parse().ok()?))
                } else if let Some(m) = rest.strip_prefix("trb:") {
                    Some(Self::ScheduleReboot(m.parse().ok()?))
                } else {
                    None
                }
            }
        }
    }
}

/// Interactive callbacks for `/files` (`fm:<op>[:<arg1>[:<arg2>]]`), always <= 24 bytes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FmCallback {
    Open(u64),
    Inspect(u64),
    Up,
    Bookmarks,
    JumpRoot(u8),
    Page(usize),
    CycleSort,
    ToggleHidden,
    Refresh,
    Download(u64),
    PreviewText(u64, usize),
    PreviewPhoto(u64),
    AskNewFolder,
    AskNewFile,
    AskRename(u64),
    AskEditText(u64),
    AskSearch,
    AskUpload,
    Copy(u64),
    Cut(u64),
    Paste,
    ClearClip,
    Compress(u64),
    Extract(u64),
    Corrupt(u64),
    Uncorrupt(u64),
    AskDelete(u64),
    ConfirmDelete(u64),
    CancelPrompt,
}

impl FmCallback {
    pub fn to_callback_data(self) -> String {
        match self {
            Self::Open(id) => format!("fm:o:{id}"),
            Self::Inspect(id) => format!("fm:i:{id}"),
            Self::Up => "fm:u".to_string(),
            Self::Bookmarks => "fm:bm".to_string(),
            Self::JumpRoot(idx) => format!("fm:j:{idx}"),
            Self::Page(p) => format!("fm:p:{p}"),
            Self::CycleSort => "fm:s".to_string(),
            Self::ToggleHidden => "fm:h".to_string(),
            Self::Refresh => "fm:r".to_string(),
            Self::Download(id) => format!("fm:dl:{id}"),
            Self::PreviewText(id, p) => format!("fm:pv:{id}:{p}"),
            Self::PreviewPhoto(id) => format!("fm:ph:{id}"),
            Self::AskNewFolder => "fm:nf".to_string(),
            Self::AskNewFile => "fm:nt".to_string(),
            Self::AskRename(id) => format!("fm:rn:{id}"),
            Self::AskEditText(id) => format!("fm:ed:{id}"),
            Self::AskSearch => "fm:sr".to_string(),
            Self::AskUpload => "fm:ul".to_string(),
            Self::Copy(id) => format!("fm:cp:{id}"),
            Self::Cut(id) => format!("fm:ct:{id}"),
            Self::Paste => "fm:ps".to_string(),
            Self::ClearClip => "fm:cc".to_string(),
            Self::Compress(id) => format!("fm:zp:{id}"),
            Self::Extract(id) => format!("fm:ex:{id}"),
            Self::Corrupt(id) => format!("fm:cr:{id}"),
            Self::Uncorrupt(id) => format!("fm:uc:{id}"),
            Self::AskDelete(id) => format!("fm:da:{id}"),
            Self::ConfirmDelete(id) => format!("fm:dx:{id}"),
            Self::CancelPrompt => "fm:cx".to_string(),
        }
    }

    pub fn from_callback_data(data: &str) -> Option<Self> {
        let rest = data.strip_prefix("fm:")?;
        let mut parts = rest.split(':');
        let op = parts.next()?;
        match op {
            "o" => Some(Self::Open(parts.next()?.parse().ok()?)),
            "i" => Some(Self::Inspect(parts.next()?.parse().ok()?)),
            "u" => Some(Self::Up),
            "bm" => Some(Self::Bookmarks),
            "j" => Some(Self::JumpRoot(parts.next()?.parse().ok()?)),
            "p" => Some(Self::Page(parts.next()?.parse().ok()?)),
            "s" => Some(Self::CycleSort),
            "h" => Some(Self::ToggleHidden),
            "r" => Some(Self::Refresh),
            "dl" => Some(Self::Download(parts.next()?.parse().ok()?)),
            "pv" => Some(Self::PreviewText(
                parts.next()?.parse().ok()?,
                parts.next()?.parse().ok()?,
            )),
            "ph" => Some(Self::PreviewPhoto(parts.next()?.parse().ok()?)),
            "nf" => Some(Self::AskNewFolder),
            "nt" => Some(Self::AskNewFile),
            "rn" => Some(Self::AskRename(parts.next()?.parse().ok()?)),
            "ed" => Some(Self::AskEditText(parts.next()?.parse().ok()?)),
            "sr" => Some(Self::AskSearch),
            "ul" => Some(Self::AskUpload),
            "cp" => Some(Self::Copy(parts.next()?.parse().ok()?)),
            "ct" => Some(Self::Cut(parts.next()?.parse().ok()?)),
            "ps" => Some(Self::Paste),
            "cc" => Some(Self::ClearClip),
            "zp" => Some(Self::Compress(parts.next()?.parse().ok()?)),
            "ex" => Some(Self::Extract(parts.next()?.parse().ok()?)),
            "cr" => Some(Self::Corrupt(parts.next()?.parse().ok()?)),
            "uc" => Some(Self::Uncorrupt(parts.next()?.parse().ok()?)),
            "da" => Some(Self::AskDelete(parts.next()?.parse().ok()?)),
            "dx" => Some(Self::ConfirmDelete(parts.next()?.parse().ok()?)),
            "cx" => Some(Self::CancelPrompt),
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
    LiveCamOnly,
    LiveCamAudio,
    LiveMicOnly,
    LiveTgRtmp,
    LiveStop,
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
            Self::LiveCamOnly => "lc",
            Self::LiveCamAudio => "la",
            Self::LiveMicOnly => "lm",
            Self::LiveTgRtmp => "lt",
            Self::LiveStop => "lx",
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
            "lc" => Some(Self::LiveCamOnly),
            "la" => Some(Self::LiveCamAudio),
            "lm" => Some(Self::LiveMicOnly),
            "lt" => Some(Self::LiveTgRtmp),
            "lx" => Some(Self::LiveStop),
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
                    "📁 Files",
                    NavTarget::new(Origin::Start, Screen::Files).to_callback_data(),
                ),
                InlineKeyboardButton::callback(
                    "⚡ Power",
                    NavTarget::new(Origin::Start, Screen::Power).to_callback_data(),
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
        (_, Screen::Capture) => capture_keyboard(origin, &CaptureStatus::default(), None, false),
        (_, Screen::Files) => InlineKeyboardMarkup::new(vec![vec![
            InlineKeyboardButton::callback("🔄 Open Files", FmCallback::Refresh.to_callback_data()),
            InlineKeyboardButton::callback(
                "⬅️ Back",
                NavTarget::new(origin, Screen::Home).to_callback_data(),
            ),
        ]]),
        (_, Screen::Power) => InlineKeyboardMarkup::new(vec![vec![
            InlineKeyboardButton::callback("🔄 Refresh", PowerCallback::Refresh.to_callback_data()),
            InlineKeyboardButton::callback(
                "⬅️ Back",
                NavTarget::new(origin, Screen::Home).to_callback_data(),
            ),
        ]]),
    }
}

/// Render the `/power` control panel text & keyboard.
pub fn render_power_menu(bot_name: &str, status: &PowerStatus) -> (String, InlineKeyboardMarkup) {
    let lock_str = match status.screen_locked {
        Some(true) => "🔒 Locked",
        Some(false) => "🔓 Unlocked",
        None => "Unknown",
    };
    let disp_str = match status.display_off {
        Some(true) => "🌑 Off (PowerSave)",
        Some(false) => "💡 On",
        None => "Unknown",
    };
    let suspend_str = if status.suspend_available {
        "Available"
    } else {
        "Disabled (nosleep.conf)"
    };

    let mut text = format!(
        "⚡ <b>{} — Power Manager</b>\n\n\
        <blockquote>\
        <b>Uptime:</b> <code>{}</code>\n\
        <b>Sessions:</b> <code>{}</code>\n\
        <b>Screen:</b> {}\n\
        <b>Display:</b> {}\n\
        <b>Suspend:</b> {}\
        </blockquote>",
        escape_html(bot_name),
        escape_html(&format_duration(status.uptime_secs)),
        status.session_count,
        lock_str,
        disp_str,
        suspend_str,
    );

    if let Some(sched) = &status.scheduled {
        text.push_str(&format!(
            "\n\n⏳ <b>Scheduled {}:</b> in <code>{}</code> (at <code>{}</code>)",
            sched.kind.label(),
            escape_html(&format_duration(sched.remaining_secs)),
            escape_html(&sched.fires_at.format("%I:%M %p").to_string())
        ));
    }

    let mut rows = vec![
        vec![
            InlineKeyboardButton::callback("🔒 Lock PC", PowerCallback::Lock.to_callback_data()),
            InlineKeyboardButton::callback(
                "🌑 Display Off",
                PowerCallback::DisplayOff.to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "💡 Display On",
                PowerCallback::DisplayOn.to_callback_data(),
            ),
        ],
        vec![
            InlineKeyboardButton::callback(
                "⏻ Shutdown",
                PowerCallback::AskShutdown.to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "🔄 Restart",
                PowerCallback::AskReboot.to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "🚪 Log Out",
                PowerCallback::AskLogout.to_callback_data(),
            ),
        ],
    ];

    let mut row3 = vec![InlineKeyboardButton::callback(
        "⏱️ Schedule Timer",
        PowerCallback::TimerMenu.to_callback_data(),
    )];
    if status.suspend_available {
        row3.push(InlineKeyboardButton::callback(
            "😴 Suspend",
            PowerCallback::Suspend.to_callback_data(),
        ));
    }
    if status.scheduled.is_some() {
        row3.push(InlineKeyboardButton::callback(
            "❌ Cancel Timer",
            PowerCallback::CancelTimer.to_callback_data(),
        ));
    }
    rows.push(row3);

    rows.push(vec![
        InlineKeyboardButton::callback("🔄 Refresh", PowerCallback::Refresh.to_callback_data()),
        InlineKeyboardButton::callback(
            "⬅️ Back to Hub",
            NavTarget::new(Origin::Start, Screen::Home).to_callback_data(),
        ),
    ]);

    (text, InlineKeyboardMarkup::new(rows))
}

/// Render 2-step confirmation for destructive power actions.
pub fn render_power_confirm(
    action: &str,
    confirm_cb: PowerCallback,
) -> (String, InlineKeyboardMarkup) {
    let text = format!(
        "⚠️ <b>Confirm {}</b>\n\n\
        Are you sure you want to <b>{}</b> this PC right now?",
        escape_html(action),
        escape_html(&action.to_ascii_lowercase())
    );
    let kb = InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback(format!("✅ Yes, {action}"), confirm_cb.to_callback_data()),
        InlineKeyboardButton::callback("❌ Cancel", PowerCallback::Refresh.to_callback_data()),
    ]]);
    (text, kb)
}

/// Render scheduled power timer picker (`5m / 15m / 30m / 60m`).
pub fn render_power_timer_menu(bot_name: &str) -> (String, InlineKeyboardMarkup) {
    let text = format!(
        "⏱️ <b>{} — Schedule Power Timer</b>\n\
        Choose an automatic Shutdown or Restart countdown:",
        escape_html(bot_name)
    );
    let kb = InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(
                "⏻ Shutdown 5m",
                PowerCallback::ScheduleShutdown(5).to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "⏻ Shutdown 15m",
                PowerCallback::ScheduleShutdown(15).to_callback_data(),
            ),
        ],
        vec![
            InlineKeyboardButton::callback(
                "⏻ Shutdown 30m",
                PowerCallback::ScheduleShutdown(30).to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "⏻ Shutdown 60m",
                PowerCallback::ScheduleShutdown(60).to_callback_data(),
            ),
        ],
        vec![
            InlineKeyboardButton::callback(
                "🔄 Restart 5m",
                PowerCallback::ScheduleReboot(5).to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "🔄 Restart 15m",
                PowerCallback::ScheduleReboot(15).to_callback_data(),
            ),
        ],
        vec![InlineKeyboardButton::callback(
            "⬅️ Back",
            PowerCallback::Refresh.to_callback_data(),
        )],
    ]);
    (text, kb)
}

/// Render `/files` directory browser text and keyboard.
pub fn render_fm_directory(bot_name: &str, listing: &DirListing) -> (String, InlineKeyboardMarkup) {
    let mut text = format!(
        "📁 <b>{} — File Manager</b>\n\
        <b>Path:</b> <code>{}</code>\n\
        <i>{} items · Sort: {} · Page {}/{}</i>",
        escape_html(bot_name),
        escape_html(&listing.cwd.display().to_string()),
        listing.total_items,
        listing.sort_by.label(),
        listing.page + 1,
        listing.total_pages,
    );

    if let Some(clip) = &listing.clipboard {
        let (kind, p) = match clip {
            ClipboardOp::Copy(p) => ("Copy", p),
            ClipboardOp::Cut(p) => ("Cut", p),
        };
        let name = p.file_name().and_then(|n| n.to_str()).unwrap_or("item");
        text.push_str(&format!(
            "\n📋 <b>Clipboard ({}):</b> <code>{}</code>",
            kind,
            escape_html(name)
        ));
    }

    if listing.items.is_empty() {
        text.push_str("\n\n<i>Empty directory.</i>");
    }

    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();

    for item in &listing.items {
        let label = if item.is_dir {
            format!("📁 {}/", truncate_label(&item.name, 36))
        } else if item.is_corrupted {
            format!(
                "☣️ {} ({})",
                truncate_label(&item.name, 26),
                format_compact_size(item.size_bytes)
            )
        } else {
            format!(
                "📄 {} ({})",
                truncate_label(&item.name, 28),
                format_compact_size(item.size_bytes)
            )
        };
        rows.push(vec![InlineKeyboardButton::callback(
            label,
            FmCallback::Open(item.id).to_callback_data(),
        )]);
    }

    if listing.total_pages > 1 {
        let mut nav_row = Vec::new();
        if listing.page > 0 {
            nav_row.push(InlineKeyboardButton::callback(
                "◀️ Prev",
                FmCallback::Page(listing.page - 1).to_callback_data(),
            ));
        }
        nav_row.push(InlineKeyboardButton::callback(
            format!("· {}/{} ·", listing.page + 1, listing.total_pages),
            FmCallback::Refresh.to_callback_data(),
        ));
        if listing.page + 1 < listing.total_pages {
            nav_row.push(InlineKeyboardButton::callback(
                "Next ▶️",
                FmCallback::Page(listing.page + 1).to_callback_data(),
            ));
        }
        rows.push(nav_row);
    }

    rows.push(vec![
        InlineKeyboardButton::callback("⬆️ Up", FmCallback::Up.to_callback_data()),
        InlineKeyboardButton::callback("🔖 Places", FmCallback::Bookmarks.to_callback_data()),
        InlineKeyboardButton::callback(
            "⚙️ Folder",
            FmCallback::Inspect(listing.cwd_id).to_callback_data(),
        ),
        InlineKeyboardButton::callback("🔄 Refresh", FmCallback::Refresh.to_callback_data()),
    ]);

    rows.push(vec![
        InlineKeyboardButton::callback("📁+ Folder", FmCallback::AskNewFolder.to_callback_data()),
        InlineKeyboardButton::callback("📝+ File", FmCallback::AskNewFile.to_callback_data()),
        InlineKeyboardButton::callback("⬆️ Upload", FmCallback::AskUpload.to_callback_data()),
    ]);

    let hidden_label = if listing.show_hidden {
        "👁️ Hide .files"
    } else {
        "👁️ Show .files"
    };
    rows.push(vec![
        InlineKeyboardButton::callback("🔍 Search", FmCallback::AskSearch.to_callback_data()),
        InlineKeyboardButton::callback(
            format!("🔀 {}", listing.sort_by.label()),
            FmCallback::CycleSort.to_callback_data(),
        ),
        InlineKeyboardButton::callback(hidden_label, FmCallback::ToggleHidden.to_callback_data()),
    ]);

    if listing.clipboard.is_some() {
        rows.push(vec![
            InlineKeyboardButton::callback("📋 Paste Here", FmCallback::Paste.to_callback_data()),
            InlineKeyboardButton::callback(
                "✖️ Clear Clip",
                FmCallback::ClearClip.to_callback_data(),
            ),
        ]);
    }

    rows.push(vec![InlineKeyboardButton::callback(
        "⬅️ Back to Hub",
        NavTarget::new(Origin::Start, Screen::Home).to_callback_data(),
    )]);

    (text, InlineKeyboardMarkup::new(rows))
}

/// Render file or directory details screen with contextual actions.
pub fn render_fm_details(bot_name: &str, details: &PathDetails) -> (String, InlineKeyboardMarkup) {
    let icon = if details.is_dir {
        "📁"
    } else if details.is_corrupted {
        "☣️"
    } else {
        "📄"
    };
    let modified_str = details
        .modified
        .map(|dt| dt.format("%d %b %Y, %I:%M %p").to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let size_line = if let Some(count) = details.dir_children_count {
        format!("<b>Items:</b> <code>{count}</code>")
    } else {
        format!(
            "<b>Size:</b> <code>{}</code> (<code>{} B</code>)",
            escape_html(&format_bytes(details.size_bytes)),
            details.size_bytes
        )
    };

    let text = format!(
        "{} <b>{} — Item Details</b>\n\n\
        <blockquote>\
        <b>Name:</b> <code>{}</code>\n\
        <b>Path:</b> <code>{}</code>\n\
        {}\n\
        <b>Type:</b> <code>{}</code>\n\
        <b>Perms:</b> <code>{}</code>\n\
        <b>Modified:</b> <code>{}</code>\
        </blockquote>",
        icon,
        escape_html(bot_name),
        escape_html(&details.name),
        escape_html(&details.path.display().to_string()),
        size_line,
        escape_html(&details.mime_type),
        escape_html(&details.mode_str),
        escape_html(&modified_str),
    );

    let mut rows: Vec<Vec<InlineKeyboardButton>> = Vec::new();

    if details.is_dir {
        rows.push(vec![
            InlineKeyboardButton::callback(
                "📂 Open",
                FmCallback::Open(details.id).to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "⬇️ Zip & Download",
                FmCallback::Download(details.id).to_callback_data(),
            ),
        ]);
    } else if details.is_corrupted {
        rows.push(vec![
            InlineKeyboardButton::callback(
                "♻️ Uncorrupt File",
                FmCallback::Uncorrupt(details.id).to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "⬇️ Download",
                FmCallback::Download(details.id).to_callback_data(),
            ),
        ]);
    } else {
        let preview_btn = if details.is_image {
            InlineKeyboardButton::callback(
                "🖼️ View Photo",
                FmCallback::PreviewPhoto(details.id).to_callback_data(),
            )
        } else {
            InlineKeyboardButton::callback(
                "👁️ Preview Text",
                FmCallback::PreviewText(details.id, 0).to_callback_data(),
            )
        };
        rows.push(vec![
            InlineKeyboardButton::callback(
                "⬇️ Download",
                FmCallback::Download(details.id).to_callback_data(),
            ),
            preview_btn,
        ]);
    }

    if !details.is_protected {
        let mut edit_row = vec![InlineKeyboardButton::callback(
            "✏️ Rename",
            FmCallback::AskRename(details.id).to_callback_data(),
        )];
        if !details.is_dir && !details.is_image && !details.is_corrupted {
            edit_row.push(InlineKeyboardButton::callback(
                "📝 Write Text",
                FmCallback::AskEditText(details.id).to_callback_data(),
            ));
        }
        rows.push(edit_row);

        rows.push(vec![
            InlineKeyboardButton::callback(
                "📋 Copy",
                FmCallback::Copy(details.id).to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "✂️ Cut",
                FmCallback::Cut(details.id).to_callback_data(),
            ),
        ]);

        let mut archive_row = vec![InlineKeyboardButton::callback(
            "📦 Compress (.zip)",
            FmCallback::Compress(details.id).to_callback_data(),
        )];
        if details.is_archive && !details.is_corrupted {
            archive_row.push(InlineKeyboardButton::callback(
                "📂 Extract Here",
                FmCallback::Extract(details.id).to_callback_data(),
            ));
        }
        rows.push(archive_row);

        if !details.is_dir && !details.is_corrupted {
            rows.push(vec![InlineKeyboardButton::callback(
                "☣️ Corrupt File",
                FmCallback::Corrupt(details.id).to_callback_data(),
            )]);
        }

        rows.push(vec![
            InlineKeyboardButton::callback(
                "🗑️ Delete",
                FmCallback::AskDelete(details.id).to_callback_data(),
            ),
            InlineKeyboardButton::callback("⬅️ Back", FmCallback::Refresh.to_callback_data()),
        ]);
    } else {
        rows.push(vec![InlineKeyboardButton::callback(
            "⬅️ Back",
            FmCallback::Refresh.to_callback_data(),
        )]);
    }

    (text, InlineKeyboardMarkup::new(rows))
}

/// Render paginated text preview.
pub fn render_fm_preview(preview: &TextPreview) -> (String, InlineKeyboardMarkup) {
    let text = format!(
        "👁️ <b>{}</b> (Page {}/{} · {})\n<pre><code>{}</code></pre>",
        escape_html(
            preview
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("file")
        ),
        preview.page + 1,
        preview.total_pages,
        escape_html(&format_bytes(preview.total_bytes)),
        escape_html(&preview.content),
    );

    let mut rows = Vec::new();
    if preview.total_pages > 1 {
        let mut nav = Vec::new();
        if preview.page > 0 {
            nav.push(InlineKeyboardButton::callback(
                "◀️ Prev",
                FmCallback::PreviewText(preview.file_id, preview.page - 1).to_callback_data(),
            ));
        }
        if preview.page + 1 < preview.total_pages {
            nav.push(InlineKeyboardButton::callback(
                "Next ▶️",
                FmCallback::PreviewText(preview.file_id, preview.page + 1).to_callback_data(),
            ));
        }
        if !nav.is_empty() {
            rows.push(nav);
        }
    }

    rows.push(vec![
        InlineKeyboardButton::callback(
            "⬇️ Download",
            FmCallback::Download(preview.file_id).to_callback_data(),
        ),
        InlineKeyboardButton::callback(
            "⬅️ Back",
            FmCallback::Inspect(preview.file_id).to_callback_data(),
        ),
    ]);

    (text, InlineKeyboardMarkup::new(rows))
}

/// Render quick bookmark locations.
pub fn render_fm_bookmarks(bot_name: &str) -> (String, InlineKeyboardMarkup) {
    let text = format!(
        "🔖 <b>{} — Quick Places</b>\nChoose a location to open:",
        escape_html(bot_name)
    );
    let kb = InlineKeyboardMarkup::new(vec![
        vec![
            InlineKeyboardButton::callback(
                "🏠 /home/neo",
                FmCallback::JumpRoot(0).to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "💾 /media/Data",
                FmCallback::JumpRoot(1).to_callback_data(),
            ),
        ],
        vec![
            InlineKeyboardButton::callback(
                "📥 ~/Downloads",
                FmCallback::JumpRoot(2).to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "🖥️ Root (/)",
                FmCallback::JumpRoot(3).to_callback_data(),
            ),
        ],
        vec![InlineKeyboardButton::callback(
            "⬅️ Back",
            FmCallback::Refresh.to_callback_data(),
        )],
    ]);
    (text, kb)
}

/// Render interactive prompt instructions with a Cancel button.
pub fn render_fm_prompt(bot_name: &str, kind: &PromptKind) -> (String, InlineKeyboardMarkup) {
    let body = match kind {
        PromptKind::NewFolder { dir } => format!(
            "📁+ <b>New Folder</b> in <code>{}</code>\nSend the folder name:",
            escape_html(&dir.display().to_string())
        ),
        PromptKind::NewFile { dir } => format!(
            "📝+ <b>New File</b> in <code>{}</code>\nSend <code>filename.txt</code> (or <code>filename.txt</code> on line 1 and file content below):",
            escape_html(&dir.display().to_string())
        ),
        PromptKind::Rename { target } => format!(
            "✏️ <b>Rename</b> <code>{}</code>\nSend the new name:",
            escape_html(&target.display().to_string())
        ),
        PromptKind::Search { dir } => format!(
            "🔍 <b>Search</b> inside <code>{}</code>\nSend part of the filename to find:",
            escape_html(&dir.display().to_string())
        ),
        PromptKind::Upload { dir } => format!(
            "⬆️ <b>Upload to</b> <code>{}</code>\nSend any Telegram file, photo, video, audio, or voice note (up to 20 MB):",
            escape_html(&dir.display().to_string())
        ),
        PromptKind::WritePath { path } => format!(
            "📝 <b>Write Text</b> to <code>{}</code>\nSend the new text content:",
            escape_html(&path.display().to_string())
        ),
    };

    let text = format!("📁 <b>{}</b>\n\n{}", escape_html(bot_name), body);
    let kb = InlineKeyboardMarkup::new(vec![vec![InlineKeyboardButton::callback(
        "❌ Cancel",
        FmCallback::CancelPrompt.to_callback_data(),
    )]]);
    (text, kb)
}

/// Render explicit two-step delete confirmation screen.
pub fn render_fm_delete_confirm(details: &PathDetails) -> (String, InlineKeyboardMarkup) {
    let kind = if details.is_dir {
        "folder and ALL its contents"
    } else {
        "file"
    };
    let text = format!(
        "⚠️ <b>Confirm Delete</b>\n\n\
        Are you sure you want to permanently delete this {}?\n\
        <blockquote><code>{}</code></blockquote>",
        kind,
        escape_html(&details.path.display().to_string())
    );
    let kb = InlineKeyboardMarkup::new(vec![vec![
        InlineKeyboardButton::callback(
            "🗑️ Yes, Delete Forever",
            FmCallback::ConfirmDelete(details.id).to_callback_data(),
        ),
        InlineKeyboardButton::callback(
            "❌ Cancel",
            FmCallback::Inspect(details.id).to_callback_data(),
        ),
    ]]);
    (text, kb)
}

/// Render recursive search results as jump buttons.
pub fn render_fm_search_results(
    bot_name: &str,
    root: &PathBuf,
    query: &str,
    results: &[(u64, PathBuf, bool)],
) -> (String, InlineKeyboardMarkup) {
    let mut text = format!(
        "🔍 <b>{} — Search Results</b>\n\
        <b>Query:</b> <code>{}</code> in <code>{}</code>\n\
        <i>{} matches shown</i>",
        escape_html(bot_name),
        escape_html(query),
        escape_html(&root.display().to_string()),
        results.len()
    );

    if results.is_empty() {
        text.push_str("\n\n<i>No matching files or folders found.</i>");
    }

    let mut rows: Vec<Vec<InlineKeyboardButton>> = results
        .iter()
        .map(|(id, path, is_dir)| {
            let rel = path
                .strip_prefix(root)
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| path.display().to_string());
            let icon = if *is_dir { "📁" } else { "📄" };
            vec![InlineKeyboardButton::callback(
                format!("{icon} {}", truncate_label(&rel, 40)),
                FmCallback::Open(*id).to_callback_data(),
            )]
        })
        .collect();

    rows.push(vec![InlineKeyboardButton::callback(
        "⬅️ Back to Folder",
        FmCallback::Refresh.to_callback_data(),
    )]);

    (text, InlineKeyboardMarkup::new(rows))
}

fn truncate_label(s: &str, max_chars: usize) -> String {
    let count = s.chars().count();
    if count <= max_chars {
        s.to_string()
    } else {
        let head: String = s.chars().take(max_chars.saturating_sub(1)).collect();
        format!("{head}…")
    }
}

fn format_compact_size(bytes: u64) -> String {
    const KIB: f64 = 1024.0;
    const MIB: f64 = 1024.0 * 1024.0;
    const GIB: f64 = 1024.0 * 1024.0 * 1024.0;
    if bytes as f64 >= GIB {
        format!("{:.1}G", bytes as f64 / GIB)
    } else if bytes as f64 >= MIB {
        format!("{:.1}M", bytes as f64 / MIB)
    } else if bytes as f64 >= KIB {
        format!("{:.0}K", bytes as f64 / KIB)
    } else {
        format!("{bytes}B")
    }
}

/// Build the dynamic `/capture` toolkit keyboard reflecting active recordings and live streams.
pub fn capture_keyboard(
    origin: Origin,
    status: &CaptureStatus,
    live: Option<&LiveStatus>,
    rtmp_configured: bool,
) -> InlineKeyboardMarkup {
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

    let mut rows = vec![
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
    ];

    if let Some(active_live) = live {
        if let Some(raw_url) = &active_live.url
            && let Ok(parsed) = Url::parse(raw_url)
        {
            let mut url_row = vec![InlineKeyboardButton::url(
                "🔗 Open Live Stream",
                parsed.clone(),
            )];
            if raw_url.starts_with("https://") {
                url_row.push(InlineKeyboardButton::web_app(
                    "📱 Open in Telegram",
                    WebAppInfo { url: parsed },
                ));
            }
            rows.push(url_row);
        }
        rows.push(vec![InlineKeyboardButton::callback(
            format!(
                "⏹️ Stop Live {} ({})",
                active_live.mode.short_label(),
                format_duration(active_live.elapsed_secs)
            ),
            CaptureCallback::new(origin, CaptureAction::LiveStop).to_callback_data(),
        )]);
    } else {
        rows.push(vec![
            InlineKeyboardButton::callback(
                "🔴 Live Cam",
                CaptureCallback::new(origin, CaptureAction::LiveCamOnly).to_callback_data(),
            ),
            InlineKeyboardButton::callback(
                "🎙️ Live Mic",
                CaptureCallback::new(origin, CaptureAction::LiveMicOnly).to_callback_data(),
            ),
        ]);
        let mut live_row2 = vec![InlineKeyboardButton::callback(
            "📹 Live Cam + Mic",
            CaptureCallback::new(origin, CaptureAction::LiveCamAudio).to_callback_data(),
        )];
        if rtmp_configured {
            live_row2.push(InlineKeyboardButton::callback(
                "📡 Live on TG",
                CaptureCallback::new(origin, CaptureAction::LiveTgRtmp).to_callback_data(),
            ));
        }
        rows.push(live_row2);
    }

    rows.push(vec![
        InlineKeyboardButton::callback(
            "🔄 Refresh",
            NavTarget::new(origin, Screen::Capture).to_callback_data(),
        ),
        InlineKeyboardButton::callback(
            "⬅️ Back",
            NavTarget::new(origin, Screen::Home).to_callback_data(),
        ),
    ]);

    InlineKeyboardMarkup::new(rows)
}

/// Build the compact message & keyboard sent when a live stream starts.
pub fn render_live_started_message(bot_name: &str, live: &LiveStatus) -> (String, InlineKeyboardMarkup) {
    let mut rows = Vec::new();
    let url_line = match &live.url {
        Some(raw_url) => {
            if let Ok(parsed) = Url::parse(raw_url) {
                let mut url_row = vec![InlineKeyboardButton::url(
                    "🔗 Open Live Stream",
                    parsed.clone(),
                )];
                if raw_url.starts_with("https://") {
                    url_row.push(InlineKeyboardButton::web_app(
                        "📱 Open in Telegram",
                        WebAppInfo { url: parsed },
                    ));
                }
                rows.push(url_row);
            }
            format!("\n<b>URL:</b> <code>{}</code>", escape_html(raw_url))
        }
        None => "\n<b>Target:</b> Telegram Channel Live (RTMP)".to_string(),
    };
    rows.push(vec![InlineKeyboardButton::callback(
        "⏹️ Stop Live Stream",
        CaptureCallback::new(Origin::Start, CaptureAction::LiveStop).to_callback_data(),
    )]);

    let text = format!(
        "🔴 <b>{} — Live Stream Active</b>\n\n\
        <blockquote>\
        <b>Mode:</b> {}\n\
        <b>Auto-stop:</b> <code>{}</code>{}\
        </blockquote>",
        escape_html(bot_name),
        escape_html(live.mode.label()),
        escape_html(&format_duration(live.max_secs)),
        url_line,
    );

    (text, InlineKeyboardMarkup::new(rows))
}

/// Render the updated card text when a live stream stops.
pub fn render_live_stopped_message(
    bot_name: &str,
    stopped: Option<(LiveMode, u64, Option<&str>)>,
) -> String {
    match stopped {
        Some((mode, secs, reason)) => {
            let reason_line = reason
                .filter(|r| !r.is_empty())
                .map(|r| format!("\n<b>Reason:</b> {}", escape_html(r)))
                .unwrap_or_default();
            format!(
                "⏹️ <b>{} — Live Stream Stopped</b>\n\n\
                <blockquote><b>Mode:</b> {}\n<b>Duration:</b> <code>{}</code>{}</blockquote>",
                escape_html(bot_name),
                escape_html(mode.label()),
                escape_html(&format_duration(secs)),
                reason_line,
            )
        }
        None => format!(
            "⏹️ <b>{} — Live Stream Already Stopped</b>",
            escape_html(bot_name)
        ),
    }
}

/// Render the `/capture` toolkit message showing active recording and live stream states.
pub fn render_capture_menu(
    bot_name: &str,
    status: &CaptureStatus,
    live: Option<&LiveStatus>,
) -> String {
    let now_str = Local::now().format("%d %b %Y, %I:%M:%S %p").to_string();
    let format_state = |elapsed: Option<u64>| match elapsed {
        Some(secs) => format!(
            "🔴 Recording · <code>{}</code>",
            escape_html(&format_duration(secs))
        ),
        None => "Idle".to_string(),
    };
    let live_state = match live {
        Some(s) => format!(
            "🔴 {} · <code>{}</code>",
            escape_html(s.mode.short_label()),
            escape_html(&format_duration(s.elapsed_secs))
        ),
        None => "Idle".to_string(),
    };
    let webcam_hw = match &status.webcam_device {
        Some(dev) => format!("🟢 Ready (<code>{}</code>)", escape_html(dev)),
        None => "⚪ Not connected".to_string(),
    };
    let audio_hw = if status.audio_status.is_empty() {
        "Unknown".to_string()
    } else {
        escape_html(&status.audio_status)
    };

    format!(
        "🧰 <b>{} — Capture Toolkit</b>\n\
        <b>Updated:</b> <code>{}</code>\n\n\
        <blockquote>\
        <b>Webcam:</b> {}\n\
        <b>Audio:</b> {}\n\
        <b>Screen Rec:</b> {}\n\
        <b>Webcam Rec:</b> {}\n\
        <b>Mic Audio:</b> {}\n\
        <b>Live Stream:</b> {}\
        </blockquote>",
        escape_html(bot_name),
        escape_html(&now_str),
        webcam_hw,
        audio_hw,
        format_state(status.screen_elapsed_secs),
        format_state(status.webcam_elapsed_secs),
        format_state(status.mic_elapsed_secs),
        live_state,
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
    use crate::live::LiveMode;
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
        for action in [
            CaptureAction::ScreenStart,
            CaptureAction::LiveCamOnly,
            CaptureAction::LiveCamAudio,
            CaptureAction::LiveMicOnly,
            CaptureAction::LiveTgRtmp,
            CaptureAction::LiveStop,
        ] {
            let cb = CaptureCallback::new(Origin::Start, action);
            let data = cb.to_callback_data();
            assert!(data.len() <= 64);
            assert_eq!(CaptureCallback::from_callback_data(&data), Some(cb));
        }

        let idle_kb = capture_keyboard(Origin::Start, &CaptureStatus::default(), None, true);
        let idle_labels: Vec<_> = idle_kb
            .inline_keyboard
            .iter()
            .flatten()
            .map(|b| b.text.as_str())
            .collect();
        assert!(idle_labels.contains(&"🎥 Start Screen Rec"));
        assert!(idle_labels.contains(&"🔴 Live Cam"));
        assert!(idle_labels.contains(&"🎙️ Live Mic"));
        assert!(idle_labels.contains(&"📡 Live on TG"));
        assert!(idle_labels.contains(&"⬅️ Back"));

        let live_status = LiveStatus {
            mode: LiveMode::WebcamOnly,
            elapsed_secs: 7,
            max_secs: 1800,
            url: Some("http://100.125.4.7:8765/s/deadbeef".to_string()),
        };
        let active_kb = capture_keyboard(
            Origin::Start,
            &CaptureStatus {
                screen_elapsed_secs: Some(12),
                ..Default::default()
            },
            Some(&live_status),
            false,
        );
        let active_labels: Vec<_> = active_kb
            .inline_keyboard
            .iter()
            .flatten()
            .map(|b| b.text.as_str())
            .collect();
        assert!(active_labels.iter().any(|l| l.contains("Stop Screen Rec")));
        assert!(active_labels.contains(&"🔗 Open Live Stream"));
        assert!(active_labels.iter().any(|l| l.contains("Stop Live Webcam")));
    }

    #[test]
    fn fm_callback_roundtrips_under_telegram_limit() {
        let cases = [
            FmCallback::Open(123456),
            FmCallback::PreviewText(999, 42),
            FmCallback::Corrupt(55),
            FmCallback::Uncorrupt(55),
            FmCallback::ConfirmDelete(777),
            FmCallback::JumpRoot(2),
            FmCallback::Paste,
        ];
        for cb in cases {
            let encoded = cb.to_callback_data();
            assert!(encoded.len() <= 64);
            assert_eq!(FmCallback::from_callback_data(&encoded), Some(cb));
        }

        let pwr_cases = [
            PowerCallback::Lock,
            PowerCallback::AskShutdown,
            PowerCallback::ConfirmShutdown,
            PowerCallback::ScheduleShutdown(15),
            PowerCallback::ScheduleReboot(5),
            PowerCallback::CancelTimer,
        ];
        for p in pwr_cases {
            let encoded = p.to_callback_data();
            assert!(encoded.len() <= 64);
            assert_eq!(PowerCallback::from_callback_data(&encoded), Some(p));
        }
    }
}
