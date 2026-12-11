use std::{path::PathBuf, sync::Arc};

use chrono::Local;
use teloxide::{
    dispatching::UpdateHandler,
    net::Download,
    prelude::*,
    types::{
        ChatAction, InlineKeyboardMarkup, InputFile, LinkPreviewOptions, MessageId, ParseMode,
    },
    utils::command::BotCommands,
};

use crate::{
    capture::{ActiveRecording, CaptureManager, RecordingKind},
    config::Config,
    filemanager::{
        ClipboardOp, FileManager, PendingPrompt, PromptKind, TELEGRAM_MAX_DOWNLOAD_BYTES,
        TELEGRAM_MAX_UPLOAD_BYTES, unique_dest_path,
    },
    live::{LiveEvent, LiveMode, LiveStreamManager},
    power::{PowerManager, ScheduledKind},
    telemetry,
    ui::{
        self, CaptureAction, CaptureCallback, FmCallback, NavTarget, Origin, PowerCallback, Screen,
    },
};
use tokio::sync::{Mutex as TokioMutex, mpsc, watch};

/// Tracks open `/capture` menus and the active live-stream card so state changes sync everywhere.
#[derive(Clone, Default)]
pub struct CaptureUiTracker {
    inner: Arc<TokioMutex<CaptureUiState>>,
}

#[derive(Default)]
struct CaptureUiState {
    menus: Vec<(ChatId, MessageId, Origin)>,
    live_card: Option<(ChatId, MessageId)>,
}

impl CaptureUiTracker {
    pub async fn register_menu(&self, chat_id: ChatId, msg_id: MessageId, origin: Origin) {
        let mut state = self.inner.lock().await;
        state
            .menus
            .retain(|(c, m, _)| !(*c == chat_id && *m == msg_id));
        state.menus.push((chat_id, msg_id, origin));
        if state.menus.len() > 6 {
            let extra = state.menus.len() - 6;
            state.menus.drain(..extra);
        }
    }

    pub async fn unregister_menu(&self, chat_id: ChatId, msg_id: MessageId) {
        let mut state = self.inner.lock().await;
        state
            .menus
            .retain(|(c, m, _)| !(*c == chat_id && *m == msg_id));
    }

    pub async fn set_live_card(&self, card: Option<(ChatId, MessageId)>) {
        let mut state = self.inner.lock().await;
        state.live_card = card;
    }

    pub async fn take_live_card(&self) -> Option<(ChatId, MessageId)> {
        let mut state = self.inner.lock().await;
        state.live_card.take()
    }

    pub async fn snapshot_menus(&self) -> Vec<(ChatId, MessageId, Origin)> {
        self.inner.lock().await.menus.clone()
    }
}

/// Spawn background listeners that keep `/capture` UI synced on auto-finished recordings, live events, and camera hot-plug.
#[allow(clippy::too_many_arguments)]
pub fn spawn_capture_sync_tasks(
    bot: Bot,
    cfg: Arc<Config>,
    capture: CaptureManager,
    live: LiveStreamManager,
    ui_tracker: CaptureUiTracker,
    mut hotplug_rx: mpsc::UnboundedReceiver<Option<String>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    let bot_live = bot.clone();
    let cfg_live = Arc::clone(&cfg);
    let cap_live = capture.clone();
    let live_mgr = live.clone();
    let tracker_live = ui_tracker.clone();
    let mut shut_live = shutdown_rx.clone();

    tokio::spawn(async move {
        let Some(mut rx) = live_mgr.take_event_receiver().await else {
            return;
        };
        loop {
            tokio::select! {
                _ = shut_live.changed() => {
                    if *shut_live.borrow() { break; }
                }
                ev = rx.recv() => {
                    let Some(LiveEvent::Stopped { mode, elapsed_secs, reason }) = ev else {
                        break;
                    };
                    sync_after_live_stop(
                        &bot_live,
                        &cfg_live.bot_name,
                        &cap_live,
                        &live_mgr,
                        &tracker_live,
                        Some((mode, elapsed_secs, Some(reason.as_str()))),
                        None,
                    )
                    .await;
                    let _ = send_html(
                        &bot_live,
                        cfg_live.owner_chat_id,
                        ui::render_live_stopped_message(
                            &cfg_live.bot_name,
                            Some((mode, elapsed_secs, Some(reason.as_str()))),
                        ),
                        None,
                    )
                    .await;
                }
            }
        }
    });

    let bot_hp = bot.clone();
    let cfg_hp = Arc::clone(&cfg);
    let cap_hp = capture.clone();
    let live_hp = live.clone();
    let tracker_hp = ui_tracker.clone();
    let mut shut_hp = shutdown_rx.clone();

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shut_hp.changed() => {
                    if *shut_hp.borrow() { break; }
                }
                ev = hotplug_rx.recv() => {
                    if ev.is_none() { break; }
                    sync_capture_menus(&bot_hp, &cfg_hp.bot_name, &cap_hp, &live_hp, &tracker_hp).await;
                }
            }
        }
    });

    tokio::spawn(async move {
        let Some(mut rx) = capture.take_auto_finished_receiver().await else {
            return;
        };
        loop {
            tokio::select! {
                _ = shutdown_rx.changed() => {
                    if *shutdown_rx.borrow() { break; }
                }
                rec = rx.recv() => {
                    let Some((kind, active)) = rec else {
                        break;
                    };
                    sync_capture_menus(&bot, &cfg.bot_name, &capture, &live, &ui_tracker).await;
                    let b = bot.clone();
                    let name = cfg.bot_name.clone();
                    let chat_id = cfg.owner_chat_id;
                    tokio::spawn(async move {
                        finalize_and_upload(b, chat_id, name, kind, active).await;
                    });
                }
            }
        }
    });
}

/// Supported slash commands registered with Telegram's command menu.
/// Add new custom commands here to extend the bot.
#[derive(BotCommands, Clone)]
#[command(
    rename_rule = "lowercase",
    description = "Specter - ArchWatcher commands:"
)]
pub enum Command {
    #[command(description = "open the control hub")]
    Start,
    #[command(description = "full system status, storage, network, and temps")]
    Status,
    #[command(description = "detailed hardware temperature & power sensors")]
    Temps,
    #[command(description = "top processes by CPU and memory")]
    Procs,
    #[command(description = "open the screenshot, video & audio capture toolkit")]
    Capture,
    #[command(description = "open the interactive file manager")]
    Files,
    #[command(description = "shutdown, restart, lock, display power, and timers")]
    Power,
    #[command(description = "display available commands")]
    Help,
}

/// Build the dptree handler enforcing owner-only access.
pub fn build_handler() -> UpdateHandler<teloxide::RequestError> {
    let command_handler = Update::filter_message()
        .filter(|msg: Message, cfg: Arc<Config>| msg.chat.id == cfg.owner_chat_id)
        .filter_command::<Command>()
        .endpoint(handle_command);

    let prompt_handler = Update::filter_message()
        .filter(|msg: Message, cfg: Arc<Config>| msg.chat.id == cfg.owner_chat_id)
        .endpoint(handle_prompt_message);

    let callback_handler = Update::filter_callback_query()
        .filter(|q: CallbackQuery, cfg: Arc<Config>| {
            i64::try_from(q.from.id.0).is_ok_and(|uid| uid == cfg.owner_chat_id.0)
        })
        .endpoint(handle_callback);

    dptree::entry()
        .branch(command_handler)
        .branch(prompt_handler)
        .branch(callback_handler)
}

