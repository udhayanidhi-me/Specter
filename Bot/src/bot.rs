use std::sync::Arc;

use teloxide::{
    dispatching::UpdateHandler,
    prelude::*,
    types::{InlineKeyboardMarkup, InputFile, LinkPreviewOptions, ParseMode},
    utils::command::BotCommands,
};

use crate::{
    config::Config,
    telemetry,
    ui::{self, NavTarget, Origin, Screen},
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
) -> ResponseResult<()> {
    let screen = match cmd {
        Command::Start => Screen::Home,
        Command::Status => Screen::Status,
        Command::Temps => Screen::Temps,
        Command::Procs => Screen::Procs,
        Command::Help => Screen::Help,
    };

    let target = NavTarget::new(Origin::Start, screen);
    let (text, keyboard) = render_target(target, &cfg.bot_name).await;
    send_html(&bot, msg.chat.id, text, Some(keyboard)).await?;
    Ok(())
}

async fn handle_callback(bot: Bot, q: CallbackQuery, cfg: Arc<Config>) -> ResponseResult<()> {
    let Some(data) = q.data.as_deref() else {
        bot.answer_callback_query(q.id).await?;
        return Ok(());
    };

    let Some(target) = NavTarget::from_callback_data(data) else {
        bot.answer_callback_query(q.id)
            .text("Unknown action")
            .await?;
        return Ok(());
    };

    let (text, keyboard) = render_target(target, &cfg.bot_name).await;
    bot.answer_callback_query(q.id.clone()).await?;

    if let Some(msg) = q.regular_message() {
        let edit_res = bot
            .edit_message_text(msg.chat.id, msg.id, text)
            .parse_mode(ParseMode::Html)
            .link_preview_options(disabled_link_preview())
            .reply_markup(keyboard)
            .await;

        if let Err(err) = edit_res {
            let err_str = err.to_string();
            // Ignore benign error when the user taps Refresh without any text change.
            if !err_str.contains("message is not modified") {
                return Err(err);
            }
        }
    }

    Ok(())
}

async fn render_target(target: NavTarget, bot_name: &str) -> (String, InlineKeyboardMarkup) {
    let text = match (target.origin, target.screen) {
        (Origin::Boot, Screen::Home) => {
            let snap = telemetry::collect_snapshot_async(false).await;
            ui::render_boot_message(bot_name, &snap)
        }
        (Origin::Start, Screen::Home) => {
            let snap = telemetry::collect_snapshot_async(false).await;
            ui::render_start_message(bot_name, &snap)
        }
        (_, Screen::Status) => {
            let snap = telemetry::collect_snapshot_async(false).await;
            ui::render_status_message(bot_name, &snap)
        }
        (_, Screen::Temps) => {
            let snap = telemetry::collect_snapshot_async(false).await;
            ui::render_temps_message(bot_name, &snap)
        }
        (_, Screen::Procs) => {
            let snap = telemetry::collect_snapshot_async(true).await;
            ui::render_procs_message(bot_name, &snap)
        }
        (_, Screen::Help) => {
            ui::render_help_message(bot_name, &Command::descriptions().to_string())
        }
    };

    (text, ui::keyboard_for(target))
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
