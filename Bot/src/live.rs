use std::{
    collections::VecDeque,
    fs,
    net::{SocketAddr, UdpSocket},
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant, SystemTime},
};

use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{TcpListener, TcpStream},
    process::{Child, Command},
    sync::{Mutex, OwnedMutexGuard, broadcast, mpsc, watch},
    task::JoinHandle,
    time::{sleep, timeout},
};

use crate::{
    camera::{CameraCapture, LiveFrameSource},
    capture::{AudioInput, apply_audio_input, select_audio_input},
    config::Config,
};

const MPJPEG_BOUNDARY: &str = "specterframe";

/// Live streaming modes supported by Specter.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LiveMode {
    WebcamOnly,
    WebcamWithAudio,
    MicOnly,
    TelegramRtmp,
}

impl LiveMode {
    pub const fn label(self) -> &'static str {
        match self {
            Self::WebcamOnly => "Webcam Video (Low-Latency)",
            Self::WebcamWithAudio => "Webcam + Mic (HLS)",
            Self::MicOnly => "Mic Audio Only",
            Self::TelegramRtmp => "Telegram Channel Live (RTMP)",
        }
    }

    pub const fn short_label(self) -> &'static str {
        match self {
            Self::WebcamOnly => "Webcam",
            Self::WebcamWithAudio => "Webcam + Mic",
            Self::MicOnly => "Mic Audio",
            Self::TelegramRtmp => "Telegram Live",
        }
    }
}

/// Public snapshot of the currently active live stream (if any).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveStatus {
    pub mode: LiveMode,
    pub elapsed_secs: u64,
    pub max_secs: u64,
    pub url: Option<String>,
}

/// Background lifecycle event emitted when a live stream ends on its own.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LiveEvent {
    Stopped {
        mode: LiveMode,
        elapsed_secs: u64,
        reason: String,
    },
}

struct MjpegSpawn {
    child: Child,
    latest_rx: watch::Receiver<Option<Arc<Vec<u8>>>>,
    raw_jpeg_rx: watch::Receiver<Option<Arc<Vec<u8>>>>,
    frames_tx: broadcast::Sender<Arc<Vec<u8>>>,
    reader_task: JoinHandle<()>,
}

struct Mp3Spawn {
    child: Child,
    chunks_tx: broadcast::Sender<Arc<Vec<u8>>>,
    reader_task: JoinHandle<()>,
}
enum StreamBackend {
    Mjpeg {
        latest_frame: watch::Receiver<Option<Arc<Vec<u8>>>>,
        frames_tx: broadcast::Sender<Arc<Vec<u8>>>,
    },
    Mp3 {
        chunks_tx: broadcast::Sender<Arc<Vec<u8>>>,
    },
    Hls {
        dir: PathBuf,
    },
    Rtmp,
}

struct ActiveLiveStream {
    token: String,
    mode: LiveMode,
    url: Option<String>,
    started_at: Instant,
    max_secs: u64,
    child: Child,
    backend: StreamBackend,
    _cam_guard: Option<OwnedMutexGuard<()>>,
    _reader_task: Option<JoinHandle<()>>,
    _stderr_task: Option<JoinHandle<String>>,
    _watchdog_task: Option<JoinHandle<()>>,
}

/// Manages the embedded Tailscale/LAN HTTP live stream server and active `ffmpeg` pipelines.
#[derive(Clone)]
pub struct LiveStreamManager {
    cfg: Arc<Config>,
    camera: CameraCapture,
    active: Arc<Mutex<Option<ActiveLiveStream>>>,
    server_addr: Arc<Mutex<Option<SocketAddr>>>,
    event_tx: mpsc::UnboundedSender<LiveEvent>,
    event_rx: Arc<Mutex<Option<mpsc::UnboundedReceiver<LiveEvent>>>>,
}

impl LiveStreamManager {
    pub fn new(cfg: Arc<Config>, camera: CameraCapture) -> Self {
        let (event_tx, event_rx) = mpsc::unbounded_channel();
        Self {
            cfg,
            camera,
            active: Arc::new(Mutex::new(None)),
            server_addr: Arc::new(Mutex::new(None)),
            event_tx,
            event_rx: Arc::new(Mutex::new(Some(event_rx))),
        }
    }

    pub async fn take_event_receiver(&self) -> Option<mpsc::UnboundedReceiver<LiveEvent>> {
        self.event_rx.lock().await.take()
    }

    pub fn rtmp_configured(&self) -> bool {
        self.cfg.telegram_rtmp_url.is_some()
    }

    pub async fn status(&self) -> Option<LiveStatus> {
        let guard = self.active.lock().await;
        guard.as_ref().map(|s| LiveStatus {
            mode: s.mode,
            elapsed_secs: s.started_at.elapsed().as_secs(),
            max_secs: s.max_secs,
            url: s.url.clone(),
        })
    }