#[allow(clippy::too_many_arguments)]
async fn handle_command(
    bot: Bot,
    msg: Message,
    cmd: Command,
    cfg: Arc<Config>,
    capture: CaptureManager,
    live: LiveStreamManager,
    ui_tracker: CaptureUiTracker,
    fm: FileManager,
    power: PowerManager,
) -> ResponseResult<()> {
    let _ = fm.take_pending().await;

    let screen = match cmd {
        Command::Start => Screen::Home,
        Command::Status => Screen::Status,
        Command::Temps => Screen::Temps,
        Command::Procs => Screen::Procs,
        Command::Capture => Screen::Capture,
        Command::Files => Screen::Files,
        Command::Power => Screen::Power,
        Command::Help => Screen::Help,
    };

    let target = NavTarget::new(Origin::Start, screen);
    let (text, keyboard) = render_target(target, &cfg.bot_name, &capture, &live, &fm, &power).await;
    let sent = send_html(&bot, msg.chat.id, text, Some(keyboard)).await?;
    if screen == Screen::Capture {
        ui_tracker
            .register_menu(sent.chat.id, sent.id, target.origin)
            .await;
    }
    Ok(())
}

async fn handle_prompt_message(
    bot: Bot,
    msg: Message,
    cfg: Arc<Config>,
    fm: FileManager,
) -> ResponseResult<()> {
    let Some(pending) = fm.take_pending().await else {
        return Ok(());
    };

    let chat_id = msg.chat.id;
    match pending.kind {
        PromptKind::NewFolder { dir } => {
            let Some(name) = msg.text() else {
                send_html(
                    &bot,
                    chat_id,
                    "⚠️ Expected a folder name as text.".to_string(),
                    None,
                )
                .await?;
                return Ok(());
            };
            match fm.create_dir(&dir, name).await {
                Ok(created) => {
                    send_html(
                        &bot,
                        chat_id,
                        format!(
                            "✅ Created folder: <code>{}</code>",
                            ui::escape_html(&created.display().to_string())
                        ),
                        None,
                    )
                    .await?;
                }
                Err(err) => {
                    send_html(&bot, chat_id, format!("❌ {}", ui::escape_html(&err)), None).await?;
                }
            }
            refresh_fm_message(&bot, chat_id, pending.menu_msg_id, &cfg.bot_name, &fm).await?;
        }
        PromptKind::NewFile { dir } => {
            let Some(raw) = msg.text() else {
                send_html(
                    &bot,
                    chat_id,
                    "⚠️ Expected filename (and optional content) as text.".to_string(),
                    None,
                )
                .await?;
                return Ok(());
            };
            let (name, content) = match raw.split_once('\n') {
                Some((first, rest)) => (first, rest),
                None => (raw, ""),
            };
            match fm.create_file(&dir, name, content).await {
                Ok(created) => {
                    send_html(
                        &bot,
                        chat_id,
                        format!(
                            "✅ Created file: <code>{}</code>",
                            ui::escape_html(&created.display().to_string())
                        ),
                        None,
                    )
                    .await?;
                }
                Err(err) => {
                    send_html(&bot, chat_id, format!("❌ {}", ui::escape_html(&err)), None).await?;
                }
            }
            refresh_fm_message(&bot, chat_id, pending.menu_msg_id, &cfg.bot_name, &fm).await?;
        }
        PromptKind::Rename { target } => {
            let Some(new_name) = msg.text() else {
                send_html(
                    &bot,
                    chat_id,
                    "⚠️ Expected the new name as text.".to_string(),
                    None,
                )
                .await?;
                return Ok(());
            };
            match fm.rename_entry(&target, new_name).await {
                Ok(renamed) => {
                    send_html(
                        &bot,
                        chat_id,
                        format!(
                            "✅ Renamed to <code>{}</code>",
                            ui::escape_html(&renamed.display().to_string())
                        ),
                        None,
                    )
                    .await?;
                }
                Err(err) => {
                    send_html(&bot, chat_id, format!("❌ {}", ui::escape_html(&err)), None).await?;
                }
            }
            refresh_fm_message(&bot, chat_id, pending.menu_msg_id, &cfg.bot_name, &fm).await?;
        }
        PromptKind::WritePath { path } => {
            let Some(content) = msg.text() else {
                send_html(&bot, chat_id, "⚠️ Expected text content.".to_string(), None).await?;
                return Ok(());
            };
            match fm.write_file_content(&path, content).await {
                Ok(()) => {
                    send_html(
                        &bot,
                        chat_id,
                        format!(
                            "✅ Updated <code>{}</code>",
                            ui::escape_html(&path.display().to_string())
                        ),
                        None,
                    )
                    .await?;
                }
                Err(err) => {
                    send_html(&bot, chat_id, format!("❌ {}", ui::escape_html(&err)), None).await?;
                }
            }
            if let Ok(details) = fm.inspect_path(&path).await {
                let (text, kb) = ui::render_fm_details(&cfg.bot_name, &details);
                edit_html_message(&bot, chat_id, pending.menu_msg_id, text, kb).await?;
            }
        }
        PromptKind::Search { dir } => {
            let Some(query) = msg.text() else {
                send_html(
                    &bot,
                    chat_id,
                    "⚠️ Expected search query as text.".to_string(),
                    None,
                )
                .await?;
                return Ok(());
            };
            match fm.search_files(&dir, query, 12).await {
                Ok(results) => {
                    let (text, kb) =
                        ui::render_fm_search_results(&cfg.bot_name, &dir, query, &results);
                    edit_html_message(&bot, chat_id, pending.menu_msg_id, text, kb).await?;
                }
                Err(err) => {
                    send_html(&bot, chat_id, format!("❌ {}", ui::escape_html(&err)), None).await?;
                    refresh_fm_message(&bot, chat_id, pending.menu_msg_id, &cfg.bot_name, &fm)
                        .await?;
                }
            }
        }
        PromptKind::Upload { dir } => {
            let Some((file_id, file_size, suggested_name)) = extract_telegram_media(&msg) else {
                send_html(
                    &bot,
                    chat_id,
                    "⚠️ No file/media found in that message. Send a document, photo, video, audio, or voice.".to_string(),
                    None,
                )
                .await?;
                return Ok(());
            };

            if u64::from(file_size) > TELEGRAM_MAX_DOWNLOAD_BYTES {
                send_html(
                    &bot,
                    chat_id,
                    "❌ File exceeds Telegram's 20 MB bot download limit.".to_string(),
                    None,
                )
                .await?;
                refresh_fm_message(&bot, chat_id, pending.menu_msg_id, &cfg.bot_name, &fm).await?;
                return Ok(());
            }

            let dest = unique_dest_path(&dir, &suggested_name);
            let download_res = async {
                let tg_file = bot
                    .get_file(file_id)
                    .await
                    .map_err(|e| format!("getFile failed: {e}"))?;
                let mut out = tokio::fs::File::create(&dest)
                    .await
                    .map_err(|e| format!("Create file failed: {e}"))?;
                bot.download_file(&tg_file.path, &mut out)
                    .await
                    .map_err(|e| format!("Download failed: {e}"))?;
                Ok::<(), String>(())
            }
            .await;

            match download_res {
                Ok(()) => {
                    send_html(
                        &bot,
                        chat_id,
                        format!(
                            "✅ Uploaded to <code>{}</code>",
                            ui::escape_html(&dest.display().to_string())
                        ),
                        None,
                    )
                    .await?;
                }
                Err(err) => {
                    let _ = tokio::fs::remove_file(&dest).await;
                    send_html(&bot, chat_id, format!("❌ {}", ui::escape_html(&err)), None).await?;
                }
            }
            refresh_fm_message(&bot, chat_id, pending.menu_msg_id, &cfg.bot_name, &fm).await?;
        }
    }

    Ok(())
}

