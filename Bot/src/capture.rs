use std::{
    collections::VecDeque,
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, Instant},
};

use chrono::Local;
use tokio::{
    io::{AsyncBufReadExt, BufReader},
    process::{Child, Command},
    sync::{Mutex, OwnedMutexGuard, mpsc},
    task::JoinHandle,
    time::{sleep, timeout},
};

use crate::{
    camera::{CameraCapture, is_valid_jpeg},
    config::Config,
};

const TELEGRAM_MAX_UPLOAD_BYTES: u64 = 49 * 1024 * 1024;

/// Audio backend selected for `ffmpeg` microphone/desktop capture.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AudioInput {
    Pulse {
        runtime_dir: String,
    },
    Alsa {
        device: String,
        ch_layout: Option<String>,
    },
}

/// Select PipeWire/Pulse if active, otherwise fall back to a real hardware ALSA `plughw:C,D` device.
pub fn select_audio_input(pulse_runtime_dir: &str) -> Result<AudioInput, String> {
    if has_pulse_socket(pulse_runtime_dir) {
        return Ok(AudioInput::Pulse {
            runtime_dir: pulse_runtime_dir.to_string(),
        });
    }
    if let Some(active_dir) = discover_any_pulse_runtime_dir(Path::new("/run/user")) {
        return Ok(AudioInput::Pulse {
            runtime_dir: active_dir,
        });
    }
    if let Some((device, ch_layout)) =
        discover_alsa_capture_device(Path::new("/proc/asound"), Path::new("/dev/snd"))
    {
        return Ok(AudioInput::Alsa { device, ch_layout });
    }
    Err("No active PipeWire socket or ALSA capture device found.".to_string())
}

/// Describe the currently available audio backend for UI display.
pub fn describe_audio_status(pulse_runtime_dir: &str) -> String {
    match select_audio_input(pulse_runtime_dir) {
        Ok(AudioInput::Pulse { .. }) => "🟢 PipeWire".to_string(),
        Ok(AudioInput::Alsa { device, .. }) => format!("🟡 ALSA ({device})"),
        Err(_) => "⚪ Unavailable".to_string(),
    }
}

/// Apply the selected audio input (`-f pulse` or `-f alsa`) to an `ffmpeg` command.
pub fn apply_audio_input(cmd: &mut Command, audio: &AudioInput, pulse_source: &str) {
    match audio {
        AudioInput::Pulse { runtime_dir } => {
            cmd.env("XDG_RUNTIME_DIR", runtime_dir);
            cmd.args(["-f", "pulse", "-i", pulse_source]);
        }
        AudioInput::Alsa { device, ch_layout } => {
            cmd.args(["-f", "alsa"]);
            if let Some(layout) = ch_layout {
                cmd.args(["-ch_layout", layout]);
            }
            cmd.args(["-i", device]);
        }
    }
}

/// Continuous recording channels supported by the `/capture` toolkit.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecordingKind {
    Screen,
    Webcam,
    Mic,
}

/// Snapshot of active recordings and hardware readiness shown in the `/capture` menu.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CaptureStatus {
    pub screen_elapsed_secs: Option<u64>,
    pub webcam_elapsed_secs: Option<u64>,
    pub mic_elapsed_secs: Option<u64>,
    pub webcam_device: Option<String>,
    pub audio_status: String,
}

/// Completed recording artifact ready for upload (deleted automatically when dropped).
pub struct FinishedRecording {
    pub path: PathBuf,
    pub duration_secs: u64,
    pub size_bytes: u64,
    pub has_audio: bool,
}