    /// Start a live stream in the requested mode. Only one live stream may run at a time.
    pub async fn start_stream(&self, mode: LiveMode) -> Result<LiveStatus, String> {
        {
            let guard = self.active.lock().await;
            if let Some(existing) = guard.as_ref() {
                return Err(format!(
                    "{} live stream is already active. Stop it first.",
                    existing.mode.short_label()
                ));
            }
        }

        let needs_camera = matches!(
            mode,
            LiveMode::WebcamOnly | LiveMode::WebcamWithAudio | LiveMode::TelegramRtmp
        );
        let cam_device = if needs_camera {
            Some(self.camera.resolve_device()?)
        } else {
            None
        };
        let cam_guard = if needs_camera {
            Some(
                self.camera
                    .try_lock_owned()
                    .ok_or_else(|| "Webcam is currently busy. Try again in a moment.".to_string())?,
            )
        } else {
            None
        };

        let needs_audio = matches!(
            mode,
            LiveMode::MicOnly | LiveMode::WebcamWithAudio | LiveMode::TelegramRtmp
        );
        let audio_input = if needs_audio {
            Some(select_audio_input(&self.cfg.pulse_runtime_dir)?)
        } else {
            None
        };

        let bound_addr = if mode == LiveMode::TelegramRtmp {
            None
        } else {
            Some(self.ensure_server_running().await?)
        };

        let token = generate_token();
        let url = match bound_addr {
            Some(addr) => Some(format!(
                "{}/s/{token}",
                resolve_public_base_url(&self.cfg, addr.port()).await
            )),
            None => None,
        };

        let (mut child, backend, reader_task, hls_dir_to_clean, live_frame_src) = match mode {
            LiveMode::WebcamOnly => {
                let dev = cam_device
                    .as_deref()
                    .ok_or_else(|| "No webcam connected.".to_string())?;
                let spawn = self.spawn_mjpeg_stream(dev)?;
                (
                    spawn.child,
                    StreamBackend::Mjpeg {
                        latest_frame: spawn.latest_rx,
                        frames_tx: spawn.frames_tx,
                    },
                    Some(spawn.reader_task),
                    None,
                    Some(LiveFrameSource::JpegWatch(spawn.raw_jpeg_rx)),
                )
            }
            LiveMode::MicOnly => {
                let audio = audio_input
                    .as_ref()
                    .ok_or_else(|| "Audio input missing".to_string())?;
                let spawn = self.spawn_mp3_stream(audio)?;
                (
                    spawn.child,
                    StreamBackend::Mp3 {
                        chunks_tx: spawn.chunks_tx,
                    },
                    Some(spawn.reader_task),
                    None,
                    None,
                )
            }
            LiveMode::WebcamWithAudio => {
                let dev = cam_device
                    .as_deref()
                    .ok_or_else(|| "No webcam connected.".to_string())?;
                let audio = audio_input
                    .as_ref()
                    .ok_or_else(|| "Audio input missing".to_string())?;
                let dir = live_hls_dir(&token);
                fs::create_dir_all(&dir)
                    .map_err(|e| format!("Failed creating HLS temp dir: {e}"))?;
                let child = self.spawn_hls_stream(dev, &dir, audio)?;
                (
                    child,
                    StreamBackend::Hls { dir: dir.clone() },
                    None,
                    Some(dir.clone()),
                    Some(LiveFrameSource::HlsDir(dir)),
                )
            }
            LiveMode::TelegramRtmp => {
                let dev = cam_device
                    .as_deref()
                    .ok_or_else(|| "No webcam connected.".to_string())?;
                let audio = audio_input
                    .as_ref()
                    .ok_or_else(|| "Audio input missing".to_string())?;
                let rtmp_url = self
                    .cfg
                    .telegram_rtmp_url
                    .as_deref()
                    .ok_or_else(|| "TELEGRAM_RTMP_URL is not configured in .env.".to_string())?;
                let child = self.spawn_rtmp_stream(dev, rtmp_url, audio)?;
                (child, StreamBackend::Rtmp, None, None, None)
            }
        };

        let mut stderr_task = spawn_stderr_drain(&mut child);

        if let Some(ref hls_dir) = hls_dir_to_clean {
            if let Err(err) = wait_for_hls_ready(&mut child, hls_dir, &mut stderr_task).await {
                let _ = child.kill().await;
                let _ = fs::remove_dir_all(hls_dir);
                return Err(err);
            }
        } else {
            sleep(Duration::from_millis(350)).await;
            if let Ok(Some(status)) = child.try_wait() {
                let err = collect_stderr(stderr_task.take()).await;
                return Err(if err.is_empty() {
                    format!("Live stream exited immediately with {status}")
                } else {
                    err
                });
            }
        }

        let max_secs = self.cfg.live_max_secs;
        let watchdog_mgr = self.clone();
        let watchdog_token = token.clone();
        let watchdog_task = tokio::spawn(async move {
            let deadline = Instant::now() + Duration::from_secs(max_secs);
            loop {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    watchdog_mgr
                        .stop_if_token(
                            &watchdog_token,
                            format!("Auto-stopped after {}s limit", max_secs),
                        )
                        .await;
                    break;
                }
                sleep(remaining.min(Duration::from_secs(1))).await;
                if watchdog_mgr.check_exited(&watchdog_token).await {
                    break;
                }
            }
        });

        let status = LiveStatus {
            mode,
            elapsed_secs: 0,
            max_secs,
            url: url.clone(),
        };

        let mut guard = self.active.lock().await;
        if guard.is_some() {
            let _ = child.kill().await;
            if let Some(dir) = hls_dir_to_clean {
                let _ = fs::remove_dir_all(dir);
            }
            return Err("Another live stream started concurrently.".to_string());
        }

        if live_frame_src.is_some() {
            self.camera.set_live_source(live_frame_src);
        }

        *guard = Some(ActiveLiveStream {
            token,
            mode,
            url,
            started_at: Instant::now(),
            max_secs,
            child,
            backend,
            _cam_guard: cam_guard,
            _reader_task: reader_task,
            _stderr_task: stderr_task,
            _watchdog_task: Some(watchdog_task),
        });

