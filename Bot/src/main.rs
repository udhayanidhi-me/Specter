mod bot;
mod camera;
mod capture;
mod config;
mod filemanager;
mod live;
mod power;
mod telemetry;
mod ui;
mod watcher;

use std::{sync::Arc, time::Duration};

use teloxide::{prelude::*, utils::command::BotCommands};
use tokio::{
    signal::unix::{SignalKind, signal},
    sync::{mpsc, watch},
    time::{Instant, sleep, timeout},
};

use crate::{
    bot::{CaptureUiTracker, Command},
    camera::CameraCapture,
    capture::CaptureManager,
    config::Config,
    filemanager::FileManager,
    live::LiveStreamManager,
    power::PowerManager,
};

#[tokio::main]
async fn main() {
    let cfg = match Config::from_env() {
        Ok(cfg) => Arc::new(cfg),
        Err(err) => {
            eprintln!("Configuration error: {err}");
            std::process::exit(1);
        }
    };

    pretty_env_logger::formatted_builder()
        .filter_level(log::LevelFilter::Info)
        .parse_default_env()
        .init();

    let started_at = Instant::now();
    log::info!("Starting {}...", cfg.bot_name);

    let tg_bot = Bot::new(cfg.bot_token.clone());

    let camera = CameraCapture::new(cfg.camera_device.clone(), cfg.camera_resolution.clone());
    let capture_mgr = CaptureManager::new(Arc::clone(&cfg), camera.clone());
    let live_mgr = LiveStreamManager::new(Arc::clone(&cfg), camera.clone());
    let ui_tracker = CaptureUiTracker::default();
    let file_mgr = FileManager::new(cfg.file_manager_home.clone());
    let power_mgr = PowerManager::new(Arc::clone(&cfg));

    let mut dispatcher = Dispatcher::builder(tg_bot.clone(), bot::build_handler())
        .dependencies(dptree::deps![
            Arc::clone(&cfg),
            capture_mgr.clone(),
            live_mgr.clone(),
            ui_tracker.clone(),
            file_mgr,
            power_mgr.clone()
        ])
        .build();

    let shutdown_token = dispatcher.shutdown_token();
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (hotplug_tx, hotplug_rx) = mpsc::unbounded_channel();
    let signal_bot = tg_bot.clone();
    let signal_cfg = Arc::clone(&cfg);
    let signal_capture = capture_mgr.clone();
    let signal_live = live_mgr.clone();
    let signal_power = power_mgr.clone();

    bot::spawn_capture_sync_tasks(
        tg_bot.clone(),
        Arc::clone(&cfg),
        capture_mgr.clone(),
        live_mgr.clone(),
        ui_tracker,
        hotplug_rx,
        shutdown_rx.clone(),
    );

    let watcher_task = tokio::spawn(watcher::run_gdm_watcher(
        tg_bot.clone(),
        Arc::clone(&cfg),
        camera.clone(),
        shutdown_rx.clone(),
    ));

    let hotplug_task = tokio::spawn(watcher::run_camera_hotplug_watcher(
        camera,
        hotplug_tx,
        shutdown_rx,
    ));

    let signal_task = tokio::spawn(async move {
        let signal_name = wait_for_termination_signal().await;
        log::info!("Received {signal_name}; sending offline notification...");
        let _ = shutdown_tx.send(true);
        signal_capture.stop_all().await;
        signal_live.stop_all().await;
        signal_power.stop_all().await;

        let reason = telemetry::detect_shutdown_reason();
        let snap = telemetry::collect_shutdown_snapshot().await;
        let msg = ui::render_shutdown_message(
            &signal_cfg.bot_name,
            signal_name,
            &reason,
            started_at.elapsed().as_secs(),
            &snap,
        );

        match timeout(
            Duration::from_secs(5),
            bot::send_html(&signal_bot, signal_cfg.owner_chat_id, msg, None),
        )
        .await
        {
            Ok(Ok(_)) => log::info!("Offline notification delivered."),
            Ok(Err(err)) => log::error!("Failed to send offline notification: {err}"),
            Err(_) => log::error!("Timed out sending offline notification."),
        }

        match shutdown_token.shutdown() {
            Ok(fut) => {
                if timeout(Duration::from_secs(3), fut).await.is_err() {
                    log::warn!("Dispatcher shutdown timed out; forcing exit.");
                }
            }
            Err(_) => log::warn!("Dispatcher was not running when signal arrived."),
        }
    });

    // Run startup command sync and boot greeting concurrently so polling and signal handling start immediately.
    let boot_bot = tg_bot.clone();
    let boot_cfg = Arc::clone(&cfg);
    tokio::spawn(async move {
        register_commands(&boot_bot).await;
        send_boot_notification(&boot_bot, &boot_cfg).await;
    });

    dispatcher.dispatch().await;
    let _ = timeout(Duration::from_secs(6), signal_task).await;
    let _ = timeout(Duration::from_secs(2), watcher_task).await;
    let _ = timeout(Duration::from_secs(2), hotplug_task).await;
    log::info!("{} exited cleanly.", cfg.bot_name);
}

async fn register_commands(tg_bot: &Bot) {
    if let Err(err) = tg_bot.set_my_commands(Command::bot_commands()).await {
        log::warn!("Failed to register Telegram bot commands: {err}");
    }
}

async fn send_boot_notification(tg_bot: &Bot, cfg: &Config) {
    let snap = telemetry::collect_snapshot_async(false).await;
    let msg = ui::render_boot_message(&cfg.bot_name, &snap);

    let boot_kb = ui::keyboard_for(ui::NavTarget::new(ui::Origin::Boot, ui::Screen::Home));

    for attempt in 1..=cfg.boot_retry_attempts {
        match bot::send_html(
            tg_bot,
            cfg.owner_chat_id,
            msg.clone(),
            Some(boot_kb.clone()),
        )
        .await
        {
            Ok(_) => {
                log::info!(
                    "Boot notification sent to owner chat {}",
                    cfg.owner_chat_id.0
                );
                return;
            }
            Err(err) => {
                let err_str = err.to_string();
                if err_str.contains("chat not found") || err_str.contains("blocked by the user") {
                    log::warn!(
                        "Cannot deliver boot notification to chat {} ({err_str}). Open the bot in Telegram and send /start once.",
                        cfg.owner_chat_id.0
                    );
                    return;
                }
                let delay = cfg.boot_retry_base_delay_secs * (1_u64 << (attempt - 1).min(4));
                log::warn!(
                    "Boot notification attempt {attempt}/{} failed: {err_str}. Retrying in {delay}s...",
                    cfg.boot_retry_attempts
                );
                if attempt < cfg.boot_retry_attempts {
                    sleep(Duration::from_secs(delay)).await;
                }
            }
        }
    }

    log::error!(
        "Exhausted all {} attempts to send boot notification.",
        cfg.boot_retry_attempts
    );
}

async fn wait_for_termination_signal() -> &'static str {
    let mut sigterm = signal(SignalKind::terminate()).expect("failed to register SIGTERM handler");
    let mut sigint = signal(SignalKind::interrupt()).expect("failed to register SIGINT handler");
    let mut sighup = signal(SignalKind::hangup()).expect("failed to register SIGHUP handler");

    tokio::select! {
        _ = sigterm.recv() => "SIGTERM",
        _ = sigint.recv() => "SIGINT",
        _ = sighup.recv() => "SIGHUP",
    }
}