fn extract_telegram_media(msg: &Message) -> Option<(teloxide::types::FileId, u32, String)> {
    if let Some(doc) = msg.document() {
        let name = doc
            .file_name
            .clone()
            .unwrap_or_else(|| format!("file_{}.bin", Local::now().format("%H%M%S")));
        return Some((doc.file.id.clone(), doc.file.size, name));
    }
    if let Some(photos) = msg.photo()
        && let Some(best) = photos.last()
    {
        return Some((
            best.file.id.clone(),
            best.file.size,
            format!("photo_{}.jpg", Local::now().format("%Y%m%d_%H%M%S")),
        ));
    }
    if let Some(video) = msg.video() {
        let name = video
            .file_name
            .clone()
            .unwrap_or_else(|| format!("video_{}.mp4", Local::now().format("%Y%m%d_%H%M%S")));
        return Some((video.file.id.clone(), video.file.size, name));
    }
    if let Some(audio) = msg.audio() {
        let name = audio
            .file_name
            .clone()
            .unwrap_or_else(|| format!("audio_{}.mp3", Local::now().format("%Y%m%d_%H%M%S")));
        return Some((audio.file.id.clone(), audio.file.size, name));
    }
    if let Some(voice) = msg.voice() {
        return Some((
            voice.file.id.clone(),
            voice.file.size,
            format!("voice_{}.ogg", Local::now().format("%Y%m%d_%H%M%S")),
        ));
    }
    None
}

#[allow(clippy::too_many_arguments)]
async fn handle_callback(
    bot: Bot,
    q: CallbackQuery,
    cfg: Arc<Config>,
    capture: CaptureManager,
    live: LiveStreamManager,
    ui_tracker: CaptureUiTracker,
    fm: FileManager,
    power: PowerManager,
) -> ResponseResult<()> {
    let Some(data) = q.data.as_deref() else {
        bot.answer_callback_query(q.id).await?;
        return Ok(());
    };

    if let Some(target) = NavTarget::from_callback_data(data) {
        let _ = fm.take_pending().await;
        let (text, keyboard) =
            render_target(target, &cfg.bot_name, &capture, &live, &fm, &power).await;
        bot.answer_callback_query(q.id.clone()).await?;
        if let Some(msg) = q.regular_message() {
            edit_html_message(&bot, msg.chat.id, msg.id, text, keyboard).await?;
            if target.screen == Screen::Capture {
                ui_tracker
                    .register_menu(msg.chat.id, msg.id, target.origin)
                    .await;
            } else {
                ui_tracker.unregister_menu(msg.chat.id, msg.id).await;
            }
        }
        return Ok(());
    }

    if let Some(cap_cb) = CaptureCallback::from_callback_data(data) {
        let _ = fm.take_pending().await;
        return handle_capture_callback(bot, q, cfg, capture, live, ui_tracker, cap_cb).await;
    }

    if let Some(fm_cb) = FmCallback::from_callback_data(data) {
        return handle_fm_callback(bot, q, cfg, fm, fm_cb).await;
    }

    if let Some(pwr_cb) = PowerCallback::from_callback_data(data) {
        let _ = fm.take_pending().await;
        return handle_power_callback(bot, q, cfg, power, pwr_cb).await;
    }

    bot.answer_callback_query(q.id)
        .text("Unknown action")
        .await?;
    Ok(())
}