        Ok(status)
    }

    /// Stop the currently active live stream (if any) and return its mode + elapsed seconds.
    pub async fn stop_stream(&self) -> Option<(LiveMode, u64)> {
        let taken = {
            let mut guard = self.active.lock().await;
            guard.take()
        }?;
        let mode = taken.mode;
        let elapsed = taken.started_at.elapsed().as_secs();
        if matches!(mode, LiveMode::WebcamOnly | LiveMode::WebcamWithAudio) {
            self.camera.set_live_source(None);
        }
        cleanup_stream(taken).await;
        Some((mode, elapsed))
    }

    async fn stop_if_token(&self, token: &str, reason: String) {
        let taken = {
            let mut guard = self.active.lock().await;
            if guard.as_ref().is_some_and(|s| s.token == token) {
                guard.take()
            } else {
                None
            }
        };
        if let Some(stream) = taken {
            let mode = stream.mode;
            let elapsed = stream.started_at.elapsed().as_secs();
            if matches!(mode, LiveMode::WebcamOnly | LiveMode::WebcamWithAudio) {
                self.camera.set_live_source(None);
            }
            log::info!(
                "Live stream ({}) stopped in background: {reason}",
                mode.short_label()
            );
            cleanup_stream(stream).await;
            let _ = self.event_tx.send(LiveEvent::Stopped {
                mode,
                elapsed_secs: elapsed,
                reason,
            });
        }
    }

    async fn check_exited(&self, token: &str) -> bool {
        let exited = {
            let mut guard = self.active.lock().await;
            match guard.as_mut() {
                Some(s) if s.token == token => match s.child.try_wait() {
                    Ok(Some(status)) => guard.take().map(|stream| (stream, status.to_string())),
                    _ => return false,
                },
                _ => return true,
            }
        };
        if let Some((stream, exit_str)) = exited {
            let mode = stream.mode;
            let elapsed = stream.started_at.elapsed().as_secs();
            if matches!(mode, LiveMode::WebcamOnly | LiveMode::WebcamWithAudio) {
                self.camera.set_live_source(None);
            }
            cleanup_stream(stream).await;
            let reason = if matches!(
                mode,
                LiveMode::WebcamOnly | LiveMode::WebcamWithAudio | LiveMode::TelegramRtmp
            ) && self.camera.probe_device().is_none()
            {
                "Webcam disconnected".to_string()
            } else {
                format!("Stream process ended ({exit_str})")
            };
            let _ = self.event_tx.send(LiveEvent::Stopped {
                mode,
                elapsed_secs: elapsed,
                reason,
            });
            return true;
        }
        false
    }

    /// Stop any active stream on bot shutdown.
    pub async fn stop_all(&self) {
        let _ = self.stop_stream().await;
    }

    async fn ensure_server_running(&self) -> Result<SocketAddr, String> {
        let mut addr_guard = self.server_addr.lock().await;
        if let Some(addr) = *addr_guard {
            return Ok(addr);
        }

        let listener = TcpListener::bind(&self.cfg.live_bind_addr)
            .await
            .map_err(|e| {
                format!(
                    "Failed binding live stream server on {}: {e}",
                    self.cfg.live_bind_addr
                )
            })?;
        let local_addr = listener
            .local_addr()
            .map_err(|e| format!("Cannot read live server address: {e}"))?;
        log::info!("Live stream HTTP server listening on {local_addr}");

        let active = Arc::clone(&self.active);
        let bot_name = self.cfg.bot_name.clone();
        tokio::spawn(async move {
            run_http_server(listener, active, bot_name).await;
        });

        *addr_guard = Some(local_addr);
        Ok(local_addr)
    }

    fn spawn_mjpeg_stream(&self, cam_device: &str) -> Result<MjpegSpawn, String> {
        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-fflags",
            "nobuffer",
            "-f",
            "v4l2",
            "-input_format",
            "mjpeg",
            "-video_size",
            self.camera.resolution(),
            "-framerate",
            "30",
            "-i",
            cam_device,
            "-c:v",
            "copy",
            "-f",
            "mpjpeg",
            "-boundary_tag",
            MPJPEG_BOUNDARY,
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed starting webcam live stream: {e}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Missing ffmpeg stdout pipe".to_string())?;

        let (latest_tx, latest_rx) = watch::channel(None);
        let (raw_jpeg_tx, raw_jpeg_rx) = watch::channel(None);
        let (frames_tx, _) = broadcast::channel(8);
        let tx_clone = frames_tx.clone();

        let reader_task = tokio::spawn(async move {
            pump_mpjpeg_stdout(stdout, latest_tx, raw_jpeg_tx, tx_clone).await;
        });

        Ok(MjpegSpawn {
            child,
            latest_rx,
            raw_jpeg_rx,
            frames_tx,
            reader_task,
        })
    }

    fn spawn_mp3_stream(&self, audio: &AudioInput) -> Result<Mp3Spawn, String> {
        let mut cmd = Command::new("ffmpeg");
        cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error"]);
        apply_audio_input(&mut cmd, audio, "default");
        cmd.args([
            "-c:a",
            "libmp3lame",
            "-b:a",
            "96k",
            "-flush_packets",
            "1",
            "-f",
            "mp3",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed starting mic live stream: {e}"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Missing ffmpeg stdout pipe".to_string())?;

        let (chunks_tx, _) = broadcast::channel(32);
        let tx_clone = chunks_tx.clone();
        let reader_task = tokio::spawn(async move {
            pump_raw_stdout(stdout, tx_clone).await;
        });

        Ok(Mp3Spawn {
            child,
            chunks_tx,
            reader_task,
        })
    }

    fn spawn_hls_stream(
        &self,
        cam_device: &str,
        hls_dir: &Path,
        audio: &AudioInput,
    ) -> Result<Child, String> {
        let seg_pattern = hls_dir.join("seg_%05d.ts");
        let playlist = hls_dir.join("index.m3u8");
        let max_secs = self.cfg.live_max_secs.to_string();

        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-nostdin")
            .arg("-y")
            .args(["-hide_banner", "-loglevel", "error"])
            .args([
                "-f",
                "v4l2",
                "-input_format",
                "mjpeg",
                "-video_size",
                self.camera.resolution(),
                "-framerate",
                "24",
                "-i",
                cam_device,
            ]);
        apply_audio_input(&mut cmd, audio, "default");
        cmd.args([
            "-t",
            &max_secs,
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-tune",
            "zerolatency",
            "-g",
            "24",
            "-keyint_min",
            "24",
            "-sc_threshold",
            "0",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "96k",
            "-f",
            "hls",
            "-hls_time",
            "1",
            "-hls_list_size",
            "4",
            "-hls_flags",
            "delete_segments+append_list+omit_endlist",
            "-hls_segment_filename",
        ])
        .arg(&seg_pattern)
        .arg(&playlist)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

        cmd.spawn()
            .map_err(|e| format!("Failed starting webcam+mic HLS stream: {e}"))
    }

    fn spawn_rtmp_stream(
        &self,
        cam_device: &str,
        rtmp_url: &str,
        audio: &AudioInput,
    ) -> Result<Child, String> {
        let max_secs = self.cfg.live_max_secs.to_string();
        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-nostdin")
            .args(["-hide_banner", "-loglevel", "error"])
            .args([
                "-f",
                "v4l2",
                "-input_format",
                "mjpeg",
                "-video_size",
                self.camera.resolution(),
                "-framerate",
                "24",
                "-i",
                cam_device,
            ]);
        apply_audio_input(&mut cmd, audio, "default");
        cmd.args([
            "-t",
            &max_secs,
            "-c:v",
            "libx264",
            "-preset",
            "veryfast",
            "-tune",
            "zerolatency",
            "-g",
            "48",
            "-b:v",
            "1500k",
            "-maxrate",
            "1500k",
            "-bufsize",
            "3000k",
            "-pix_fmt",
            "yuv420p",
            "-c:a",
            "aac",
            "-b:a",
            "128k",
            "-ar",
            "44100",
            "-f",
            "flv",
            rtmp_url,
        ])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        cmd.spawn()
            .map_err(|e| format!("Failed starting Telegram RTMP live stream: {e}"))
    }
}

