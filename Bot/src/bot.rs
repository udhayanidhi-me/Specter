use std::sync::Arc;

use chrono::Local;
use teloxide::{
    dispatching::UpdateHandler,
    prelude::*,
    types::{ChatAction, InlineKeyboardMarkup, InputFile, LinkPreviewOptions, ParseMode},
    utils::command::BotCommands,
};

use crate::{
    capture::{ActiveRecording, CaptureManager, RecordingKind},
    config::Config,
    telemetry,
    ui::{self, CaptureAction, CaptureCallback, NavTarget, Origin, Screen},
};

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
    #[command(description = "display available commands")]
    Help,
}

/// Build the dptree handler enforcing owner-only access.
pub fn build_handler() -> UpdateHandler<teloxide::RequestError> {
    let command_handler = Update::filter_message()
        .filter(|msg: Message, cfg: Arc<Config>| msg.chat.id == cfg.owner_chat_id)
        .filter_command::<Command>()
        .endpoint(handle_command);

    let callback_handler = Update::filter_callback_query()
        .filter(|q: CallbackQuery, cfg: Arc<Config>| {
            i64::try_from(q.from.id.0).is_ok_and(|uid| uid == cfg.owner_chat_id.0)
        })
        .endpoint(handle_callback);

    dptree::entry()
        .branch(command_handler)
        .branch(callback_handler)
}

async fn handle_command(
    bot: Bot,
    msg: Message,
    cmd: Command,
    cfg: Arc<Config>,
    capture: CaptureManager,
) -> ResponseResult<()> {
    let screen = match cmd {
        Command::Start => Screen::Home,
        Command::Status => Screen::Status,
        Command::Temps => Screen::Temps,
        Command::Procs => Screen::Procs,
        Command::Capture => Screen::Capture,
        Command::Help => Screen::Help,
    };

    let target = NavTarget::new(Origin::Start, screen);
    let (text, keyboard) = render_target(target, &cfg.bot_name, &capture).await;
    send_html(&bot, msg.chat.id, text, Some(keyboard)).await?;
    Ok(())
}

async fn handle_callback(
    bot: Bot,
    q: CallbackQuery,
    cfg: Arc<Config>,
    capture: CaptureManager,
) -> ResponseResult<()> {
    let Some(data) = q.data.as_deref() else {
        bot.answer_callback_query(q.id).await?;
        return Ok(());
    };

    if let Some(target) = NavTarget::from_callback_data(data) {
        let (text, keyboard) = render_target(target, &cfg.bot_name, &capture).await;
        bot.answer_callback_query(q.id.clone()).await?;
        if let Some(msg) = q.regular_message() {
            edit_html_message(&bot, msg.chat.id, msg.id, text, keyboard).await?;
        }
        return Ok(());
    }

    if let Some(cap_cb) = CaptureCallback::from_callback_data(data) {
        return handle_capture_callback(bot, q, cfg, capture, cap_cb).await;
    }

    bot.answer_callback_query(q.id)
        .text("Unknown action")
        .await?;
    Ok(())
}

async fn handle_capture_callback(
    bot: Bot,
    q: CallbackQuery,
    cfg: Arc<Config>,
    capture: CaptureManager,
    cb: CaptureCallback,
) -> ResponseResult<()> {
    let chat_id = q
        .regular_message()
        .map(|m| m.chat.id)
        .unwrap_or(cfg.owner_chat_id);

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
                    refresh_capture_menu(&bot, &q, &cfg.bot_name, &capture, cb.origin).await?;
                }
                Err(err) => {
                    bot.answer_callback_query(q.id.clone())
                        .text(truncate_callback_alert(&err))
                        .show_alert(true)
                        .await?;
                    refresh_capture_menu(&bot, &q, &cfg.bot_name, &capture, cb.origin).await?;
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
                refresh_capture_menu(&bot, &q, &cfg.bot_name, &capture, cb.origin).await?;
                return Ok(());
            };

            bot.answer_callback_query(q.id.clone())
                .text("Finalizing & uploading...")
                .await?;
            refresh_capture_menu(&bot, &q, &cfg.bot_name, &capture, cb.origin).await?;

            tokio::spawn(async move {
                finalize_and_upload(bot, chat_id, cfg.bot_name.clone(), kind, active).await;
            });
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
            // Keep `rec` alive until upload completes, then drop to delete temp file.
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

async fn refresh_capture_menu(
    bot: &Bot,
    q: &CallbackQuery,
    bot_name: &str,
    capture: &CaptureManager,
    origin: Origin,
) -> ResponseResult<()> {
    if let Some(msg) = q.regular_message() {
        let status = capture.status().await;
        let text = ui::render_capture_menu(bot_name, &status);
        let kb = ui::capture_keyboard(origin, &status);
        edit_html_message(bot, msg.chat.id, msg.id, text, kb).await?;
    }
    Ok(())
}

async fn edit_html_message(
    bot: &Bot,
    chat_id: ChatId,
    msg_id: teloxide::types::MessageId,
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
            (
                ui::render_capture_menu(bot_name, &status),
                ui::capture_keyboard(origin, &status),
            )
        }
        (_, Screen::Help) => (
            ui::render_help_message(bot_name, &Command::descriptions().to_string()),
            ui::keyboard_for(target),
        ),
    }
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
