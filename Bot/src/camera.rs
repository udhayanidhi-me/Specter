use std::{
    fs,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{Arc, Mutex as StdMutex},
    time::Duration,
};

use tokio::{
    process::Command,
    sync::{Mutex, OwnedMutexGuard, watch},
    time::timeout,
};

/// Optional live-frame fallback when `/dev/video*` is exclusively held by a live stream.
#[derive(Clone)]
pub enum LiveFrameSource {
    JpegWatch(watch::Receiver<Option<Arc<Vec<u8>>>>),
    HlsDir(PathBuf),
}

/// Fast in-memory webcam capture backed by `ffmpeg` V4L2 MJPG -> JPEG pipe.
#[derive(Clone)]
pub struct CameraCapture {
    device: String,
    resolution: String,
    lock: Arc<Mutex<()>>,
    live_source: Arc<StdMutex<Option<LiveFrameSource>>>,
}

impl CameraCapture {
    pub fn new(device: impl Into<String>, resolution: impl Into<String>) -> Self {
        Self {
            device: device.into(),
            resolution: resolution.into(),
            lock: Arc::new(Mutex::new(())),
            live_source: Arc::new(StdMutex::new(None)),
        }
    }

    pub fn device(&self) -> &str {
        &self.device
    }

    pub fn resolution(&self) -> &str {
        &self.resolution
    }

    /// Attach or clear an active live stream frame source for lock-free snapshots.
    pub fn set_live_source(&self, source: Option<LiveFrameSource>) {
        if let Ok(mut guard) = self.live_source.lock() {
            *guard = source;
        }
    }

    /// Try to acquire exclusive webcam access without waiting (used for continuous recording).
    pub fn try_lock_owned(&self) -> Option<OwnedMutexGuard<()>> {
        Arc::clone(&self.lock).try_lock_owned().ok()
    }

    /// Capture a single JPEG frame directly into memory (no temp files).
    pub async fn capture_jpeg(&self) -> Result<Vec<u8>, String> {
        let Ok(_guard) = self.lock.try_lock() else {
            if let Some(frame) = self.capture_from_live_source().await {
                return Ok(frame);
            }
            return Err("Webcam is busy (video recording or another capture active)".to_string());
        };

        let mut cmd = Command::new("ffmpeg");
        cmd.args([
            "-hide_banner",
            "-loglevel",
            "error",
            "-fflags",
            "nobuffer",
            "-probesize",
            "32",
            "-analyzeduration",
            "0",
            "-f",
            "v4l2",
            "-input_format",
            "mjpeg",
            "-video_size",
            &self.resolution,
            "-framerate",
            "30",
            "-i",
            &self.device,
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

        // Allow up to 10s for UVC cold wake-up and auto-exposure settle.
        let output = timeout(Duration::from_secs(10), cmd.output())
            .await
            .map_err(|_| format!("Timed out capturing from {}", self.device))?
            .map_err(|e| format!("Failed to spawn ffmpeg for {}: {e}", self.device))?;

        if !output.status.success() {
            let err = String::from_utf8_lossy(&output.stderr).trim().to_string();
            return Err(if err.is_empty() {
                format!("ffmpeg exited with status {}", output.status)
            } else {
                err
            });
        }

        if !is_valid_jpeg(&output.stdout) {
            return Err(format!(
                "Captured invalid or empty JPEG ({} bytes) from {}",
                output.stdout.len(),
                self.device
            ));
        }

        Ok(output.stdout)
    }

    async fn capture_from_live_source(&self) -> Option<Vec<u8>> {
        let source = self.live_source.lock().ok().and_then(|g| g.clone())?;
        match source {
            LiveFrameSource::JpegWatch(rx) => {
                let frame = rx.borrow().clone()?;
                if is_valid_jpeg(&frame) {
                    Some((*frame).clone())
                } else {
                    None
                }
            }
            LiveFrameSource::HlsDir(dir) => extract_frame_from_hls_dir(&dir).await,
        }
    }
}

async fn extract_frame_from_hls_dir(dir: &Path) -> Option<Vec<u8>> {
    let mut segments: Vec<PathBuf> = fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "ts"))
        .collect();
    segments.sort();
    // Prefer the most recently completed segment when multiple exist.
    let target = if segments.len() >= 2 {
        segments.get(segments.len() - 2)?
    } else {
        segments.last()?
    };

    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-nostdin", "-hide_banner", "-loglevel", "error", "-i"])
        .arg(target)
        .args([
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
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let output = timeout(Duration::from_secs(4), cmd.output())
        .await
        .ok()?
        .ok()?;
    if output.status.success() && is_valid_jpeg(&output.stdout) {
        Some(output.stdout)
    } else {
        None
    }
}

/// Verify JPEG SOI (`FF D8`) and EOI (`FF D9`) markers.
pub fn is_valid_jpeg(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && bytes[0] == 0xFF
        && bytes[1] == 0xD8
        && bytes[bytes.len() - 2] == 0xFF
        && bytes[bytes.len() - 1] == 0xD9
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_jpeg_magic_bytes() {
        assert!(is_valid_jpeg(&[0xFF, 0xD8, 0x00, 0xFF, 0xD9]));
        assert!(!is_valid_jpeg(&[0xFF, 0xD8]));
        assert!(!is_valid_jpeg(&[0x00, 0x01, 0x02, 0x03]));
    }

    #[tokio::test]
    async fn capture_jpeg_uses_live_frame_when_camera_locked() {
        let cam = CameraCapture::new("/dev/nonexistent_video", "640x480");
        let jpeg = vec![0xFF, 0xD8, 0xFF, 0xE0, 0x11, 0x22, 0xFF, 0xD9];
        let (_tx, rx) = watch::channel(Some(Arc::new(jpeg.clone())));
        cam.set_live_source(Some(LiveFrameSource::JpegWatch(rx)));

        let _lock = cam.try_lock_owned().unwrap();
        let captured = cam.capture_jpeg().await.unwrap();
        assert_eq!(captured, jpeg);
    }
}
