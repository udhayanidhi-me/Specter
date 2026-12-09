use std::{process::Stdio, sync::Arc, time::Duration};

use tokio::{
    process::Command,
    sync::{Mutex, OwnedMutexGuard},
    time::timeout,
};

/// Fast in-memory webcam capture backed by `ffmpeg` V4L2 MJPG -> JPEG pipe.
#[derive(Clone)]
pub struct CameraCapture {
    device: String,
    resolution: String,
    lock: Arc<Mutex<()>>,
}

impl CameraCapture {
    pub fn new(device: impl Into<String>, resolution: impl Into<String>) -> Self {
        Self {
            device: device.into(),
            resolution: resolution.into(),
            lock: Arc::new(Mutex::new(())),
        }
    }

    pub fn device(&self) -> &str {
        &self.device
    }

    pub fn resolution(&self) -> &str {
        &self.resolution
    }

    /// Try to acquire exclusive webcam access without waiting (used for continuous recording).
    pub fn try_lock_owned(&self) -> Option<OwnedMutexGuard<()>> {
        Arc::clone(&self.lock).try_lock_owned().ok()
    }

    /// Capture a single JPEG frame directly into memory (no temp files).
    pub async fn capture_jpeg(&self) -> Result<Vec<u8>, String> {
        let _guard = self.lock.try_lock().map_err(|_| {
            "Webcam is busy (video recording or another capture active)".to_string()
        })?;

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
}