impl Drop for FinishedRecording {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Active recording handle detached from the menu lock before finalizing.
pub struct ActiveRecording {
    child: Child,
    output_path: PathBuf,
    started_at: Instant,
    has_audio: bool,
    stderr_task: Option<JoinHandle<String>>,
    _cam_guard: Option<OwnedMutexGuard<()>>,
}

#[derive(Default)]
struct CaptureSlots {
    screen: Option<ActiveRecording>,
    webcam: Option<ActiveRecording>,
    mic: Option<ActiveRecording>,
}

type AutoFinishedRx = Arc<Mutex<Option<mpsc::UnboundedReceiver<(RecordingKind, ActiveRecording)>>>>;

/// Coordinates instant captures and stateful Start/Stop recordings.
#[derive(Clone)]
pub struct CaptureManager {
    cfg: Arc<Config>,
    camera: CameraCapture,
    slots: Arc<Mutex<CaptureSlots>>,
    auto_tx: mpsc::UnboundedSender<(RecordingKind, ActiveRecording)>,
    auto_rx: AutoFinishedRx,
}

impl CaptureManager {
    pub fn new(cfg: Arc<Config>, camera: CameraCapture) -> Self {
        let (auto_tx, auto_rx) = mpsc::unbounded_channel();
        Self {
            cfg,
            camera,
            slots: Arc::new(Mutex::new(CaptureSlots::default())),
            auto_tx,
            auto_rx: Arc::new(Mutex::new(Some(auto_rx))),
        }
    }

    pub async fn take_auto_finished_receiver(
        &self,
    ) -> Option<mpsc::UnboundedReceiver<(RecordingKind, ActiveRecording)>> {
        self.auto_rx.lock().await.take()
    }

    pub fn camera(&self) -> &CameraCapture {
        &self.camera
    }

    /// Return current elapsed seconds for any active recordings and live hardware status.
    pub async fn status(&self) -> CaptureStatus {
        let (screen_elapsed_secs, webcam_elapsed_secs, mic_elapsed_secs) = {
            let slots = self.slots.lock().await;
            (
                slots.screen.as_ref().map(|r| r.started_at.elapsed().as_secs()),
                slots.webcam.as_ref().map(|r| r.started_at.elapsed().as_secs()),
                slots.mic.as_ref().map(|r| r.started_at.elapsed().as_secs()),
            )
        };
        CaptureStatus {
            screen_elapsed_secs,
            webcam_elapsed_secs,
            mic_elapsed_secs,
            webcam_device: self.camera.probe_device(),
            audio_status: describe_audio_status(&self.cfg.pulse_runtime_dir),
        }
    }

    /// Capture an instant Wayland screenshot into memory via Linux DRM `kmsgrab` + VAAPI.
    pub async fn capture_screenshot(&self) -> Result<Vec<u8>, String> {
        let drm = discover_drm_device(self.cfg.drm_device.as_deref(), Path::new("/dev/dri"))?;

        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-nostdin",
            "-hide_banner",
            "-loglevel",
            "error",
            "-device",
            &drm,
            "-f",
            "kmsgrab",
            "-i",
            "-",
            "-vf",
            "hwmap=derive_device=vaapi,scale_vaapi=format=nv12,hwdownload,format=nv12",
            "-frames:v",
            "1",
            "-q:v",
            "3",
            "-f",
            "image2pipe",
            "-vcodec",
            "mjpeg",
            "pipe:1",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

        let output = timeout(Duration::from_secs(8), cmd.output())
            .await
            .map_err(|_| format!("Timed out capturing screenshot from {drm}"))?
            .map_err(|e| format!("Failed to run ffmpeg kmsgrab: {e}"))?;

        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if err.is_empty() {
                format!("kmsgrab exited with status {}", output.status)
            } else {
                err
            });
        }

        if !is_valid_jpeg(&output.stdout) {
            return Err(format!(
                "Captured invalid screenshot JPEG ({} bytes)",
                output.stdout.len()
            ));
        }