async fn cleanup_stream(mut stream: ActiveLiveStream) {
    if let Some(watchdog) = stream._watchdog_task.take() {
        watchdog.abort();
    }
    if let Some(pid) = stream.child.id()
        && let Ok(raw_pid) = libc::pid_t::try_from(pid)
    {
        // SAFETY: Valid child PID owned by this process; ask ffmpeg to exit promptly.
        unsafe {
            libc::kill(raw_pid, libc::SIGINT);
        }
    }
    if timeout(Duration::from_secs(2), stream.child.wait())
        .await
        .is_err()
    {
        let _ = stream.child.kill().await;
    }
    if let Some(reader) = stream._reader_task.take() {
        reader.abort();
    }
    if let Some(stderr) = stream._stderr_task.take() {
        stderr.abort();
    }
    if let StreamBackend::Hls { dir } = stream.backend {
        let _ = fs::remove_dir_all(dir);
    }
}

async fn wait_for_hls_ready(
    child: &mut Child,
    hls_dir: &Path,
    stderr_task: &mut Option<JoinHandle<String>>,
) -> Result<(), String> {
    let playlist = hls_dir.join("index.m3u8");
    for _ in 0..50 {
        if let Ok(Some(status)) = child.try_wait() {
            let err = collect_stderr(stderr_task.take()).await;
            return Err(if err.is_empty() {
                format!("HLS stream exited immediately with {status}")
            } else {
                err
            });
        }
        if playlist.is_file()
            && fs::read_to_string(&playlist)
                .is_ok_and(|content| content.contains(".ts"))
        {
            return Ok(());
        }
        sleep(Duration::from_millis(150)).await;
    }
    // Even if first segment takes slightly longer, let the player poll index.m3u8.
    Ok(())
}

async fn run_http_server(
    listener: TcpListener,
    active: Arc<Mutex<Option<ActiveLiveStream>>>,
    bot_name: String,
) {
    loop {
        let (stream, _) = match listener.accept().await {
            Ok(conn) => conn,
            Err(err) => {
                log::warn!("Live HTTP accept error: {err}");
                sleep(Duration::from_millis(100)).await;
                continue;
            }
        };

        let active_ref = Arc::clone(&active);
        let name = bot_name.clone();
        tokio::spawn(async move {
            if let Err(err) = handle_http_connection(stream, active_ref, &name).await {
                log::debug!("Live HTTP connection closed: {err}");
            }
        });
    }
}