async fn handle_fm_callback(
    bot: Bot,
    q: CallbackQuery,
    cfg: Arc<Config>,
    fm: FileManager,
    action: FmCallback,
) -> ResponseResult<()> {
    let Some(msg) = q.regular_message() else {
        bot.answer_callback_query(q.id).await?;
        return Ok(());
    };
    let chat_id = msg.chat.id;
    let msg_id = msg.id;

    match action {
        FmCallback::CancelPrompt => {
            let _ = fm.take_pending().await;
            bot.answer_callback_query(q.id.clone())
                .text("Cancelled")
                .await?;
            refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
        }
        FmCallback::Refresh => {
            bot.answer_callback_query(q.id.clone()).await?;
            refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
        }
        FmCallback::Up => {
            fm.go_up().await;
            bot.answer_callback_query(q.id.clone()).await?;
            refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
        }
        FmCallback::Page(page) => {
            fm.set_page(page).await;
            bot.answer_callback_query(q.id.clone()).await?;
            refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
        }
        FmCallback::CycleSort => {
            let next = fm.cycle_sort().await;
            bot.answer_callback_query(q.id.clone())
                .text(format!("Sorted by {}", next.label()))
                .await?;
            refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
        }
        FmCallback::ToggleHidden => {
            let shown = fm.toggle_hidden().await;
            bot.answer_callback_query(q.id.clone())
                .text(if shown {
                    "Showing dotfiles"
                } else {
                    "Hiding dotfiles"
                })
                .await?;
            refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
        }
        FmCallback::Bookmarks => {
            bot.answer_callback_query(q.id.clone()).await?;
            let (text, kb) = ui::render_fm_bookmarks(&cfg.bot_name);
            edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
        }
        FmCallback::JumpRoot(idx) => {
            let dest = match idx {
                0 => fm.home_dir().to_path_buf(),
                1 => PathBuf::from("/media/Data"),
                2 => {
                    let dl = fm.home_dir().join("Downloads");
                    if dl.is_dir() {
                        dl
                    } else {
                        fm.home_dir().to_path_buf()
                    }
                }
                _ => PathBuf::from("/"),
            };
            if let Err(err) = fm.set_cwd(dest).await {
                bot.answer_callback_query(q.id.clone())
                    .text(truncate_callback_alert(&err))
                    .show_alert(true)
                    .await?;
            } else {
                bot.answer_callback_query(q.id.clone()).await?;
                refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
            }
        }
        FmCallback::Open(id) => {
            let Some(path) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Entry expired, refreshing...")
                    .await?;
                refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
                return Ok(());
            };
            if path.is_dir() {
                if let Err(err) = fm.set_cwd(path).await {
                    bot.answer_callback_query(q.id.clone())
                        .text(truncate_callback_alert(&err))
                        .show_alert(true)
                        .await?;
                } else {
                    bot.answer_callback_query(q.id.clone()).await?;
                    refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
                }
            } else {
                match fm.inspect_path(&path).await {
                    Ok(details) => {
                        bot.answer_callback_query(q.id.clone()).await?;
                        let (text, kb) = ui::render_fm_details(&cfg.bot_name, &details);
                        edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
                    }
                    Err(err) => {
                        bot.answer_callback_query(q.id.clone())
                            .text(truncate_callback_alert(&err))
                            .show_alert(true)
                            .await?;
                    }
                }
            }
        }
        FmCallback::Inspect(id) => {
            let Some(path) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Expired")
                    .await?;
                refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
                return Ok(());
            };
            match fm.inspect_path(&path).await {
                Ok(details) => {
                    bot.answer_callback_query(q.id.clone()).await?;
                    let (text, kb) = ui::render_fm_details(&cfg.bot_name, &details);
                    edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
                }
                Err(err) => {
                    bot.answer_callback_query(q.id.clone())
                        .text(truncate_callback_alert(&err))
                        .show_alert(true)
                        .await?;
                }
            }
        }
        FmCallback::PreviewText(id, page) => {
            let Some(path) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Expired")
                    .await?;
                return Ok(());
            };
            match fm.read_text_preview(&path, page).await {
                Ok(preview) => {
                    bot.answer_callback_query(q.id.clone()).await?;
                    let (text, kb) = ui::render_fm_preview(&preview);
                    edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
                }
                Err(err) => {
                    bot.answer_callback_query(q.id.clone())
                        .text(truncate_callback_alert(&err))
                        .show_alert(true)
                        .await?;
                }
            }
        }
        FmCallback::PreviewPhoto(id) => {
            let Some(path) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Expired")
                    .await?;
                return Ok(());
            };
            bot.answer_callback_query(q.id.clone())
                .text("Sending photo...")
                .await?;
            let bot_name = cfg.bot_name.clone();
            tokio::spawn(async move {
                let _ = bot.send_chat_action(chat_id, ChatAction::UploadPhoto).await;
                let caption = format!(
                    "🖼️ <b>{}</b>\n<code>{}</code>",
                    ui::escape_html(&bot_name),
                    ui::escape_html(&path.display().to_string())
                );
                if let Err(err) = bot
                    .send_photo(chat_id, InputFile::file(&path))
                    .caption(caption)
                    .parse_mode(ParseMode::Html)
                    .await
                {
                    let _ = send_html(
                        &bot,
                        chat_id,
                        format!(
                            "❌ Photo send failed: <code>{}</code>",
                            ui::escape_html(&err.to_string())
                        ),
                        None,
                    )
                    .await;
                }
            });
        }
        FmCallback::Download(id) => {
            let Some(path) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Expired")
                    .await?;
                return Ok(());
            };
            bot.answer_callback_query(q.id.clone())
                .text("Preparing download...")
                .await?;
            let fm_clone = fm.clone();
            tokio::spawn(async move {
                let _ = bot
                    .send_chat_action(chat_id, ChatAction::UploadDocument)
                    .await;
                if path.is_dir() {
                    match fm_clone.zip_to_temp(&path).await {
                        Ok(tmp_zip) => {
                            if tmp_zip.size_bytes > TELEGRAM_MAX_UPLOAD_BYTES {
                                let _ = send_html(
                                    &bot,
                                    chat_id,
                                    "❌ Zipped folder exceeds Telegram's 50 MB bot limit."
                                        .to_string(),
                                    None,
                                )
                                .await;
                            } else {
                                let caption = format!(
                                    "📦 <code>{}</code> ({:.1} MiB)",
                                    ui::escape_html(&path.display().to_string()),
                                    tmp_zip.size_bytes as f64 / (1024.0 * 1024.0)
                                );
                                if let Err(err) = bot
                                    .send_document(chat_id, InputFile::file(&tmp_zip.path))
                                    .caption(caption)
                                    .parse_mode(ParseMode::Html)
                                    .await
                                {
                                    let _ = send_html(
                                        &bot,
                                        chat_id,
                                        format!(
                                            "❌ Upload failed: <code>{}</code>",
                                            ui::escape_html(&err.to_string())
                                        ),
                                        None,
                                    )
                                    .await;
                                }
                            }
                            drop(tmp_zip);
                        }
                        Err(err) => {
                            let _ = send_html(
                                &bot,
                                chat_id,
                                format!("❌ Zip failed: <code>{}</code>", ui::escape_html(&err)),
                                None,
                            )
                            .await;
                        }
                    }
                } else {
                    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    if size > TELEGRAM_MAX_UPLOAD_BYTES {
                        let _ = send_html(
                            &bot,
                            chat_id,
                            "❌ File exceeds Telegram's 50 MB bot upload limit (try Compress .zip first)."
                                .to_string(),
                            None,
                        )
                        .await;
                        return;
                    }
                    let caption = format!(
                        "📄 <code>{}</code>",
                        ui::escape_html(&path.display().to_string())
                    );
                    if let Err(err) = bot
                        .send_document(chat_id, InputFile::file(&path))
                        .caption(caption)
                        .parse_mode(ParseMode::Html)
                        .await
                    {
                        let _ = send_html(
                            &bot,
                            chat_id,
                            format!(
                                "❌ Download failed: <code>{}</code>",
                                ui::escape_html(&err.to_string())
                            ),
                            None,
                        )
                        .await;
                    }
                }
            });
        }
        FmCallback::AskNewFolder => {
            let kind = PromptKind::NewFolder {
                dir: fm.cwd().await,
            };
            start_fm_prompt(&bot, &q, &cfg.bot_name, &fm, chat_id, msg_id, kind).await?;
        }
        FmCallback::AskNewFile => {
            let kind = PromptKind::NewFile {
                dir: fm.cwd().await,
            };
            start_fm_prompt(&bot, &q, &cfg.bot_name, &fm, chat_id, msg_id, kind).await?;
        }
        FmCallback::AskSearch => {
            let kind = PromptKind::Search {
                dir: fm.cwd().await,
            };
            start_fm_prompt(&bot, &q, &cfg.bot_name, &fm, chat_id, msg_id, kind).await?;
        }
        FmCallback::AskUpload => {
            let kind = PromptKind::Upload {
                dir: fm.cwd().await,
            };
            start_fm_prompt(&bot, &q, &cfg.bot_name, &fm, chat_id, msg_id, kind).await?;
        }
        FmCallback::AskRename(id) => {
            let Some(target) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Expired")
                    .await?;
                return Ok(());
            };
            start_fm_prompt(
                &bot,
                &q,
                &cfg.bot_name,
                &fm,
                chat_id,
                msg_id,
                PromptKind::Rename { target },
            )
            .await?;
        }
        FmCallback::AskEditText(id) => {
            let Some(path) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Expired")
                    .await?;
                return Ok(());
            };
            start_fm_prompt(
                &bot,
                &q,
                &cfg.bot_name,
                &fm,
                chat_id,
                msg_id,
                PromptKind::WritePath { path },
            )
            .await?;
        }
        FmCallback::Copy(id) | FmCallback::Cut(id) => {
            let Some(path) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Expired")
                    .await?;
                return Ok(());
            };
            let is_cut = matches!(action, FmCallback::Cut(_));
            fm.set_clipboard(Some(if is_cut {
                ClipboardOp::Cut(path)
            } else {
                ClipboardOp::Copy(path)
            }))
            .await;
            bot.answer_callback_query(q.id.clone())
                .text(if is_cut {
                    "Cut to clipboard — go to destination and tap Paste"
                } else {
                    "Copied to clipboard — go to destination and tap Paste"
                })
                .await?;
            refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
        }
        FmCallback::ClearClip => {
            fm.set_clipboard(None).await;
            bot.answer_callback_query(q.id.clone())
                .text("Clipboard cleared")
                .await?;
            refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
        }
        FmCallback::Paste => {
            let cwd = fm.cwd().await;
            match fm.paste_clipboard(&cwd).await {
                Ok(dest) => {
                    bot.answer_callback_query(q.id.clone())
                        .text(format!(
                            "Pasted {}",
                            dest.file_name().and_then(|n| n.to_str()).unwrap_or("item")
                        ))
                        .await?;
                    refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
                }
                Err(err) => {
                    bot.answer_callback_query(q.id.clone())
                        .text(truncate_callback_alert(&err))
                        .show_alert(true)
                        .await?;
                }
            }
        }
        FmCallback::Compress(id) => {
            let Some(path) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Expired")
                    .await?;
                return Ok(());
            };
            bot.answer_callback_query(q.id.clone())
                .text("Compressing...")
                .await?;
            let fm_clone = fm.clone();
            let bot_name = cfg.bot_name.clone();
            tokio::spawn(async move {
                match fm_clone.compress_in_place(&path).await {
                    Ok(zip_path) => {
                        let _ = send_html(
                            &bot,
                            chat_id,
                            format!(
                                "✅ Created archive: <code>{}</code>",
                                ui::escape_html(&zip_path.display().to_string())
                            ),
                            None,
                        )
                        .await;
                        let _ =
                            refresh_fm_message(&bot, chat_id, msg_id, &bot_name, &fm_clone).await;
                    }
                    Err(err) => {
                        let _ = send_html(
                            &bot,
                            chat_id,
                            format!("❌ Compress failed: <code>{}</code>", ui::escape_html(&err)),
                            None,
                        )
                        .await;
                    }
                }
            });
        }
        FmCallback::Extract(id) => {
            let Some(path) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Expired")
                    .await?;
                return Ok(());
            };
            bot.answer_callback_query(q.id.clone())
                .text("Extracting...")
                .await?;
            let fm_clone = fm.clone();
            let bot_name = cfg.bot_name.clone();
            tokio::spawn(async move {
                match fm_clone.extract_archive(&path).await {
                    Ok(dest_dir) => {
                        let _ = send_html(
                            &bot,
                            chat_id,
                            format!(
                                "✅ Extracted to <code>{}</code>",
                                ui::escape_html(&dest_dir.display().to_string())
                            ),
                            None,
                        )
                        .await;
                        let _ =
                            refresh_fm_message(&bot, chat_id, msg_id, &bot_name, &fm_clone).await;
                    }
                    Err(err) => {
                        let _ = send_html(
                            &bot,
                            chat_id,
                            format!("❌ Extract failed: <code>{}</code>", ui::escape_html(&err)),
                            None,
                        )
                        .await;
                    }
                }
            });
        }
        FmCallback::Corrupt(id) => {
            let Some(path) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Expired")
                    .await?;
                return Ok(());
            };
            bot.answer_callback_query(q.id.clone())
                .text("Corrupting file...")
                .await?;
            let fm_clone = fm.clone();
            let bot_name = cfg.bot_name.clone();
            tokio::spawn(async move {
                match fm_clone.corrupt_file(&path).await {
                    Ok(()) => {
                        if let Ok(details) = fm_clone.inspect_path(&path).await {
                            let (text, kb) = ui::render_fm_details(&bot_name, &details);
                            let _ = edit_html_message(&bot, chat_id, msg_id, text, kb).await;
                        }
                    }
                    Err(err) => {
                        let _ = send_html(
                            &bot,
                            chat_id,
                            format!("❌ Corrupt failed: <code>{}</code>", ui::escape_html(&err)),
                            None,
                        )
                        .await;
                    }
                }
            });
        }
        FmCallback::Uncorrupt(id) => {
            let Some(path) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Expired")
                    .await?;
                return Ok(());
            };
            bot.answer_callback_query(q.id.clone())
                .text("Restoring file...")
                .await?;
            let fm_clone = fm.clone();
            let bot_name = cfg.bot_name.clone();
            tokio::spawn(async move {
                match fm_clone.uncorrupt_file(&path).await {
                    Ok(()) => {
                        if let Ok(details) = fm_clone.inspect_path(&path).await {
                            let (text, kb) = ui::render_fm_details(&bot_name, &details);
                            let _ = edit_html_message(&bot, chat_id, msg_id, text, kb).await;
                        }
                    }
                    Err(err) => {
                        let _ = send_html(
                            &bot,
                            chat_id,
                            format!(
                                "❌ Uncorrupt failed: <code>{}</code>",
                                ui::escape_html(&err)
                            ),
                            None,
                        )
                        .await;
                    }
                }
            });
        }
        FmCallback::AskDelete(id) => {
            let Some(path) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Expired")
                    .await?;
                return Ok(());
            };
            match fm.inspect_path(&path).await {
                Ok(details) => {
                    bot.answer_callback_query(q.id.clone()).await?;
                    let (text, kb) = ui::render_fm_delete_confirm(&details);
                    edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
                }
                Err(err) => {
                    bot.answer_callback_query(q.id.clone())
                        .text(truncate_callback_alert(&err))
                        .show_alert(true)
                        .await?;
                }
            }
        }
        FmCallback::ConfirmDelete(id) => {
            let Some(path) = fm.resolve_id(id).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Expired")
                    .await?;
                refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
                return Ok(());
            };
            if fm.cwd().await == path {
                fm.go_up().await;
            }
            match fm.delete_path(&path).await {
                Ok(()) => {
                    bot.answer_callback_query(q.id.clone())
                        .text("Deleted")
                        .await?;
                    refresh_fm_message(&bot, chat_id, msg_id, &cfg.bot_name, &fm).await?;
                }
                Err(err) => {
                    bot.answer_callback_query(q.id.clone())
                        .text(truncate_callback_alert(&err))
                        .show_alert(true)
                        .await?;
                }
            }
        }
    }

    Ok(())
}

