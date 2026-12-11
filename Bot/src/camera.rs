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

    pub fn resolution(&self) -> &str {
        &self.resolution
    }

    /// Dynamically resolve the active V4L2 capture device node (handles hot-plug and renumbering).
    pub fn resolve_device(&self) -> Result<String, String> {
        discover_camera_device(
            &self.device,
            Path::new("/sys/class/video4linux"),
            Path::new("/dev"),
        )
    }

    /// Return the currently available capture device path without failing.
    pub fn probe_device(&self) -> Option<String> {
        self.resolve_device().ok()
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

        let device = self.resolve_device()?;
        match run_ffmpeg_jpeg_once(&device, Some((&self.resolution, "mjpeg"))).await {
            Ok(jpeg) => Ok(jpeg),
            Err(primary_err) => {
                // If the device is still attached, retry with V4L2 auto-negotiated format/size.
                if Path::new(&device).exists()
                    && let Ok(jpeg) = run_ffmpeg_jpeg_once(&device, None).await
                {
                    return Ok(jpeg);
                }
                Err(primary_err)
            }
        }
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

async fn run_ffmpeg_jpeg_once(
    device: &str,
    format_and_size: Option<(&str, &str)>,
) -> Result<Vec<u8>, String> {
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
    ]);
    if let Some((resolution, input_format)) = format_and_size {
        cmd.args([
            "-input_format",
            input_format,
            "-video_size",
            resolution,
            "-framerate",
            "30",
        ]);
    }
    cmd.args([
        "-i",
        device,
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
        .map_err(|_| format!("Timed out capturing from {device}"))?
        .map_err(|e| format!("Failed to spawn ffmpeg for {device}: {e}"))?;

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
            "Captured invalid or empty JPEG ({} bytes) from {device}",
            output.stdout.len()
        ));
    }

    Ok(output.stdout)
}

/// Discover an active V4L2 capture node, skipping metadata-only nodes (`index != 0`) when possible.
pub fn discover_camera_device(
    preferred: &str,
    sysfs_v4l_dir: &Path,
    dev_dir: &Path,
) -> Result<String, String> {
    if !preferred.is_empty() && !preferred.eq_ignore_ascii_case("auto") {
        let pref_path = Path::new(preferred);
        if pref_path.exists() {
            let name = pref_path.file_name().and_then(|n| n.to_str());
            let is_metadata_only = name
                .and_then(|n| fs::read_to_string(sysfs_v4l_dir.join(n).join("index")).ok())
                .is_some_and(|idx| idx.trim() != "0");
            if !is_metadata_only {
                return Ok(preferred.to_string());
            }
        }
    }

    let mut sysfs_candidates: Vec<(bool, u32, String)> = Vec::new();
    if let Ok(entries) = fs::read_dir(sysfs_v4l_dir) {
        for entry in entries.filter_map(Result::ok) {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            let Some(num_str) = name.strip_prefix("video") else {
                continue;
            };
            let Ok(num) = num_str.parse::<u32>() else {
                continue;
            };
            let dev_node = dev_dir.join(&name);
            if !dev_node.exists() {
                continue;
            }
            let is_primary_index = fs::read_to_string(entry.path().join("index"))
                .map(|s| s.trim() == "0")
                .unwrap_or(true);
            sysfs_candidates.push((!is_primary_index, num, dev_node.to_string_lossy().into_owned()));
        }
    }
    sysfs_candidates.sort();
    if let Some((_, _, path)) = sysfs_candidates.into_iter().next() {
        return Ok(path);
    }

    let mut dev_candidates: Vec<(u32, String)> = Vec::new();
    if let Ok(entries) = fs::read_dir(dev_dir) {
        for entry in entries.filter_map(Result::ok) {
            let Ok(name) = entry.file_name().into_string() else {
                continue;
            };
            if let Some(num) = name.strip_prefix("video").and_then(|s| s.parse::<u32>().ok()) {
                dev_candidates.push((num, entry.path().to_string_lossy().into_owned()));
            }
        }
    }
    dev_candidates.sort();
    dev_candidates
        .into_iter()
        .next()
        .map(|(_, path)| path)
        .ok_or_else(|| "No webcam connected.".to_string())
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

    #[test]
    fn discovers_primary_v4l2_node_and_handles_missing_and_hotplug() {
        let tmp = std::env::temp_dir().join(format!("specter_cam_disc_{}", std::process::id()));
        let _ = fs::remove_dir_all(&tmp);
        let sysfs = tmp.join("sys_v4l");
        let dev = tmp.join("dev");
        fs::create_dir_all(&sysfs).unwrap();
        fs::create_dir_all(&dev).unwrap();

        assert_eq!(
            discover_camera_device("/dev/video0", &sysfs, &dev),
            Err("No webcam connected.".to_string())
        );

        // Hot-plugged as video2 (capture index=0) and video3 (metadata index=1)
        fs::create_dir_all(sysfs.join("video1")).unwrap();
        fs::write(sysfs.join("video1/index"), "1\n").unwrap();
        fs::write(dev.join("video1"), b"").unwrap();
        fs::create_dir_all(sysfs.join("video2")).unwrap();
        fs::write(sysfs.join("video2/index"), "0\n").unwrap();
        fs::write(dev.join("video2"), b"").unwrap();

        let found = discover_camera_device("/dev/video0", &sysfs, &dev).unwrap();
        assert_eq!(found, dev.join("video2").to_string_lossy());

        let _ = fs::remove_dir_all(&tmp);
    }
}