async fn handle_http_connection(
    mut stream: TcpStream,
    active: Arc<Mutex<Option<ActiveLiveStream>>>,
    bot_name: &str,
) -> Result<(), String> {
    let mut head_buf = Vec::with_capacity(2048);
    let mut chunk = [0_u8; 1024];

    loop {
        let n = timeout(Duration::from_secs(5), stream.read(&mut chunk))
            .await
            .map_err(|_| "Request read timeout".to_string())?
            .map_err(|e| format!("Read error: {e}"))?;
        if n == 0 {
            return Ok(());
        }
        head_buf.extend_from_slice(&chunk[..n]);
        if head_buf.windows(4).any(|w| w == b"\r\n\r\n") || head_buf.len() >= 8192 {
            break;
        }
    }

    let req_text = String::from_utf8_lossy(&head_buf);
    let Some(first_line) = req_text.lines().next() else {
        return write_simple_response(&mut stream, "400 Bad Request", "text/plain", b"Bad Request")
            .await;
    };
    let mut parts = first_line.split_whitespace();
    let method = parts.next().unwrap_or("");
    let raw_target = parts.next().unwrap_or("");
    let path = raw_target.split('?').next().unwrap_or("");

    if method != "GET" && method != "HEAD" {
        return write_simple_response(
            &mut stream,
            "405 Method Not Allowed",
            "text/plain",
            b"Method Not Allowed",
        )
        .await;
    }

    let Some((req_token, sub_path)) = parse_stream_route(path) else {
        return write_simple_response(&mut stream, "404 Not Found", "text/plain", b"Not Found")
            .await;
    };

    enum RouteAction {
        PlayerPage(LiveMode),
        Mjpeg {
            latest: watch::Receiver<Option<Arc<Vec<u8>>>>,
            rx: broadcast::Receiver<Arc<Vec<u8>>>,
        },
        Mp3 {
            rx: broadcast::Receiver<Arc<Vec<u8>>>,
        },
        HlsFile(PathBuf, &'static str),
        NotFound,
    }

    let action = {
        let guard = active.lock().await;
        let Some(current) = guard.as_ref() else {
            return write_simple_response(
                &mut stream,
                "404 Not Found",
                "text/plain",
                b"No active live stream",
            )
            .await;
        };
        if current.token != req_token {
            return write_simple_response(&mut stream, "404 Not Found", "text/plain", b"Not Found")
                .await;
        }

        match (sub_path, &current.backend) {
            ("" | "/", _) => RouteAction::PlayerPage(current.mode),
            (
                "/cam.mjpeg",
                StreamBackend::Mjpeg {
                    latest_frame,
                    frames_tx,
                },
            ) => RouteAction::Mjpeg {
                latest: latest_frame.clone(),
                rx: frames_tx.subscribe(),
            },
            ("/mic.mp3", StreamBackend::Mp3 { chunks_tx }) => RouteAction::Mp3 {
                rx: chunks_tx.subscribe(),
            },
            ("/index.m3u8", StreamBackend::Hls { dir }) => {
                RouteAction::HlsFile(dir.join("index.m3u8"), "application/vnd.apple.mpegurl")
            }
            (sub, StreamBackend::Hls { dir }) => {
                let fname = sub.trim_start_matches('/');
                if is_valid_ts_segment(fname) {
                    RouteAction::HlsFile(dir.join(fname), "video/mp2t")
                } else {
                    RouteAction::NotFound
                }
            }
            _ => RouteAction::NotFound,
        }
    };

    match action {
        RouteAction::NotFound => {
            write_simple_response(&mut stream, "404 Not Found", "text/plain", b"Not Found").await
        }
        RouteAction::PlayerPage(mode) => {
            let html = render_player_html(bot_name, req_token, mode);
            write_simple_response(
                &mut stream,
                "200 OK",
                "text/html; charset=utf-8",
                html.as_bytes(),
            )
            .await
        }
        RouteAction::HlsFile(file_path, content_type) => {
            match tokio::fs::read(&file_path).await {
                Ok(bytes) => {
                    write_simple_response(&mut stream, "200 OK", content_type, &bytes).await
                }
                Err(_) => {
                    write_simple_response(&mut stream, "404 Not Found", "text/plain", b"Not Ready")
                        .await
                }
            }
        }
        RouteAction::Mjpeg { latest, mut rx } => {
            let headers = format!(
                "HTTP/1.1 200 OK\r\n\
                 Content-Type: multipart/x-mixed-replace; boundary={MPJPEG_BOUNDARY}\r\n\
                 Cache-Control: no-store, no-cache\r\n\
                 Connection: close\r\n\r\n"
            );
            stream
                .write_all(headers.as_bytes())
                .await
                .map_err(|e| format!("Write error: {e}"))?;

            let first_frame = latest.borrow().clone();
            if let Some(first) = first_frame {
                stream
                    .write_all(&first)
                    .await
                    .map_err(|e| format!("Write frame error: {e}"))?;
            }

            loop {
                match rx.recv().await {
                    Ok(frame) => {
                        stream
                            .write_all(&frame)
                            .await
                            .map_err(|e| format!("Write frame error: {e}"))?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            Ok(())
        }
        RouteAction::Mp3 { mut rx } => {
            let headers = "HTTP/1.1 200 OK\r\n\
                 Content-Type: audio/mpeg\r\n\
                 Cache-Control: no-store, no-cache\r\n\
                 Accept-Ranges: none\r\n\
                 Connection: close\r\n\r\n";
            stream
                .write_all(headers.as_bytes())
                .await
                .map_err(|e| format!("Write error: {e}"))?;

            loop {
                match rx.recv().await {
                    Ok(bytes) => {
                        stream
                            .write_all(&bytes)
                            .await
                            .map_err(|e| format!("Write audio error: {e}"))?;
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => continue,
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            Ok(())
        }
    }
}

async fn write_simple_response(
    stream: &mut TcpStream,
    status: &str,
    content_type: &str,
    body: &[u8],
) -> Result<(), String> {
    let header = format!(
        "HTTP/1.1 {status}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store, no-cache\r\n\
         Connection: close\r\n\r\n",
        body.len()
    );
    stream
        .write_all(header.as_bytes())
        .await
        .map_err(|e| format!("Write header error: {e}"))?;
    stream
        .write_all(body)
        .await
        .map_err(|e| format!("Write body error: {e}"))?;
    Ok(())
}

/// Parse `/s/<token>` or `/s/<token>/rest` routes.
pub fn parse_stream_route(path: &str) -> Option<(&str, &str)> {
    let rest = path.strip_prefix("/s/")?;
    if rest.is_empty() {
        return None;
    }
    match rest.find('/') {
        Some(idx) => {
            let token = &rest[..idx];
            let sub = &rest[idx..];
            if token.is_empty() {
                None
            } else {
                Some((token, sub))
            }
        }
        None => Some((rest, "")),
    }
}

/// Validate HLS segment filenames strictly to prevent directory traversal.
pub fn is_valid_ts_segment(name: &str) -> bool {
    !name.is_empty()
        && name.ends_with(".ts")
        && name
            .strip_suffix(".ts")
            .is_some_and(|stem| !stem.is_empty() && stem.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_'))
}

async fn pump_mpjpeg_stdout(
    mut stdout: tokio::process::ChildStdout,
    latest_tx: watch::Sender<Option<Arc<Vec<u8>>>>,
    raw_jpeg_tx: watch::Sender<Option<Arc<Vec<u8>>>>,
    frames_tx: broadcast::Sender<Arc<Vec<u8>>>,
) {
    let mut parser = MpjpegParser::default();
    let mut buf = [0_u8; 32_768];
    loop {
        match stdout.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                for frame in parser.push(&buf[..n]) {
                    let wrapped = Arc::new(wrap_mpjpeg_frame(&frame));
                    let _ = raw_jpeg_tx.send(Some(Arc::new(frame)));
                    let _ = latest_tx.send(Some(Arc::clone(&wrapped)));
                    let _ = frames_tx.send(wrapped);
                }
            }
        }
    }
}

async fn pump_raw_stdout(
    mut stdout: tokio::process::ChildStdout,
    chunks_tx: broadcast::Sender<Arc<Vec<u8>>>,
) {
    let mut buf = [0_u8; 4096];
    loop {
        match stdout.read(&mut buf).await {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let _ = chunks_tx.send(Arc::new(buf[..n].to_vec()));
            }
        }
    }
}

fn wrap_mpjpeg_frame(jpeg: &[u8]) -> Vec<u8> {
    let header = format!(
        "--{MPJPEG_BOUNDARY}\r\nContent-Type: image/jpeg\r\nContent-Length: {}\r\n\r\n",
        jpeg.len()
    );
    let mut out = Vec::with_capacity(header.len() + jpeg.len() + 2);
    out.extend_from_slice(header.as_bytes());
    out.extend_from_slice(jpeg);
    out.extend_from_slice(b"\r\n");
    out
}

/// Incremental parser for `ffmpeg -f mpjpeg` stdout.
#[derive(Default)]
struct MpjpegParser {
    buf: Vec<u8>,
}

impl MpjpegParser {
    fn push(&mut self, data: &[u8]) -> Vec<Vec<u8>> {
        self.buf.extend_from_slice(data);
        let mut frames = Vec::new();

        while let Some(hdr_end) = self.buf.windows(4).position(|w| w == b"\r\n\r\n") {
            let hdr_text = String::from_utf8_lossy(&self.buf[..hdr_end]);
            let content_len = hdr_text.lines().find_map(|line| {
                let (k, v) = line.split_once(':')?;
                if k.trim().eq_ignore_ascii_case("content-length") {
                    v.trim().parse::<usize>().ok()
                } else {
                    None
                }
            });

            let body_start = hdr_end + 4;
            let Some(len) = content_len else {
                // Malformed header without Content-Length: discard through delimiter and keep scanning.
                self.buf.drain(..body_start);
                continue;
            };

            let body_end = body_start + len;
            if self.buf.len() < body_end {
                break;
            }

            frames.push(self.buf[body_start..body_end].to_vec());
            self.buf.drain(..body_end);
        }

        frames
    }
}

async fn resolve_public_base_url(cfg: &Config, port: u16) -> String {
    if let Some(base) = &cfg.live_public_base_url {
        return base.clone();
    }

    if let Ok(Ok(output)) = timeout(
        Duration::from_millis(1500),
        Command::new("tailscale").args(["ip", "-4"]).output(),
    )
    .await
        && output.status.success()
        && let Some(ip) = String::from_utf8_lossy(&output.stdout)
            .lines()
            .map(str::trim)
            .find(|line| !line.is_empty() && line.parse::<std::net::Ipv4Addr>().is_ok())
    {
        return format!("http://{ip}:{port}");
    }

    if let Ok(sock) = UdpSocket::bind("0.0.0.0:0")
        && sock.connect("1.1.1.1:80").is_ok()
        && let Ok(local) = sock.local_addr()
        && !local.ip().is_loopback()
    {
        return format!("http://{}:{port}", local.ip());
    }

    format!("http://127.0.0.1:{port}")
}

fn generate_token() -> String {
    use std::io::Read;
    let mut bytes = [0_u8; 16];
    if let Ok(mut f) = fs::File::open("/dev/urandom")
        && f.read_exact(&mut bytes).is_ok()
    {
        return bytes.iter().map(|b| format!("{b:02x}")).collect();
    }
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    format!("{nanos:032x}")
}

fn live_hls_dir(token: &str) -> PathBuf {
    let base = if Path::new("/dev/shm").is_dir() {
        PathBuf::from("/dev/shm")
    } else {
        std::env::temp_dir()
    };
    base.join(format!("specter_live_{token}"))
}

fn spawn_stderr_drain(child: &mut Child) -> Option<JoinHandle<String>> {
    let stderr = child.stderr.take()?;
    Some(tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).lines();
        let mut tail = VecDeque::with_capacity(20);
        while let Ok(Some(line)) = lines.next_line().await {
            if tail.len() == 20 {
                tail.pop_front();
            }
            tail.push_back(line);
        }
        tail.into_iter().collect::<Vec<_>>().join("\n")
    }))
}

async fn collect_stderr(task: Option<JoinHandle<String>>) -> String {
    let Some(handle) = task else {
        return String::new();
    };
    timeout(Duration::from_millis(500), handle)
        .await
        .ok()
        .and_then(Result::ok)
        .unwrap_or_default()
}

fn escape_html_attr(input: &str) -> String {
    input
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn render_player_html(bot_name: &str, token: &str, mode: LiveMode) -> String {
    let title = escape_html_attr(bot_name);
    let mode_label = mode.label();

    let body = match mode {
        LiveMode::WebcamOnly => format!(
            r#"<div class="stage">
                <img id="cam" src="/s/{token}/cam.mjpeg" alt="Live Webcam" />
            </div>
            <div class="controls">
                <button onclick="reconnectCam()">↻ Reconnect</button>
                <button onclick="toggleFs()">⛶ Fullscreen</button>
            </div>
            <script>
                const cam = document.getElementById('cam');
                const statusEl = document.getElementById('status');
                function reconnectCam() {{
                    statusEl.textContent = 'Reconnecting…';
                    cam.src = '/s/{token}/cam.mjpeg?t=' + Date.now();
                }}
                cam.onload = () => {{ statusEl.textContent = 'Live • MJPEG'; }};
                cam.onerror = () => {{
                    statusEl.textContent = 'Stream ended or reconnecting…';
                    setTimeout(reconnectCam, 1500);
                }};
                function toggleFs() {{
                    if (document.fullscreenElement) document.exitFullscreen();
                    else cam.requestFullscreen?.().catch(() => {{}});
                }}
            </script>"#
        ),
        LiveMode::MicOnly => format!(
            r#"<div class="audio-card">
                <div class="pulse">🎙️</div>
                <audio id="mic" controls autoplay playsinline src="/s/{token}/mic.mp3"></audio>
                <button class="primary" onclick="startAudio()">▶ Tap to Listen Live</button>
            </div>
            <script>
                const mic = document.getElementById('mic');
                const statusEl = document.getElementById('status');
                function startAudio() {{
                    mic.src = '/s/{token}/mic.mp3?t=' + Date.now();
                    mic.play().then(() => {{
                        statusEl.textContent = 'Live • Audio Streaming';
                    }}).catch(() => {{
                        statusEl.textContent = 'Press Play on the audio bar';
                    }});
                }}
                mic.onplaying = () => {{ statusEl.textContent = 'Live • Audio Streaming'; }};
                mic.onerror = () => {{ statusEl.textContent = 'Stream ended'; }};
            </script>"#
        ),
        LiveMode::WebcamWithAudio => format!(
            r#"<div class="stage">
                <video id="av" controls autoplay muted playsinline></video>
            </div>
            <div class="controls">
                <button class="primary" onclick="unmutePlay()">🔊 Unmute &amp; Play</button>
                <button onclick="loadHls()">↻ Reload Stream</button>
            </div>
            <script src="https://cdn.jsdelivr.net/npm/hls.js@1/dist/hls.min.js"></script>
            <script>
                const video = document.getElementById('av');
                const statusEl = document.getElementById('status');
                const src = '/s/{token}/index.m3u8';
                let hls = null;
                function loadHls() {{
                    if (hls) {{ hls.destroy(); hls = null; }}
                    if (video.canPlayType('application/vnd.apple.mpegurl')) {{
                        video.src = src + '?t=' + Date.now();
                        video.play().catch(() => {{}});
                        statusEl.textContent = 'Live • Native HLS';
                    }} else if (window.Hls && Hls.isSupported()) {{
                        hls = new Hls({{
                            liveSyncDurationCount: 1,
                            liveMaxLatencyDurationCount: 3,
                            lowLatencyMode: true,
                            maxLiveSyncPlaybackRate: 1.5
                        }});
                        hls.loadSource(src);
                        hls.attachMedia(video);
                        hls.on(Hls.Events.MANIFEST_PARSED, () => {{
                            video.play().catch(() => {{}});
                            statusEl.textContent = 'Live • Low-Latency HLS';
                        }});
                    }} else {{
                        statusEl.textContent = 'HLS unsupported in this browser';
                    }}
                }}
                function unmutePlay() {{
                    video.muted = false;
                    video.play().catch(() => {{}});
                }}
                loadHls();
            </script>"#
        ),
        LiveMode::TelegramRtmp => String::new(),
    };

    format!(
        r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8" />
<meta name="viewport" content="width=device-width,initial-scale=1,maximum-scale=1" />
<title>{title} — Live Stream</title>
<style>
  :root {{ color-scheme: dark; }}
  body {{
    margin: 0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
    background: #0b0f17; color: #e6edf3; min-height: 100vh;
    display: flex; flex-direction: column; align-items: center; padding: 16px; box-sizing: border-box;
  }}
  .header {{
    width: 100%; max-width: 820px; display: flex; justify-content: space-between;
    align-items: center; margin-bottom: 12px; gap: 10px;
  }}
  .badge {{
    display: inline-flex; align-items: center; gap: 8px;
    background: #161b22; border: 1px solid #30363d; border-radius: 999px;
    padding: 6px 12px; font-size: 13px; font-weight: 600;
  }}
  .dot {{ width: 9px; height: 9px; border-radius: 50%; background: #f85149; box-shadow: 0 0 8px #f85149; }}
  .stage {{
    width: 100%; max-width: 820px; background: #010409; border: 1px solid #30363d;
    border-radius: 14px; overflow: hidden; display: flex; justify-content: center; align-items: center;
  }}
  img, video {{ width: 100%; max-height: 75vh; object-fit: contain; display: block; }}
  .audio-card {{
    width: 100%; max-width: 480px; background: #161b22; border: 1px solid #30363d;
    border-radius: 16px; padding: 28px 20px; display: flex; flex-direction: column;
    align-items: center; gap: 18px; margin-top: 24px;
  }}
  .pulse {{ font-size: 48px; }}
  audio {{ width: 100%; }}
  .controls {{ display: flex; gap: 10px; margin-top: 14px; flex-wrap: wrap; justify-content: center; }}
  button {{
    background: #21262d; color: #e6edf3; border: 1px solid #30363d; border-radius: 10px;
    padding: 10px 16px; font-size: 14px; font-weight: 600; cursor: pointer;
  }}
  button.primary {{ background: #1f6feb; border-color: #388bfd; color: #fff; }}
  .status {{ font-size: 12px; color: #8b949e; }}
</style>
</head>
<body>
  <div class="header">
    <div class="badge"><span class="dot"></span>{title} · {mode_label}</div>
    <div class="status" id="status">Connecting…</div>
  </div>
  {body}
</body>
</html>"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_stream_routes_and_validates_ts_segments() {
        assert_eq!(parse_stream_route("/s/abc123"), Some(("abc123", "")));
        assert_eq!(parse_stream_route("/s/abc123/"), Some(("abc123", "/")));
        assert_eq!(
            parse_stream_route("/s/abc123/cam.mjpeg"),
            Some(("abc123", "/cam.mjpeg"))
        );
        assert_eq!(parse_stream_route("/s/"), None);
        assert_eq!(parse_stream_route("/other"), None);

        assert!(is_valid_ts_segment("seg_00001.ts"));
        assert!(!is_valid_ts_segment("../secret.ts"));
        assert!(!is_valid_ts_segment("seg/00001.ts"));
        assert!(!is_valid_ts_segment(".ts"));
        assert!(!is_valid_ts_segment("index.m3u8"));
    }

    #[test]
    fn mpjpeg_parser_extracts_split_frames_cleanly() {
        let mut parser = MpjpegParser::default();
        let f1 = b"\xff\xd8\xff\xe0TEST_JPEG_1\xff\xd9";
        let f2 = b"\xff\xd8\xff\xe0TEST_JPEG_2_LONGER\xff\xd9";
        let stream = [
            format!("--specterframe\r\nContent-type: image/jpeg\r\nContent-length: {}\r\n\r\n", f1.len()).as_bytes(),
            f1,
            format!("\r\n--specterframe\r\nContent-type: image/jpeg\r\nContent-length: {}\r\n\r\n", f2.len()).as_bytes(),
            f2,
        ]
        .concat();

        let mut extracted = Vec::new();
        for chunk in stream.chunks(7) {
            extracted.extend(parser.push(chunk));
        }

        assert_eq!(extracted.len(), 2);
        assert_eq!(extracted[0], f1);
        assert_eq!(extracted[1], f2);
    }

    #[tokio::test]
    async fn http_server_enforces_token_and_serves_hls_segments() {
        let dir = std::env::temp_dir().join(format!("specter_live_http_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("index.m3u8"), b"#EXTM3U\nseg_00001.ts\n").unwrap();
        fs::write(dir.join("seg_00001.ts"), b"TSDATA").unwrap();

        let child = Command::new("sleep")
            .arg("5")
            .kill_on_drop(true)
            .spawn()
            .unwrap();

        let active = Arc::new(Mutex::new(Some(ActiveLiveStream {
            token: "tok123".to_string(),
            mode: LiveMode::WebcamWithAudio,
            url: None,
            started_at: Instant::now(),
            max_secs: 60,
            child,
            backend: StreamBackend::Hls { dir: dir.clone() },
            _cam_guard: None,
            _reader_task: None,
            _stderr_task: None,
            _watchdog_task: None,
        })));

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv = tokio::spawn(run_http_server(listener, Arc::clone(&active), "Specter".to_string()));

        async fn fetch(addr: SocketAddr, path: &str) -> String {
            let mut s = TcpStream::connect(addr).await.unwrap();
            let req = format!("GET {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n");
            s.write_all(req.as_bytes()).await.unwrap();
            let mut resp = Vec::new();
            s.read_to_end(&mut resp).await.unwrap();
            String::from_utf8_lossy(&resp).into_owned()
        }

        let html_resp = fetch(addr, "/s/tok123").await;
        assert!(html_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(html_resp.contains("index.m3u8"));

        let playlist_resp = fetch(addr, "/s/tok123/index.m3u8").await;
        assert!(playlist_resp.starts_with("HTTP/1.1 200 OK"));
        assert!(playlist_resp.contains("seg_00001.ts"));

        let bad_token = fetch(addr, "/s/wrong/index.m3u8").await;
        assert!(bad_token.starts_with("HTTP/1.1 404 Not Found"));

        let traversal = fetch(addr, "/s/tok123/../secret.ts").await;
        assert!(traversal.starts_with("HTTP/1.1 404 Not Found"));

        srv.abort();
        if let Some(stream) = active.lock().await.take() {
            cleanup_stream(stream).await;
        }
        let _ = fs::remove_dir_all(&dir);
    }
}