async fn start_fm_prompt(
    bot: &Bot,
    q: &CallbackQuery,
    bot_name: &str,
    fm: &FileManager,
    chat_id: ChatId,
    msg_id: MessageId,
    kind: PromptKind,
) -> ResponseResult<()> {
    let (text, kb) = ui::render_fm_prompt(bot_name, &kind);
    fm.set_pending(Some(PendingPrompt {
        menu_msg_id: msg_id,
        kind,
    }))
    .await;
    bot.answer_callback_query(q.id.clone()).await?;
    edit_html_message(bot, chat_id, msg_id, text, kb).await
}

async fn refresh_fm_message(
    bot: &Bot,
    chat_id: ChatId,
    msg_id: MessageId,
    bot_name: &str,
    fm: &FileManager,
) -> ResponseResult<()> {
    match fm.list_current().await {
        Ok(listing) => {
            let (text, kb) = ui::render_fm_directory(bot_name, &listing);
            edit_html_message(bot, chat_id, msg_id, text, kb).await
        }
        Err(err) => {
            let text = format!(
                "📁 <b>{} — File Manager</b>\n\n❌ <code>{}</code>",
                ui::escape_html(bot_name),
                ui::escape_html(&err)
            );
            let kb = InlineKeyboardMarkup::new(vec![vec![
                teloxide::types::InlineKeyboardButton::callback(
                    "⬆️ Up",
                    FmCallback::Up.to_callback_data(),
                ),
                teloxide::types::InlineKeyboardButton::callback(
                    "🔖 Places",
                    FmCallback::Bookmarks.to_callback_data(),
                ),
            ]]);
            edit_html_message(bot, chat_id, msg_id, text, kb).await
        }
    }
}