        Ok(output.stdout)
    }

    /// Start a continuous recording for the requested channel.
    pub async fn start_recording(&self, kind: RecordingKind) -> Result<(), String> {
        {
            let slots = self.slots.lock().await;
            let already_active = match kind {
                RecordingKind::Screen => slots.screen.is_some(),
                RecordingKind::Webcam => slots.webcam.is_some(),
                RecordingKind::Mic => slots.mic.is_some(),
            };
            if already_active {
                return Err(format!("{kind:?} recording is already running."));
            }
        }

        let mut active = match kind {
            RecordingKind::Screen => self.spawn_screen_recorder()?,
            RecordingKind::Webcam => self.spawn_webcam_recorder()?,
            RecordingKind::Mic => self.spawn_mic_recorder()?,
        };

        // Brief check to catch immediate startup failures (missing device, permission error, etc.).
        sleep(Duration::from_millis(250)).await;
        if let Ok(Some(status)) = active.child.try_wait() {
            let _ = fs::remove_file(&active.output_path);
            let stderr = collect_stderr(active.stderr_task.take()).await;
            return Err(if stderr.is_empty() {
                format!("Recorder exited immediately with {status}")
            } else {
                stderr
            });
        }
        active.started_at = Instant::now();
        let token_started_at = active.started_at;

        {
            let mut slots = self.slots.lock().await;
            match kind {
                RecordingKind::Screen => slots.screen = Some(active),
                RecordingKind::Webcam => slots.webcam = Some(active),
                RecordingKind::Mic => slots.mic = Some(active),
            }
        }

        let watch_mgr = self.clone();
        tokio::spawn(async move {
            loop {
                sleep(Duration::from_secs(1)).await;
                let exited = {
                    let mut slots = watch_mgr.slots.lock().await;
                    let slot = match kind {
                        RecordingKind::Screen => &mut slots.screen,
                        RecordingKind::Webcam => &mut slots.webcam,
                        RecordingKind::Mic => &mut slots.mic,
                    };
                    match slot.as_mut() {
                        Some(rec) if rec.started_at == token_started_at => {
                            if matches!(rec.child.try_wait(), Ok(Some(_))) {
                                slot.take()
                            } else {
                                None
                            }
                        }
                        _ => return,
                    }
                };
                if let Some(finished) = exited {
                    let _ = watch_mgr.auto_tx.send((kind, finished));
                    return;
                }
            }
        });

        Ok(())
    }

    /// Detach an active recording slot immediately so the UI updates without waiting for finalization.
    pub async fn take_recording(&self, kind: RecordingKind) -> Option<ActiveRecording> {
        let mut slots = self.slots.lock().await;
        match kind {
            RecordingKind::Screen => slots.screen.take(),
            RecordingKind::Webcam => slots.webcam.take(),
            RecordingKind::Mic => slots.mic.take(),
        }
    }

    /// Stop a detached recording gracefully via `SIGINT` so MP4/OGG headers finalize cleanly.
    pub async fn finalize_recording(
        mut active: ActiveRecording,
    ) -> Result<FinishedRecording, String> {
        let duration_secs = active.started_at.elapsed().as_secs().max(1);

        if !matches!(active.child.try_wait(), Ok(Some(_)))
            && let Some(pid) = active.child.id()
        {
            send_sigint(pid);
        }

        let wait_res = timeout(Duration::from_secs(10), active.child.wait()).await;
        match wait_res {
            Ok(Ok(_)) => {}
            Ok(Err(err)) => {
                let _ = fs::remove_file(&active.output_path);
                return Err(format!("Failed waiting for recorder exit: {err}"));
            }
            Err(_) => {
                let _ = active.child.kill().await;
                let _ = fs::remove_file(&active.output_path);
                return Err("Timed out finalizing recording.".to_string());
            }
        }

        let meta = fs::metadata(&active.output_path).map_err(|e| {
            let _ = fs::remove_file(&active.output_path);
            format!("Recording file missing: {e}")
        })?;
        let size_bytes = meta.len();

        if size_bytes == 0 {
            let stderr = collect_stderr(active.stderr_task.take()).await;
            let _ = fs::remove_file(&active.output_path);
            return Err(if stderr.is_empty() {
                "Recorded file was empty.".to_string()
            } else {
                stderr
            });
        }

        if size_bytes > TELEGRAM_MAX_UPLOAD_BYTES {
            let _ = fs::remove_file(&active.output_path);
            return Err(format!(
                "Recording is {:.1} MiB, exceeding Telegram's 50 MB bot upload limit.",
                size_bytes as f64 / (1024.0 * 1024.0)
            ));
        }

        Ok(FinishedRecording {
            path: active.output_path,
            duration_secs,
            size_bytes,
            has_audio: active.has_audio,
        })
    }

    /// Terminate any active recordings and delete temporary files (called on bot shutdown).
    pub async fn stop_all(&self) {
        let taken = {
            let mut slots = self.slots.lock().await;
            [slots.screen.take(), slots.webcam.take(), slots.mic.take()]
        };
        for mut active in taken.into_iter().flatten() {
            let _ = active.child.kill().await;
            let _ = fs::remove_file(&active.output_path);
        }
    }

    fn spawn_screen_recorder(&self) -> Result<ActiveRecording, String> {
        let drm = discover_drm_device(self.cfg.drm_device.as_deref(), Path::new("/dev/dri"))?;
        let out_path = temp_recording_path("screen", "mp4");
        let has_audio = has_pulse_socket(&self.cfg.pulse_runtime_dir);
        let max_secs = self.cfg.max_recording_secs.to_string();

        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-nostdin")
            .arg("-y")
            .args(["-hide_banner", "-loglevel", "error"])
            .args([
                "-device",
                &drm,
                "-framerate",
                "30",
                "-f",
                "kmsgrab",
                "-i",
                "-",
            ]);

        if has_audio {
            cmd.env("XDG_RUNTIME_DIR", &self.cfg.pulse_runtime_dir);
            cmd.args(["-f", "pulse", "-i", "@DEFAULT_MONITOR@"]);
        }

        cmd.args([
            "-t",
            &max_secs,
            "-vf",
            "hwmap=derive_device=vaapi,scale_vaapi=format=nv12:mode=fast",
            "-c:v",
            "h264_vaapi",
            "-qp",
            "26",
        ]);

        if has_audio {
            cmd.args(["-c:a", "aac", "-b:a", "128k"]);
        }

        cmd.args(["-movflags", "+faststart"])
            .arg(&out_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start screen recording: {e}"))?;
        let stderr_task = spawn_stderr_drain(&mut child);
        Ok(ActiveRecording {
            child,
            output_path: out_path,
            started_at: Instant::now(),
            has_audio,
            stderr_task,
            _cam_guard: None,
        })
    }

    fn spawn_webcam_recorder(&self) -> Result<ActiveRecording, String> {
        let cam_dev = self.camera.resolve_device()?;
        let cam_guard = self
            .camera
            .try_lock_owned()
            .ok_or_else(|| "Webcam is currently busy. Try again in a moment.".to_string())?;
        let out_path = temp_recording_path("webcam", "mp4");
        let audio = select_audio_input(&self.cfg.pulse_runtime_dir).ok();
        let has_audio = audio.is_some();
        let max_secs = self.cfg.max_recording_secs.to_string();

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
                "30",
                "-i",
                &cam_dev,
            ]);

        if let Some(ref audio_in) = audio {
            apply_audio_input(&mut cmd, audio_in, "default");
        }

        cmd.args([
            "-t",
            &max_secs,
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "24",
            "-pix_fmt",
            "yuv420p",
        ]);

        if has_audio {
            cmd.args(["-c:a", "aac", "-b:a", "128k"]);
        }

        cmd.args(["-movflags", "+faststart"])
            .arg(&out_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start webcam recording: {e}"))?;
        let stderr_task = spawn_stderr_drain(&mut child);
        Ok(ActiveRecording {
            child,
            output_path: out_path,
            started_at: Instant::now(),
            has_audio,
            stderr_task,
            _cam_guard: Some(cam_guard),
        })
    }

    fn spawn_mic_recorder(&self) -> Result<ActiveRecording, String> {
        let audio = select_audio_input(&self.cfg.pulse_runtime_dir)?;

        let out_path = temp_recording_path("mic", "ogg");
        let max_secs = self.cfg.max_recording_secs.to_string();

        let mut cmd = Command::new("ffmpeg");
        cmd.arg("-nostdin")
            .arg("-y")
            .args(["-hide_banner", "-loglevel", "error"]);
        apply_audio_input(&mut cmd, &audio, "default");
        cmd.args(["-t", &max_secs, "-c:a", "libopus", "-b:a", "64k"])
            .arg(&out_path)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to start mic recording: {e}"))?;
        let stderr_task = spawn_stderr_drain(&mut child);
        Ok(ActiveRecording {
            child,
            output_path: out_path,
            started_at: Instant::now(),
            has_audio: true,
            stderr_task,
            _cam_guard: None,
        })
    }
}