async fn handle_capture_callback(
    bot: Bot,
    q: CallbackQuery,
    cfg: Arc<Config>,
    capture: CaptureManager,
    live: LiveStreamManager,
    ui_tracker: CaptureUiTracker,
    cb: CaptureCallback,
) -> ResponseResult<()> {
    let chat_id = q
        .regular_message()
        .map(|m| m.chat.id)
        .unwrap_or(cfg.owner_chat_id);

    if let Some(msg) = q.regular_message()
        && msg.text().is_some_and(|t| t.contains("Capture Toolkit"))
    {
        ui_tracker
            .register_menu(msg.chat.id, msg.id, cb.origin)
            .await;
    }

    match cb.action {
        CaptureAction::Screenshot => {
            bot.answer_callback_query(q.id.clone())
                .text("Capturing screenshot...")
                .await?;
            tokio::spawn(async move {
                let _ = bot.send_chat_action(chat_id, ChatAction::UploadPhoto).await;
                match capture.capture_screenshot().await {
                    Ok(jpeg) => {
                        let fname =
                            format!("screenshot_{}.jpg", Local::now().format("%Y%m%d_%H%M%S"));
                        let caption = format!(
                            "🖥️ <b>{} — Screenshot</b>\n<code>{}</code>",
                            ui::escape_html(&cfg.bot_name),
                            Local::now().format("%d %b %Y, %I:%M:%S %p")
                        );
                        if let Err(err) = send_photo_html(
                            &bot,
                            chat_id,
                            InputFile::memory(jpeg).file_name(fname),
                            caption,
                        )
                        .await
                        {
                            log::error!("Failed sending screenshot: {err}");
                        }
                    }
                    Err(err) => {
                        let _ = send_html(
                            &bot,
                            chat_id,
                            format!(
                                "❌ Screenshot failed: <code>{}</code>",
                                ui::escape_html(&err)
                            ),
                            None,
                        )
                        .await;
                    }
                }
            });
        }
        CaptureAction::WebcamPic => {
            bot.answer_callback_query(q.id.clone())
                .text("Capturing webcam photo...")
                .await?;
            tokio::spawn(async move {
                let _ = bot.send_chat_action(chat_id, ChatAction::UploadPhoto).await;
                match capture.camera().capture_jpeg().await {
                    Ok(jpeg) => {
                        let fname = format!("webcam_{}.jpg", Local::now().format("%Y%m%d_%H%M%S"));
                        let caption = format!(
                            "📸 <b>{} — Webcam Snap</b>\n<code>{}</code>",
                            ui::escape_html(&cfg.bot_name),
                            Local::now().format("%d %b %Y, %I:%M:%S %p")
                        );
                        if let Err(err) = send_photo_html(
                            &bot,
                            chat_id,
                            InputFile::memory(jpeg).file_name(fname),
                            caption,
                        )
                        .await
                        {
                            log::error!("Failed sending webcam snap: {err}");
                        }
                    }
                    Err(err) => {
                        sync_capture_menus(&bot, &cfg.bot_name, &capture, &live, &ui_tracker).await;
                        let _ = send_html(
                            &bot,
                            chat_id,
                            format!(
                                "❌ Webcam snap failed: <code>{}</code>",
                                ui::escape_html(&err)
                            ),
                            None,
                        )
                        .await;
                    }
                }
            });
        }
        CaptureAction::ScreenStart | CaptureAction::WebcamStart | CaptureAction::MicStart => {
            let kind = match cb.action {
                CaptureAction::ScreenStart => RecordingKind::Screen,
                CaptureAction::WebcamStart => RecordingKind::Webcam,
                _ => RecordingKind::Mic,
            };

            match capture.start_recording(kind).await {
                Ok(()) => {
                    bot.answer_callback_query(q.id.clone())
                        .text("Recording started")
                        .await?;
                    sync_capture_menus(&bot, &cfg.bot_name, &capture, &live, &ui_tracker).await;
                }
                Err(err) => {
                    bot.answer_callback_query(q.id.clone())
                        .text(truncate_callback_alert(&err))
                        .show_alert(true)
                        .await?;
                    sync_capture_menus(&bot, &cfg.bot_name, &capture, &live, &ui_tracker).await;
                }
            }
        }
        CaptureAction::ScreenStop | CaptureAction::WebcamStop | CaptureAction::MicStop => {
            let kind = match cb.action {
                CaptureAction::ScreenStop => RecordingKind::Screen,
                CaptureAction::WebcamStop => RecordingKind::Webcam,
                _ => RecordingKind::Mic,
            };

            let Some(active) = capture.take_recording(kind).await else {
                bot.answer_callback_query(q.id.clone())
                    .text("Already stopped")
                    .await?;
                sync_capture_menus(&bot, &cfg.bot_name, &capture, &live, &ui_tracker).await;
                return Ok(());
            };

            bot.answer_callback_query(q.id.clone())
                .text("Finalizing & uploading...")
                .await?;
            sync_capture_menus(&bot, &cfg.bot_name, &capture, &live, &ui_tracker).await;

            tokio::spawn(async move {
                finalize_and_upload(bot, chat_id, cfg.bot_name.clone(), kind, active).await;
            });
        }
        CaptureAction::LiveCamOnly
        | CaptureAction::LiveCamAudio
        | CaptureAction::LiveMicOnly
        | CaptureAction::LiveTgRtmp => {
            let mode = match cb.action {
                CaptureAction::LiveCamOnly => LiveMode::WebcamOnly,
                CaptureAction::LiveCamAudio => LiveMode::WebcamWithAudio,
                CaptureAction::LiveMicOnly => LiveMode::MicOnly,
                _ => LiveMode::TelegramRtmp,
            };
            bot.answer_callback_query(q.id.clone())
                .text("Starting live stream...")
                .await?;

            tokio::spawn(async move {
                match live.start_stream(mode).await {
                    Ok(status) => {
                        let (msg_text, msg_kb) =
                            ui::render_live_started_message(&cfg.bot_name, &status);
                        if let Ok(sent) = send_html(&bot, chat_id, msg_text, Some(msg_kb)).await {
                            ui_tracker
                                .set_live_card(Some((sent.chat.id, sent.id)))
                                .await;
                        }
                        sync_capture_menus(&bot, &cfg.bot_name, &capture, &live, &ui_tracker).await;
                    }
                    Err(err) => {
                        sync_capture_menus(&bot, &cfg.bot_name, &capture, &live, &ui_tracker).await;
                        let _ = send_html(
                            &bot,
                            chat_id,
                            format!(
                                "❌ Live stream failed: <code>{}</code>",
                                ui::escape_html(&err)
                            ),
                            None,
                        )
                        .await;
                    }
                }
            });
        }
        CaptureAction::LiveStop => {
            let stopped = live.stop_stream().await;
            let toast = match stopped {
                Some((mode, secs)) => format!(
                    "Stopped {} ({})",
                    mode.short_label(),
                    telemetry::format_duration(secs)
                ),
                None => "No active live stream".to_string(),
            };
            bot.answer_callback_query(q.id.clone()).text(&toast).await?;

            let clicked_card = q
                .regular_message()
                .filter(|m| !m.text().is_some_and(|t| t.contains("Capture Toolkit")))
                .map(|m| (m.chat.id, m.id));

            sync_after_live_stop(
                &bot,
                &cfg.bot_name,
                &capture,
                &live,
                &ui_tracker,
                stopped.map(|(m, s)| (m, s, None)),
                clicked_card,
            )
            .await;
        }
    }

    Ok(())
}