fn send_sigint(pid: u32) {
    if let Ok(raw_pid) = libc::pid_t::try_from(pid) {
        // SAFETY: Valid child PID owned by this process; sends SIGINT so ffmpeg finalizes output cleanly.
        unsafe {
            libc::kill(raw_pid, libc::SIGINT);
        }
    }
}

/// Continuously drain child stderr into a bounded tail buffer so the pipe never blocks.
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

fn temp_recording_path(prefix: &str, ext: &str) -> PathBuf {
    let ts = Local::now().format("%Y%m%d_%H%M%S_%3f");
    std::env::temp_dir().join(format!("specter_{prefix}_{ts}.{ext}"))
}

fn has_pulse_socket(runtime_dir: &str) -> bool {
    Path::new(runtime_dir).join("pulse/native").exists()
}

fn discover_any_pulse_runtime_dir(run_user_dir: &Path) -> Option<String> {
    let entries = fs::read_dir(run_user_dir).ok()?;
    let mut dirs: Vec<PathBuf> = entries
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.join("pulse/native").exists())
        .collect();
    dirs.sort();
    dirs.into_iter().find_map(|p| {
        // Verify we can actually read the socket directory/file metadata before choosing it.
        fs::metadata(p.join("pulse/native")).ok()?;
        Some(p.to_string_lossy().into_owned())
    })
}

fn discover_alsa_capture_device(
    asound_dir: &Path,
    snd_dir: &Path,
) -> Option<(String, Option<String>)> {
    if let Ok(pcm_text) = fs::read_to_string(asound_dir.join("pcm"))
        && let Some(found) = parse_alsa_capture_devices(&pcm_text, asound_dir, snd_dir)
            .into_iter()
            .next()
    {
        return Some(found);
    }

    let mut nodes: Vec<(u32, u32)> = fs::read_dir(snd_dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            parse_snd_capture_node(&name)
        })
        .collect();
    nodes.sort();
    nodes.into_iter().next().map(|(card, dev)| {
        let layout = detect_alsa_capture_layout(asound_dir, card);
        (format!("plughw:{card},{dev}"), layout)
    })
}

fn parse_alsa_capture_devices(
    pcm_text: &str,
    asound_dir: &Path,
    snd_dir: &Path,
) -> Vec<(String, Option<String>)> {
    let mut candidates: Vec<(bool, u32, u32)> = Vec::new();
    for line in pcm_text.lines() {
        let mut parts = line.split(':');
        let Some(id_part) = parts.next().map(str::trim) else {
            continue;
        };
        let Some((card_str, dev_str)) = id_part.split_once('-') else {
            continue;
        };
        let (Ok(card), Ok(dev)) = (card_str.parse::<u32>(), dev_str.parse::<u32>()) else {
            continue;
        };
        let rest: String = parts.collect::<Vec<_>>().join(":");
        if !rest.to_ascii_lowercase().contains("capture") {
            continue;
        }
        if !snd_dir.join(format!("pcmC{card}D{dev}c")).exists() {
            continue;
        }
        let is_usb = rest.to_ascii_lowercase().contains("usb");
        candidates.push((!is_usb, card, dev));
    }
    candidates.sort();
    candidates
        .into_iter()
        .map(|(_, card, dev)| {
            let layout = detect_alsa_capture_layout(asound_dir, card);
            (format!("plughw:{card},{dev}"), layout)
        })
        .collect()
}

fn detect_alsa_capture_layout(asound_dir: &Path, card: u32) -> Option<String> {
    let stream0 = fs::read_to_string(asound_dir.join(format!("card{card}/stream0"))).ok()?;
    let capture_section = stream0.split("Capture:").nth(1).unwrap_or(&stream0);
    if capture_section.contains("Channels: 1") || capture_section.contains("Channel map: MONO") {
        Some("mono".to_string())
    } else {
        Some("stereo".to_string())
    }
}