async fn finalize_and_upload(
    bot: Bot,
    chat_id: ChatId,
    bot_name: String,
    kind: RecordingKind,
    active: ActiveRecording,
) {
    match CaptureManager::finalize_recording(active).await {
        Ok(rec) => {
            let duration_u32 = u32::try_from(rec.duration_secs).unwrap_or(u32::MAX);
            let size_mb = rec.size_bytes as f64 / (1024.0 * 1024.0);
            let send_res = match kind {
                RecordingKind::Screen | RecordingKind::Webcam => {
                    let label = if kind == RecordingKind::Screen {
                        "Screen Recording"
                    } else {
                        "Webcam Video"
                    };
                    let _ = bot.send_chat_action(chat_id, ChatAction::UploadVideo).await;
                    let audio_tag = if rec.has_audio {
                        "with audio"
                    } else {
                        "video only"
                    };
                    let caption = format!(
                        "🎬 <b>{} — {}</b>\n<code>{}s · {:.1} MiB · {}</code>",
                        ui::escape_html(&bot_name),
                        label,
                        rec.duration_secs,
                        size_mb,
                        audio_tag
                    );
                    bot.send_video(chat_id, InputFile::file(&rec.path))
                        .duration(duration_u32)
                        .supports_streaming(true)
                        .caption(caption)
                        .parse_mode(ParseMode::Html)
                        .await
                }
                RecordingKind::Mic => {
                    let _ = bot.send_chat_action(chat_id, ChatAction::UploadVoice).await;
                    let caption = format!(
                        "🎙️ <b>{} — Mic Audio</b>\n<code>{}s · {:.2} MiB</code>",
                        ui::escape_html(&bot_name),
                        rec.duration_secs,
                        size_mb
                    );
                    bot.send_voice(chat_id, InputFile::file(&rec.path))
                        .duration(duration_u32)
                        .caption(caption)
                        .parse_mode(ParseMode::Html)
                        .await
                }
            };
            if let Err(err) = send_res {
                log::error!("Failed uploading {kind:?} recording: {err}");
                let _ = send_html(
                    &bot,
                    chat_id,
                    format!(
                        "❌ Upload failed: <code>{}</code>",
                        ui::escape_html(&err.to_string())
                    ),
                    None,
                )
                .await;
            }
            drop(rec);
        }
        Err(err) => {
            log::error!("Failed finalizing {kind:?} recording: {err}");
            let _ = send_html(
                &bot,
                chat_id,
                format!(
                    "❌ Recording failed: <code>{}</code>",
                    ui::escape_html(&err)
                ),
                None,
            )
            .await;
        }
    }
}

async fn sync_capture_menus(
    bot: &Bot,
    bot_name: &str,
    capture: &CaptureManager,
    live: &LiveStreamManager,
    ui_tracker: &CaptureUiTracker,
) {
    let menus = ui_tracker.snapshot_menus().await;
    if menus.is_empty() {
        return;
    }
    let status = capture.status().await;
    let live_status = live.status().await;
    let rtmp_cfg = live.rtmp_configured();
    let text = ui::render_capture_menu(bot_name, &status, live_status.as_ref());

    for (chat_id, msg_id, origin) in menus {
        let kb = ui::capture_keyboard(origin, &status, live_status.as_ref(), rtmp_cfg);
        if let Err(err) = edit_html_message(bot, chat_id, msg_id, text.clone(), kb).await {
            let err_str = err.to_string();
            if err_str.contains("message to edit not found")
                || err_str.contains("message can't be edited")
            {
                ui_tracker.unregister_menu(chat_id, msg_id).await;
            }
        }
    }
}

async fn sync_after_live_stop(
    bot: &Bot,
    bot_name: &str,
    capture: &CaptureManager,
    live: &LiveStreamManager,
    ui_tracker: &CaptureUiTracker,
    stopped: Option<(LiveMode, u64, Option<&str>)>,
    clicked_card: Option<(ChatId, MessageId)>,
) {
    let done_text = ui::render_live_stopped_message(bot_name, stopped);
    let tracked_card = ui_tracker.take_live_card().await;
    if let Some(card) = tracked_card {
        let _ = edit_html_message(
            bot,
            card.0,
            card.1,
            done_text.clone(),
            InlineKeyboardMarkup::default(),
        )
        .await;
    }
    if let Some(clicked) = clicked_card
        && Some(clicked) != tracked_card
    {
        let _ = edit_html_message(
            bot,
            clicked.0,
            clicked.1,
            done_text,
            InlineKeyboardMarkup::default(),
        )
        .await;
    }
    sync_capture_menus(bot, bot_name, capture, live, ui_tracker).await;
}

async fn edit_html_message(
    bot: &Bot,
    chat_id: ChatId,
    msg_id: MessageId,
    text: String,
    keyboard: InlineKeyboardMarkup,
) -> ResponseResult<()> {
    let edit_res = bot
        .edit_message_text(chat_id, msg_id, text)
        .parse_mode(ParseMode::Html)
        .link_preview_options(disabled_link_preview())
        .reply_markup(keyboard)
        .await;

    if let Err(err) = edit_res {
        let err_str = err.to_string();
        if !err_str.contains("message is not modified") {
            return Err(err);
        }
    }
    Ok(())
}

async fn render_target(
    target: NavTarget,
    bot_name: &str,
    capture: &CaptureManager,
    live: &LiveStreamManager,
    fm: &FileManager,
    power: &PowerManager,
) -> (String, InlineKeyboardMarkup) {
    match (target.origin, target.screen) {
        (Origin::Boot, Screen::Home) => {
            let snap = telemetry::collect_snapshot_async(false).await;
            (
                ui::render_boot_message(bot_name, &snap),
                ui::keyboard_for(target),
            )
        }
        (Origin::Start, Screen::Home) => {
            let snap = telemetry::collect_snapshot_async(false).await;
            (
                ui::render_start_message(bot_name, &snap),
                ui::keyboard_for(target),
            )
        }
        (_, Screen::Status) => {
            let snap = telemetry::collect_snapshot_async(false).await;
            (
                ui::render_status_message(bot_name, &snap),
                ui::keyboard_for(target),
            )
        }
        (_, Screen::Temps) => {
            let snap = telemetry::collect_snapshot_async(false).await;
            (
                ui::render_temps_message(bot_name, &snap),
                ui::keyboard_for(target),
            )
        }
        (_, Screen::Procs) => {
            let snap = telemetry::collect_snapshot_async(true).await;
            (
                ui::render_procs_message(bot_name, &snap),
                ui::keyboard_for(target),
            )
        }
        (origin, Screen::Capture) => {
            let status = capture.status().await;
            let live_status = live.status().await;
            (
                ui::render_capture_menu(bot_name, &status, live_status.as_ref()),
                ui::capture_keyboard(
                    origin,
                    &status,
                    live_status.as_ref(),
                    live.rtmp_configured(),
                ),
            )
        }
        (_, Screen::Files) => match fm.list_current().await {
            Ok(listing) => ui::render_fm_directory(bot_name, &listing),
            Err(err) => (
                format!(
                    "📁 <b>{} — File Manager</b>\n\n❌ <code>{}</code>",
                    ui::escape_html(bot_name),
                    ui::escape_html(&err)
                ),
                ui::keyboard_for(target),
            ),
        },
        (_, Screen::Power) => {
            let status = power.status().await;
            ui::render_power_menu(bot_name, &status)
        }
        (_, Screen::Help) => (
            ui::render_help_message(bot_name, &Command::descriptions().to_string()),
            ui::keyboard_for(target),
        ),
    }
}