fn parse_snd_capture_node(name: &str) -> Option<(u32, u32)> {
    let body = name.strip_prefix("pcmC")?.strip_suffix('c')?;
    let (card_str, dev_str) = body.split_once('D')?;
    Some((card_str.parse().ok()?, dev_str.parse().ok()?))
}

/// Locate an active DRM card device (preferring explicit override if provided).
pub fn discover_drm_device(preferred: Option<&str>, dri_dir: &Path) -> Result<String, String> {
    if let Some(dev) = preferred {
        if Path::new(dev).exists() {
            return Ok(dev.to_string());
        }
        return Err(format!("Configured DRM device '{dev}' does not exist."));
    }

    let entries =
        fs::read_dir(dri_dir).map_err(|e| format!("Cannot read {}: {e}", dri_dir.display()))?;
    let mut cards: Vec<String> = entries
        .filter_map(Result::ok)
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            if name.starts_with("card") {
                Some(e.path().to_string_lossy().into_owned())
            } else {
                None
            }
        })
        .collect();
    cards.sort();

    cards
        .into_iter()
        .next()
        .ok_or_else(|| format!("No DRM card devices found in {}", dri_dir.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn discovers_sorted_drm_card() {
        let tmp = std::env::temp_dir().join(format!("specter_dri_test_{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        fs::write(tmp.join("renderD128"), b"").unwrap();
        fs::write(tmp.join("card1"), b"").unwrap();
        fs::write(tmp.join("card0"), b"").unwrap();

        let found = discover_drm_device(None, &tmp).unwrap();
        fs::remove_dir_all(&tmp).ok();
        assert!(found.ends_with("card0"));
    }

    #[test]
    fn prefers_explicit_drm_override_when_present() {
        let tmp = std::env::temp_dir().join(format!("specter_dri_pref_{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let card1 = tmp.join("card1");
        fs::write(&card1, b"").unwrap();

        let found = discover_drm_device(Some(card1.to_str().unwrap()), &tmp).unwrap();
        fs::remove_dir_all(&tmp).ok();
        assert_eq!(found, card1.to_str().unwrap());
    }

    #[test]
    fn detects_pulse_socket_and_parses_alsa_plughw_devices() {
        let tmp = std::env::temp_dir().join(format!("specter_audio_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        fs::create_dir_all(tmp.join("pulse")).unwrap();
        assert!(!has_pulse_socket(tmp.to_str().unwrap()));
        fs::write(tmp.join("pulse/native"), b"").unwrap();
        assert!(has_pulse_socket(tmp.to_str().unwrap()));

        let asound = tmp.join("asound");
        let snd = tmp.join("snd");
        fs::create_dir_all(asound.join("card2")).unwrap();
        fs::create_dir_all(&snd).unwrap();
        assert_eq!(discover_alsa_capture_device(&asound, &snd), None);

        fs::write(snd.join("pcmC0D3p"), b"").unwrap();
        fs::write(snd.join("pcmC1D0c"), b"").unwrap();
        fs::write(snd.join("pcmC2D0c"), b"").unwrap();
        fs::write(
            asound.join("pcm"),
            "00-03: HDMI 0 : HDMI 0 : playback 1\n\
             01-00: ALC897 Analog : ALC897 Analog : playback 1 : capture 1\n\
             02-00: USB Audio : USB Audio : capture 1\n",
        )
        .unwrap();
        fs::write(
            asound.join("card2/stream0"),
            "USB Audio\n\nCapture:\n  Interface 3\n    Channels: 1\n    Channel map: MONO\n",
        )
        .unwrap();

        let devices = parse_alsa_capture_devices(
            &fs::read_to_string(asound.join("pcm")).unwrap(),
            &asound,
            &snd,
        );
        assert_eq!(
            devices,
            vec![
                ("plughw:2,0".to_string(), Some("mono".to_string())),
                ("plughw:1,0".to_string(), None),
            ]
        );
        assert_eq!(
            discover_alsa_capture_device(&asound, &snd),
            Some(("plughw:2,0".to_string(), Some("mono".to_string())))
        );

        let _ = fs::remove_dir_all(&tmp);
    }
}