async fn handle_power_callback(
    bot: Bot,
    q: CallbackQuery,
    cfg: Arc<Config>,
    power: PowerManager,
    action: PowerCallback,
) -> ResponseResult<()> {
    let Some(msg) = q.regular_message() else {
        bot.answer_callback_query(q.id).await?;
        return Ok(());
    };
    let chat_id = msg.chat.id;
    let msg_id = msg.id;

    match action {
        PowerCallback::Refresh => {
            bot.answer_callback_query(q.id.clone()).await?;
            let status = power.status().await;
            let (text, kb) = ui::render_power_menu(&cfg.bot_name, &status);
            edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
        }
        PowerCallback::Lock => match power.lock_screen().await {
            Ok(()) => {
                bot.answer_callback_query(q.id.clone())
                    .text("PC locked")
                    .await?;
                let status = power.status().await;
                let (text, kb) = ui::render_power_menu(&cfg.bot_name, &status);
                edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
            }
            Err(err) => {
                bot.answer_callback_query(q.id.clone())
                    .text(truncate_callback_alert(&err))
                    .show_alert(true)
                    .await?;
            }
        },
        PowerCallback::DisplayOff | PowerCallback::DisplayOn => {
            let off = matches!(action, PowerCallback::DisplayOff);
            match power.set_display_power(off).await {
                Ok(()) => {
                    bot.answer_callback_query(q.id.clone())
                        .text(if off {
                            "Display turned off"
                        } else {
                            "Display turned on"
                        })
                        .await?;
                    let status = power.status().await;
                    let (text, kb) = ui::render_power_menu(&cfg.bot_name, &status);
                    edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
                }
                Err(err) => {
                    bot.answer_callback_query(q.id.clone())
                        .text(truncate_callback_alert(&err))
                        .show_alert(true)
                        .await?;
                }
            }
        }
        PowerCallback::Suspend => match power.suspend_now().await {
            Ok(()) => {
                bot.answer_callback_query(q.id.clone())
                    .text("Suspending PC...")
                    .await?;
            }
            Err(err) => {
                bot.answer_callback_query(q.id.clone())
                    .text(truncate_callback_alert(&err))
                    .show_alert(true)
                    .await?;
            }
        },
        PowerCallback::AskShutdown => {
            bot.answer_callback_query(q.id.clone()).await?;
            let (text, kb) =
                ui::render_power_confirm("Shutdown PC", PowerCallback::ConfirmShutdown);
            edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
        }
        PowerCallback::AskReboot => {
            bot.answer_callback_query(q.id.clone()).await?;
            let (text, kb) = ui::render_power_confirm("Restart PC", PowerCallback::ConfirmReboot);
            edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
        }
        PowerCallback::AskLogout => {
            bot.answer_callback_query(q.id.clone()).await?;
            let (text, kb) =
                ui::render_power_confirm("Log Out Session", PowerCallback::ConfirmLogout);
            edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
        }
        PowerCallback::ConfirmShutdown => {
            bot.answer_callback_query(q.id.clone())
                .text("Shutting down...")
                .await?;
            let _ = edit_html_message(
                &bot,
                chat_id,
                msg_id,
                format!(
                    "⏻ <b>{}</b>\nShutting down PC now...",
                    ui::escape_html(&cfg.bot_name)
                ),
                InlineKeyboardMarkup::default(),
            )
            .await;
            if let Err(err) = power.shutdown_now().await {
                let _ = send_html(
                    &bot,
                    chat_id,
                    format!("❌ Shutdown failed: <code>{}</code>", ui::escape_html(&err)),
                    None,
                )
                .await;
            }
        }
        PowerCallback::ConfirmReboot => {
            bot.answer_callback_query(q.id.clone())
                .text("Restarting...")
                .await?;
            let _ = edit_html_message(
                &bot,
                chat_id,
                msg_id,
                format!(
                    "🔄 <b>{}</b>\nRestarting PC now...",
                    ui::escape_html(&cfg.bot_name)
                ),
                InlineKeyboardMarkup::default(),
            )
            .await;
            if let Err(err) = power.reboot_now().await {
                let _ = send_html(
                    &bot,
                    chat_id,
                    format!("❌ Restart failed: <code>{}</code>", ui::escape_html(&err)),
                    None,
                )
                .await;
            }
        }
        PowerCallback::ConfirmLogout => {
            bot.answer_callback_query(q.id.clone())
                .text("Logging out...")
                .await?;
            if let Err(err) = power.logout_user().await {
                let _ = send_html(
                    &bot,
                    chat_id,
                    format!("❌ Log out failed: <code>{}</code>", ui::escape_html(&err)),
                    None,
                )
                .await;
            } else {
                let status = power.status().await;
                let (text, kb) = ui::render_power_menu(&cfg.bot_name, &status);
                edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
            }
        }
        PowerCallback::TimerMenu => {
            bot.answer_callback_query(q.id.clone()).await?;
            let (text, kb) = ui::render_power_timer_menu(&cfg.bot_name);
            edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
        }
        PowerCallback::ScheduleShutdown(mins) => {
            let info = power.schedule_power(ScheduledKind::Shutdown, mins).await;
            bot.answer_callback_query(q.id.clone())
                .text(format!(
                    "Shutdown scheduled in {mins}m ({})",
                    info.fires_at.format("%I:%M %p")
                ))
                .await?;
            let status = power.status().await;
            let (text, kb) = ui::render_power_menu(&cfg.bot_name, &status);
            edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
        }
        PowerCallback::ScheduleReboot(mins) => {
            let info = power.schedule_power(ScheduledKind::Reboot, mins).await;
            bot.answer_callback_query(q.id.clone())
                .text(format!(
                    "Restart scheduled in {mins}m ({})",
                    info.fires_at.format("%I:%M %p")
                ))
                .await?;
            let status = power.status().await;
            let (text, kb) = ui::render_power_menu(&cfg.bot_name, &status);
            edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
        }
        PowerCallback::CancelTimer => {
            let cancelled = power.cancel_timer().await;
            bot.answer_callback_query(q.id.clone())
                .text(if cancelled {
                    "Timer cancelled"
                } else {
                    "No active timer"
                })
                .await?;
            let status = power.status().await;
            let (text, kb) = ui::render_power_menu(&cfg.bot_name, &status);
            edit_html_message(&bot, chat_id, msg_id, text, kb).await?;
        }
    }

    Ok(())
}

/// Telegram limits `answerCallbackQuery` alert text to 200 characters.
fn truncate_callback_alert(text: &str) -> String {
    let mut out: String = text.chars().take(195).collect();
    if text.chars().count() > 195 {
        out.push_str("...");
    }
    out
}

/// Send an HTML-formatted message with link previews disabled.
pub async fn send_html(
    bot: &Bot,
    chat_id: ChatId,
    text: String,
    keyboard: Option<InlineKeyboardMarkup>,
) -> ResponseResult<Message> {
    let mut req = bot
        .send_message(chat_id, text)
        .parse_mode(ParseMode::Html)
        .link_preview_options(disabled_link_preview());

    if let Some(kb) = keyboard {
        req = req.reply_markup(kb);
    }

    req.await
}

/// Send an HTML-captioned photo from memory.
pub async fn send_photo_html(
    bot: &Bot,
    chat_id: ChatId,
    photo: InputFile,
    caption: String,
) -> ResponseResult<Message> {
    bot.send_photo(chat_id, photo)
        .caption(caption)
        .parse_mode(ParseMode::Html)
        .await
}

fn disabled_link_preview() -> LinkPreviewOptions {
    LinkPreviewOptions {
        is_disabled: true,
        url: None,
        prefer_small_media: false,
        prefer_large_media: false,
        show_above_text: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn capture_ui_tracker_deduplicates_and_bounds_menus() {
        let tracker = CaptureUiTracker::default();
        let chat = ChatId(100);
        for i in 1..=8 {
            tracker.register_menu(chat, MessageId(i), Origin::Start).await;
        }
        let menus = tracker.snapshot_menus().await;
        assert_eq!(menus.len(), 6);
        assert_eq!(menus[0].1, MessageId(3));

        tracker.unregister_menu(chat, MessageId(5)).await;
        assert_eq!(tracker.snapshot_menus().await.len(), 5);

        tracker.set_live_card(Some((chat, MessageId(99)))).await;
        assert_eq!(tracker.take_live_card().await, Some((chat, MessageId(99))));
        assert_eq!(tracker.take_live_card().await, None);
    }
}
