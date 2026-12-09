use std::{
    collections::HashMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Stdio,
    sync::Arc,
    time::{Duration, SystemTime},
};

use chrono::{DateTime, Local};
use teloxide::types::MessageId;
use tokio::{process::Command, sync::Mutex, time::timeout};

pub const PAGE_SIZE: usize = 8;
pub const PREVIEW_CHUNK_CHARS: usize = 3000;
pub const TELEGRAM_MAX_UPLOAD_BYTES: u64 = 49 * 1024 * 1024;
pub const TELEGRAM_MAX_DOWNLOAD_BYTES: u64 = 20 * 1024 * 1024;
const CORRUPT_MAGIC: &[u8; 8] = b"SPCRPT01";
const CORRUPT_FOOTER_LEN: u64 = 32;

/// Sort criteria for directory listings.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum SortBy {
    #[default]
    Name,
    Size,
    Modified,
}

impl SortBy {
    pub fn next(self) -> Self {
        match self {
            Self::Name => Self::Size,
            Self::Size => Self::Modified,
            Self::Modified => Self::Name,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Name => "Name",
            Self::Size => "Size",
            Self::Modified => "Date",
        }
    }
}

/// Active clipboard operation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ClipboardOp {
    Copy(PathBuf),
    Cut(PathBuf),
}

impl ClipboardOp {
    pub fn path(&self) -> &Path {
        match self {
            Self::Copy(p) | Self::Cut(p) => p,
        }
    }
}

/// Expected next user message while a prompt is active in `/files`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PromptKind {
    NewFolder { dir: PathBuf },
    NewFile { dir: PathBuf },
    Rename { target: PathBuf },
    Search { dir: PathBuf },
    Upload { dir: PathBuf },
    WritePath { path: PathBuf },
}

#[derive(Clone, Debug)]
pub struct PendingPrompt {
    pub menu_msg_id: MessageId,
    pub kind: PromptKind,
}

/// A single entry in a directory listing.
#[derive(Clone, Debug)]
pub struct DirEntryItem {
    pub id: u64,
    pub name: String,
    pub is_dir: bool,
    pub is_corrupted: bool,
    pub size_bytes: u64,
}

/// Result of listing a directory page.
#[derive(Clone, Debug)]
pub struct DirListing {
    pub cwd: PathBuf,
    pub cwd_id: u64,
    pub page: usize,
    pub total_pages: usize,
    pub total_items: usize,
    pub items: Vec<DirEntryItem>,
    pub sort_by: SortBy,
    pub show_hidden: bool,
    pub clipboard: Option<ClipboardOp>,
}

/// Detailed metadata about a file or directory.
#[derive(Clone, Debug)]
pub struct PathDetails {
    pub id: u64,
    pub path: PathBuf,
    pub name: String,
    pub is_dir: bool,
    pub size_bytes: u64,
    pub dir_children_count: Option<usize>,
    pub mode_str: String,
    pub modified: Option<DateTime<Local>>,
    pub mime_type: String,
    pub is_image: bool,
    pub is_archive: bool,
    pub is_corrupted: bool,
    pub is_protected: bool,
}

/// Paginated text preview result.
#[derive(Clone, Debug)]
pub struct TextPreview {
    pub path: PathBuf,
    pub file_id: u64,
    pub page: usize,
    pub total_pages: usize,
    pub total_bytes: u64,
    pub content: String,
}

/// Temporary archive file removed automatically on drop.
pub struct TempArchive {
    pub path: PathBuf,
    pub size_bytes: u64,
}

impl Drop for TempArchive {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// Bidirectional compact ID registry keeping Telegram `callback_data` well under 64 bytes.
#[derive(Default)]
pub struct PathRegistry {
    next_id: u64,
    id_to_path: HashMap<u64, PathBuf>,
    path_to_id: HashMap<PathBuf, u64>,
}

impl PathRegistry {
    pub fn register(&mut self, path: &Path) -> u64 {
        if let Some(&id) = self.path_to_id.get(path) {
            return id;
        }
        if self.id_to_path.len() > 8192 {
            self.id_to_path.clear();
            self.path_to_id.clear();
        }
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let id = self.next_id;
        let owned = path.to_path_buf();
        self.id_to_path.insert(id, owned.clone());
        self.path_to_id.insert(owned, id);
        id
    }

    pub fn resolve(&self, id: u64) -> Option<PathBuf> {
        self.id_to_path.get(&id).cloned()
    }
}

struct FmState {
    cwd: PathBuf,
    page: usize,
    sort_by: SortBy,
    show_hidden: bool,
    clipboard: Option<ClipboardOp>,
    pending: Option<PendingPrompt>,
    registry: PathRegistry,
}

/// Thread-safe File Manager state and filesystem operations.
#[derive(Clone)]
pub struct FileManager {
    home: PathBuf,
    state: Arc<Mutex<FmState>>,
}

impl FileManager {
    pub fn new(home: PathBuf) -> Self {
        let start_dir = if home.is_dir() {
            home.clone()
        } else {
            PathBuf::from("/")
        };
        let mut registry = PathRegistry::default();
        registry.register(&start_dir);
        Self {
            home,
            state: Arc::new(Mutex::new(FmState {
                cwd: start_dir,
                page: 0,
                sort_by: SortBy::Name,
                show_hidden: false,
                clipboard: None,
                pending: None,
                registry,
            })),
        }
    }

    pub fn home_dir(&self) -> &Path {
        &self.home
    }

    pub async fn register_path(&self, path: &Path) -> u64 {
        let mut st = self.state.lock().await;
        st.registry.register(path)
    }

    pub async fn resolve_id(&self, id: u64) -> Option<PathBuf> {
        let st = self.state.lock().await;
        st.registry.resolve(id)
    }

    pub async fn cwd(&self) -> PathBuf {
        self.state.lock().await.cwd.clone()
    }

    pub async fn set_cwd(&self, dir: PathBuf) -> Result<(), String> {
        if !dir.is_dir() {
            return Err(format!("Not a directory: {}", dir.display()));
        }
        let mut st = self.state.lock().await;
        st.cwd = dir;
        st.page = 0;
        Ok(())
    }

    pub async fn go_up(&self) -> PathBuf {
        let mut st = self.state.lock().await;
        if let Some(parent) = st.cwd.parent() {
            st.cwd = parent.to_path_buf();
            st.page = 0;
        }
        st.cwd.clone()
    }

    pub async fn set_page(&self, page: usize) {
        self.state.lock().await.page = page;
    }

    pub async fn cycle_sort(&self) -> SortBy {
        let mut st = self.state.lock().await;
        st.sort_by = st.sort_by.next();
        st.page = 0;
        st.sort_by
    }

    pub async fn toggle_hidden(&self) -> bool {
        let mut st = self.state.lock().await;
        st.show_hidden = !st.show_hidden;
        st.page = 0;
        st.show_hidden
    }

    pub async fn set_clipboard(&self, op: Option<ClipboardOp>) {
        self.state.lock().await.clipboard = op;
    }

    pub async fn set_pending(&self, prompt: Option<PendingPrompt>) {
        self.state.lock().await.pending = prompt;
    }

    pub async fn take_pending(&self) -> Option<PendingPrompt> {
        self.state.lock().await.pending.take()
    }

    /// List the current working directory with sorting and pagination.
    pub async fn list_current(&self) -> Result<DirListing, String> {
        let (cwd, mut page, sort_by, show_hidden, clipboard) = {
            let st = self.state.lock().await;
            (
                st.cwd.clone(),
                st.page,
                st.sort_by,
                st.show_hidden,
                st.clipboard.clone(),
            )
        };

        let raw_entries =
            tokio::task::spawn_blocking(move || read_sorted_dir(&cwd, sort_by, show_hidden))
                .await
                .map_err(|e| format!("Directory read panicked: {e}"))??;

        let total_items = raw_entries.len();
        let total_pages = total_items.div_ceil(PAGE_SIZE).max(1);
        if page >= total_pages {
            page = total_pages - 1;
        }

        let start = page * PAGE_SIZE;
        let end = (start + PAGE_SIZE).min(total_items);

        let mut st = self.state.lock().await;
        st.page = page;
        let cwd_path = st.cwd.clone();
        let cwd_id = st.registry.register(&cwd_path);

        let mut items = Vec::with_capacity(end.saturating_sub(start));
        for entry in raw_entries.into_iter().skip(start).take(end - start) {
            let id = st.registry.register(&entry.path);
            items.push(DirEntryItem {
                id,
                name: entry.name,
                is_dir: entry.is_dir,
                is_corrupted: entry.is_corrupted,
                size_bytes: entry.size_bytes,
            });
        }

        Ok(DirListing {
            cwd: st.cwd.clone(),
            cwd_id,
            page,
            total_pages,
            total_items,
            items,
            sort_by,
            show_hidden,
            clipboard,
        })
    }

    /// Gather detailed metadata for a file or directory.
    pub async fn inspect_path(&self, path: &Path) -> Result<PathDetails, String> {
        let path_buf = path.to_path_buf();
        let details = tokio::task::spawn_blocking(move || build_path_details(&path_buf))
            .await
            .map_err(|e| format!("Metadata read panicked: {e}"))??;

        let id = self.register_path(path).await;
        Ok(PathDetails { id, ..details })
    }

    /// Read a UTF-8 safe page of a text file for inline Telegram preview.
    pub async fn read_text_preview(&self, path: &Path, page: usize) -> Result<TextPreview, String> {
        let path_buf = path.to_path_buf();
        let (total_bytes, full_text) =
            tokio::task::spawn_blocking(move || read_preview_text(&path_buf))
                .await
                .map_err(|e| format!("File preview panicked: {e}"))??;

        let chars: Vec<char> = full_text.chars().collect();
        let total_pages = chars.len().div_ceil(PREVIEW_CHUNK_CHARS).max(1);
        let clamped_page = page.min(total_pages - 1);
        let start = clamped_page * PREVIEW_CHUNK_CHARS;
        let end = (start + PREVIEW_CHUNK_CHARS).min(chars.len());
        let chunk: String = chars[start..end].iter().collect();

        let file_id = self.register_path(path).await;
        Ok(TextPreview {
            path: path.to_path_buf(),
            file_id,
            page: clamped_page,
            total_pages,
            total_bytes,
            content: chunk,
        })
    }

    pub async fn create_dir(&self, parent: &Path, name: &str) -> Result<PathBuf, String> {
        let clean = validate_single_name(name)?;
        let target = parent.join(clean);
        tokio::fs::create_dir(&target)
            .await
            .map_err(|e| format!("Failed to create folder: {e}"))?;
        Ok(target)
    }

    pub async fn create_file(
        &self,
        parent: &Path,
        name: &str,
        content: &str,
    ) -> Result<PathBuf, String> {
        let clean = validate_single_name(name)?;
        let target = parent.join(clean);
        if target.exists() {
            return Err(format!("'{}' already exists.", target.display()));
        }
        tokio::fs::write(&target, content.as_bytes())
            .await
            .map_err(|e| format!("Failed to create file: {e}"))?;
        Ok(target)
    }

    pub async fn write_file_content(&self, target: &Path, content: &str) -> Result<(), String> {
        if target.is_dir() {
            return Err("Cannot overwrite a directory as text.".to_string());
        }
        tokio::fs::write(target, content.as_bytes())
            .await
            .map_err(|e| format!("Failed to write file: {e}"))
    }

    pub async fn rename_entry(&self, target: &Path, new_name: &str) -> Result<PathBuf, String> {
        if is_protected_root(target) {
            return Err("Cannot rename a protected root directory.".to_string());
        }
        let clean = validate_single_name(new_name)?;
        let parent = target
            .parent()
            .ok_or_else(|| "Target has no parent directory.".to_string())?;
        let dest = parent.join(clean);
        if dest.exists() {
            return Err(format!("'{}' already exists.", dest.display()));
        }
        tokio::fs::rename(target, &dest)
            .await
            .map_err(|e| format!("Rename failed: {e}"))?;
        Ok(dest)
    }

    pub async fn paste_clipboard(&self, dest_dir: &Path) -> Result<PathBuf, String> {
        let clip = self
            .state
            .lock()
            .await
            .clipboard
            .clone()
            .ok_or_else(|| "Clipboard is empty.".to_string())?;

        let src = clip.path().to_path_buf();
        if !src.exists() {
            return Err("Clipboard source no longer exists.".to_string());
        }

        let base_name = src
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or_else(|| "Invalid source filename.".to_string())?;

        if src.is_dir() && dest_dir.starts_with(&src) {
            return Err("Cannot paste a folder inside itself.".to_string());
        }

        let is_cut = matches!(clip, ClipboardOp::Cut(_));
        let dest = if is_cut {
            let candidate = dest_dir.join(base_name);
            if candidate.exists() {
                return Err(format!(
                    "Destination '{}' already exists.",
                    candidate.display()
                ));
            }
            candidate
        } else {
            unique_dest_path(dest_dir, base_name)
        };

        let src_clone = src.clone();
        let dest_clone = dest.clone();
        tokio::task::spawn_blocking(move || -> Result<(), String> {
            if is_cut {
                if is_protected_root(&src_clone) {
                    return Err("Cannot move a protected root directory.".to_string());
                }
                if fs::rename(&src_clone, &dest_clone).is_err() {
                    // Cross-filesystem move fallback (e.g., /home/neo <-> /media/Data).
                    copy_recursive(&src_clone, &dest_clone)?;
                    if src_clone.is_dir() {
                        fs::remove_dir_all(&src_clone)
                            .map_err(|e| format!("Cleanup after move failed: {e}"))?;
                    } else {
                        fs::remove_file(&src_clone)
                            .map_err(|e| format!("Cleanup after move failed: {e}"))?;
                    }
                }
            } else {
                copy_recursive(&src_clone, &dest_clone)?;
            }
            Ok(())
        })
        .await
        .map_err(|e| format!("Paste failed: {e}"))??;

        if is_cut {
            self.state.lock().await.clipboard = None;
        }
        Ok(dest)
    }

    /// Scramble a file's bytes in-place so no application can open it, keeping it 100% reversible.
    pub async fn corrupt_file(&self, target: &Path) -> Result<(), String> {
        if is_protected_root(target) {
            return Err("Cannot corrupt a protected system path.".to_string());
        }
        let target_buf = target.to_path_buf();
        tokio::task::spawn_blocking(move || corrupt_file_sync(&target_buf))
            .await
            .map_err(|e| format!("Corrupt task failed: {e}"))?
    }

    /// Restore a Specter-corrupted file back to its exact original bytes.
    pub async fn uncorrupt_file(&self, target: &Path) -> Result<(), String> {
        let target_buf = target.to_path_buf();
        tokio::task::spawn_blocking(move || uncorrupt_file_sync(&target_buf))
            .await
            .map_err(|e| format!("Uncorrupt task failed: {e}"))?
    }

    pub async fn delete_path(&self, target: &Path) -> Result<(), String> {
        if is_protected_root(target) {
            return Err("Refusing to delete protected root path.".to_string());
        }
        let target_buf = target.to_path_buf();
        tokio::task::spawn_blocking(move || {
            if target_buf.is_dir() {
                fs::remove_dir_all(&target_buf)
            } else {
                fs::remove_file(&target_buf)
            }
            .map_err(|e| format!("Delete failed: {e}"))
        })
        .await
        .map_err(|e| format!("Delete task failed: {e}"))?
    }

    /// Compress `target` into a temporary `.zip` for Telegram download.
    pub async fn zip_to_temp(&self, target: &Path) -> Result<TempArchive, String> {
        let name = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("archive");
        let zip_path = std::env::temp_dir().join(format!(
            "specter_{}_{}.zip",
            sanitize_filename(name),
            Local::now().format("%Y%m%d_%H%M%S_%3f")
        ));
        run_zip(target, &zip_path).await?;
        let size_bytes = fs::metadata(&zip_path)
            .map_err(|e| format!("Zip metadata error: {e}"))?
            .len();
        Ok(TempArchive {
            path: zip_path,
            size_bytes,
        })
    }

    /// Compress `target` into `<name>.zip` in the same directory.
    pub async fn compress_in_place(&self, target: &Path) -> Result<PathBuf, String> {
        if is_protected_root(target) {
            return Err("Cannot compress a protected root directly.".to_string());
        }
        let parent = target
            .parent()
            .ok_or_else(|| "Target has no parent directory.".to_string())?;
        let stem = target
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("archive");
        let zip_path = unique_dest_path(parent, &format!("{stem}.zip"));
        run_zip(target, &zip_path).await?;
        Ok(zip_path)
    }

    /// Extract `.zip`, `.tar.*`, or `.7z` archive into a sibling directory.
    pub async fn extract_archive(&self, archive: &Path) -> Result<PathBuf, String> {
        let parent = archive
            .parent()
            .ok_or_else(|| "Archive has no parent directory.".to_string())?;
        let fname = archive
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("extracted");
        let lower = fname.to_ascii_lowercase();
        let dest_name = archive_stem(fname);
        let dest_dir = unique_dest_path(parent, dest_name);
        tokio::fs::create_dir_all(&dest_dir)
            .await
            .map_err(|e| format!("Cannot create extract directory: {e}"))?;

        let mut cmd = if lower.ends_with(".zip") {
            let mut c = Command::new("unzip");
            c.arg("-oq").arg(archive).arg("-d").arg(&dest_dir);
            c
        } else if lower.ends_with(".7z") {
            let mut c = Command::new("7z");
            c.arg("x")
                .arg("-y")
                .arg(format!("-o{}", dest_dir.display()))
                .arg(archive);
            c
        } else if lower.ends_with(".tar")
            || lower.ends_with(".tar.gz")
            || lower.ends_with(".tgz")
            || lower.ends_with(".tar.xz")
            || lower.ends_with(".txz")
            || lower.ends_with(".tar.zst")
            || lower.ends_with(".tar.bz2")
        {
            let mut c = Command::new("tar");
            c.arg("-xf").arg(archive).arg("-C").arg(&dest_dir);
            c
        } else {
            let _ = tokio::fs::remove_dir(&dest_dir).await;
            return Err("Unsupported archive format.".to_string());
        };

        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true);

        let out = timeout(Duration::from_secs(60), cmd.output())
            .await
            .map_err(|_| "Archive extraction timed out.".to_string())?
            .map_err(|e| format!("Failed to run extractor: {e}"))?;

        if !out.status.success() {
            let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(if err.is_empty() {
                format!("Extractor failed with {}", out.status)
            } else {
                err
            });
        }

        Ok(dest_dir)
    }

    /// Recursively search inside `root` for filenames matching `query` (case-insensitive).
    pub async fn search_files(
        &self,
        root: &Path,
        query: &str,
        max_results: usize,
    ) -> Result<Vec<(u64, PathBuf, bool)>, String> {
        let needle = query.trim().to_ascii_lowercase();
        if needle.is_empty() {
            return Err("Search query cannot be empty.".to_string());
        }

        let root_buf = root.to_path_buf();
        let matches = tokio::task::spawn_blocking(move || {
            let mut out = Vec::new();
            walk_search(&root_buf, &needle, max_results, 0, &mut out);
            out
        })
        .await
        .map_err(|e| format!("Search task failed: {e}"))?;

        let mut st = self.state.lock().await;
        let mut results = Vec::with_capacity(matches.len());
        for (path, is_dir) in matches {
            let id = st.registry.register(&path);
            results.push((id, path, is_dir));
        }
        Ok(results)
    }
}

struct RawEntry {
    path: PathBuf,
    name: String,
    is_dir: bool,
    is_corrupted: bool,
    size_bytes: u64,
    modified_sys: Option<SystemTime>,
}

fn read_sorted_dir(
    dir: &Path,
    sort_by: SortBy,
    show_hidden: bool,
) -> Result<Vec<RawEntry>, String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("Cannot read '{}': {e}", dir.display()))?;

    let mut list = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let meta = fs::symlink_metadata(&path).ok();
        let is_dir = meta
            .as_ref()
            .map(|m| {
                if m.is_symlink() {
                    path.is_dir()
                } else {
                    m.is_dir()
                }
            })
            .unwrap_or(false);
        let size_bytes = meta.as_ref().map(|m| m.len()).unwrap_or(0);
        let modified_sys = meta.and_then(|m| m.modified().ok());
        let is_corrupted =
            !is_dir && size_bytes >= CORRUPT_FOOTER_LEN && is_file_corrupted_sync(&path);

        list.push(RawEntry {
            path,
            name,
            is_dir,
            is_corrupted,
            size_bytes,
            modified_sys,
        });
    }

    list.sort_by(|a, b| {
        b.is_dir.cmp(&a.is_dir).then_with(|| match sort_by {
            SortBy::Name => a
                .name
                .to_ascii_lowercase()
                .cmp(&b.name.to_ascii_lowercase()),
            SortBy::Size => b.size_bytes.cmp(&a.size_bytes).then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            }),
            SortBy::Modified => b.modified_sys.cmp(&a.modified_sys).then_with(|| {
                a.name
                    .to_ascii_lowercase()
                    .cmp(&b.name.to_ascii_lowercase())
            }),
        })
    });

    Ok(list)
}

fn build_path_details(path: &Path) -> Result<PathDetails, String> {
    let meta =
        fs::metadata(path).map_err(|e| format!("Cannot inspect '{}': {e}", path.display()))?;
    let is_dir = meta.is_dir();
    let size_bytes = meta.len();
    let mode_str = format_mode(meta.permissions().mode(), is_dir);
    let modified = meta.modified().ok().map(DateTime::<Local>::from);
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "/".to_string());

    let dir_children_count = if is_dir {
        fs::read_dir(path).ok().map(|rd| rd.count())
    } else {
        None
    };

    let lower = name.to_ascii_lowercase();
    let is_image = !is_dir
        && (lower.ends_with(".png")
            || lower.ends_with(".jpg")
            || lower.ends_with(".jpeg")
            || lower.ends_with(".webp"));
    let is_archive = !is_dir
        && (lower.ends_with(".zip")
            || lower.ends_with(".7z")
            || lower.ends_with(".tar")
            || lower.ends_with(".tar.gz")
            || lower.ends_with(".tgz")
            || lower.ends_with(".tar.xz")
            || lower.ends_with(".txz")
            || lower.ends_with(".tar.zst")
            || lower.ends_with(".tar.bz2"));

    let is_corrupted = !is_dir && size_bytes >= CORRUPT_FOOTER_LEN && is_file_corrupted_sync(path);
    let mime_type = if is_dir {
        "inode/directory".to_string()
    } else if is_corrupted {
        "application/x-specter-corrupted".to_string()
    } else {
        detect_mime(path)
    };

    Ok(PathDetails {
        id: 0,
        path: path.to_path_buf(),
        name,
        is_dir,
        size_bytes,
        dir_children_count,
        mode_str,
        modified,
        mime_type,
        is_image,
        is_archive,
        is_corrupted,
        is_protected: is_protected_root(path),
    })
}

fn detect_mime(path: &Path) -> String {
    if let Ok(out) = std::process::Command::new("file")
        .args(["-b", "--mime-type"])
        .arg(path)
        .output()
        && out.status.success()
    {
        let mime = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if !mime.is_empty() {
            return mime;
        }
    }
    "application/octet-stream".to_string()
}

fn read_preview_text(path: &Path) -> Result<(u64, String), String> {
    use std::io::Read;
    let file = fs::File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
    let total_bytes = file.metadata().map(|m| m.len()).unwrap_or(0);
    let mut buf = Vec::new();
    file.take(65_536)
        .read_to_end(&mut buf)
        .map_err(|e| format!("Read error: {e}"))?;

    if buf.contains(&0) {
        return Err("Binary file cannot be previewed as text (use Download instead).".to_string());
    }

    Ok((total_bytes, String::from_utf8_lossy(&buf).into_owned()))
}

fn walk_search(
    dir: &Path,
    needle: &str,
    max_results: usize,
    depth: usize,
    out: &mut Vec<(PathBuf, bool)>,
) {
    if out.len() >= max_results || depth > 8 {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        if out.len() >= max_results {
            return;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name == ".git" || name == "target" || name == "node_modules" {
            continue;
        }
        let path = entry.path();
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if name.to_ascii_lowercase().contains(needle) {
            out.push((path.clone(), is_dir));
        }
        if is_dir {
            walk_search(&path, needle, max_results, depth + 1, out);
        }
    }
}

async fn run_zip(target: &Path, zip_path: &Path) -> Result<(), String> {
    let parent = target
        .parent()
        .ok_or_else(|| "Target has no parent directory.".to_string())?;
    let name = target
        .file_name()
        .ok_or_else(|| "Target has no filename.".to_string())?;

    let mut cmd = Command::new("zip");
    cmd.current_dir(parent)
        .arg("-rq")
        .arg(zip_path)
        .arg(name)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let out = timeout(Duration::from_secs(60), cmd.output())
        .await
        .map_err(|_| "Zip compression timed out.".to_string())?
        .map_err(|e| format!("Failed to run zip: {e}"))?;

    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        let _ = fs::remove_file(zip_path);
        return Err(if err.is_empty() {
            format!("zip exited with {}", out.status)
        } else {
            err
        });
    }
    Ok(())
}

fn copy_recursive(src: &Path, dst: &Path) -> Result<(), String> {
    if src.is_dir() {
        fs::create_dir_all(dst).map_err(|e| format!("Failed creating '{}': {e}", dst.display()))?;
        for entry in
            fs::read_dir(src).map_err(|e| format!("Failed reading '{}': {e}", src.display()))?
        {
            let entry = entry.map_err(|e| format!("Dir entry error: {e}"))?;
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
    } else {
        fs::copy(src, dst).map_err(|e| format!("Failed copying '{}': {e}", src.display()))?;
    }
    Ok(())
}

pub fn validate_single_name(name: &str) -> Result<&str, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Name cannot be empty.".to_string());
    }
    if trimmed == "." || trimmed == ".." || trimmed.contains('/') || trimmed.contains('\0') {
        return Err("Name must be a single valid filename without '/'.".to_string());
    }
    Ok(trimmed)
}

pub fn sanitize_filename(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| {
            if c == '/' || c == '\0' || c.is_control() {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim();
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "upload.bin".to_string()
    } else {
        trimmed.to_string()
    }
}

pub fn unique_dest_path(dir: &Path, filename: &str) -> PathBuf {
    let clean = sanitize_filename(filename);
    let candidate = dir.join(&clean);
    if !candidate.exists() {
        return candidate;
    }

    let p = Path::new(&clean);
    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or(&clean);
    let ext = p.extension().and_then(|e| e.to_str());

    for idx in 1..=999 {
        let next_name = match ext {
            Some(ext) => format!("{stem}_{idx}.{ext}"),
            None => format!("{stem}_{idx}"),
        };
        let cand = dir.join(next_name);
        if !cand.exists() {
            return cand;
        }
    }
    dir.join(format!("{}_{clean}", Local::now().format("%H%M%S")))
}

pub fn is_protected_root(path: &Path) -> bool {
    matches!(
        path.to_str(),
        Some("/" | "/home" | "/home/neo" | "/media" | "/media/Data" | "/etc" | "/usr" | "/boot")
    )
}

fn archive_stem(name: &str) -> &str {
    for suffix in [
        ".tar.gz", ".tar.xz", ".tar.zst", ".tar.bz2", ".tgz", ".txz", ".zip", ".7z", ".tar",
    ] {
        if let Some(stripped) = name.strip_suffix(suffix)
            && !stripped.is_empty()
        {
            return stripped;
        }
    }
    "extracted"
}

fn is_file_corrupted_sync(path: &Path) -> bool {
    read_corrupt_footer(path).is_ok_and(|opt| opt.is_some())
}

fn read_corrupt_footer(path: &Path) -> Result<Option<([u8; 16], u64)>, String> {
    use std::io::{Read, Seek, SeekFrom};
    let mut file = fs::File::open(path).map_err(|e| format!("Cannot open file: {e}"))?;
    let file_len = file
        .metadata()
        .map_err(|e| format!("Metadata error: {e}"))?
        .len();
    if file_len < CORRUPT_FOOTER_LEN {
        return Ok(None);
    }

    file.seek(SeekFrom::End(-(CORRUPT_FOOTER_LEN as i64)))
        .map_err(|e| format!("Seek error: {e}"))?;
    let mut footer = [0_u8; CORRUPT_FOOTER_LEN as usize];
    file.read_exact(&mut footer)
        .map_err(|e| format!("Read footer error: {e}"))?;

    if &footer[24..32] != CORRUPT_MAGIC {
        return Ok(None);
    }

    let orig_len = u64::from_le_bytes(footer[16..24].try_into().unwrap());
    if orig_len.saturating_add(CORRUPT_FOOTER_LEN) != file_len {
        return Ok(None);
    }

    let key: [u8; 16] = footer[0..16].try_into().unwrap();
    Ok(Some((key, orig_len)))
}

fn generate_scramble_key() -> [u8; 16] {
    use std::io::Read;
    let mut key = [0_u8; 16];
    if let Ok(mut urandom) = fs::File::open("/dev/urandom")
        && urandom.read_exact(&mut key).is_ok()
        && key.iter().any(|&b| b != 0)
    {
        return key;
    }
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0x9E37_79B9_7F4A_7C15);
    key.copy_from_slice(&nanos.to_le_bytes());
    key
}

fn xor_file_range_in_place(file: &mut fs::File, len: u64, key: &[u8; 16]) -> Result<(), String> {
    use std::io::{Read, Seek, SeekFrom, Write};
    const CHUNK: usize = 65_536;
    let mut buf = vec![0_u8; CHUNK];
    let mut offset = 0_u64;

    while offset < len {
        let to_read = ((len - offset) as usize).min(CHUNK);
        file.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("Seek error: {e}"))?;
        file.read_exact(&mut buf[..to_read])
            .map_err(|e| format!("Read error: {e}"))?;

        for (idx, byte) in buf[..to_read].iter_mut().enumerate() {
            let pos = offset + idx as u64;
            let mask = key[(pos as usize) % 16] ^ ((pos >> 4) as u8);
            *byte ^= mask;
        }

        file.seek(SeekFrom::Start(offset))
            .map_err(|e| format!("Seek write error: {e}"))?;
        file.write_all(&buf[..to_read])
            .map_err(|e| format!("Write error: {e}"))?;
        offset += to_read as u64;
    }
    Ok(())
}

fn finalize_and_restore_modified(
    file: &mut fs::File,
    orig_modified: SystemTime,
) -> Result<(), String> {
    use std::io::Write;
    file.flush().map_err(|e| format!("Flush error: {e}"))?;
    file.sync_all().map_err(|e| format!("Sync error: {e}"))?;
    file.set_modified(orig_modified)
        .map_err(|e| format!("Restore modified time error: {e}"))?;
    file.sync_all().map_err(|e| format!("Sync error: {e}"))?;
    Ok(())
}

fn corrupt_file_sync(path: &Path) -> Result<(), String> {
    use std::io::{Seek, SeekFrom, Write};
    let meta = fs::metadata(path).map_err(|e| format!("Cannot access file: {e}"))?;
    if meta.is_dir() {
        return Err("Only files can be corrupted.".to_string());
    }
    if read_corrupt_footer(path)?.is_some() {
        return Err("File is already corrupted.".to_string());
    }

    let orig_len = meta.len();
    let orig_modified = meta
        .modified()
        .map_err(|e| format!("Cannot read modified time: {e}"))?;
    let key = generate_scramble_key();
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("Cannot open file for writing: {e}"))?;

    xor_file_range_in_place(&mut file, orig_len, &key)?;

    file.seek(SeekFrom::Start(orig_len))
        .map_err(|e| format!("Seek footer error: {e}"))?;
    file.write_all(&key)
        .map_err(|e| format!("Write key error: {e}"))?;
    file.write_all(&orig_len.to_le_bytes())
        .map_err(|e| format!("Write length error: {e}"))?;
    file.write_all(CORRUPT_MAGIC)
        .map_err(|e| format!("Write magic error: {e}"))?;
    finalize_and_restore_modified(&mut file, orig_modified)?;
    Ok(())
}

fn uncorrupt_file_sync(path: &Path) -> Result<(), String> {
    let Some((key, orig_len)) = read_corrupt_footer(path)? else {
        return Err("File is not Specter-corrupted.".to_string());
    };

    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .map_err(|e| format!("Cannot open file for writing: {e}"))?;
    let orig_modified = file
        .metadata()
        .map_err(|e| format!("Cannot read modified time: {e}"))?
        .modified()
        .map_err(|e| format!("Cannot read modified time: {e}"))?;

    xor_file_range_in_place(&mut file, orig_len, &key)?;
    file.set_len(orig_len)
        .map_err(|e| format!("Truncate error: {e}"))?;
    finalize_and_restore_modified(&mut file, orig_modified)?;
    Ok(())
}

fn format_mode(mode: u32, is_dir: bool) -> String {
    let kind = if is_dir { 'd' } else { '-' };
    let bits = [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ];
    let mut s = String::with_capacity(10);
    s.push(kind);
    for (mask, ch) in bits {
        s.push(if mode & mask != 0 { ch } else { '-' });
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_registry_returns_stable_compact_ids() {
        let mut reg = PathRegistry::default();
        let p1 = Path::new("/media/Data/Specter/Bot/src/main.rs");
        let id1 = reg.register(p1);
        assert_eq!(reg.register(p1), id1);
        assert_eq!(reg.resolve(id1).as_deref(), Some(p1));
    }

    #[test]
    fn protects_critical_roots() {
        assert!(is_protected_root(Path::new("/")));
        assert!(is_protected_root(Path::new("/home/neo")));
        assert!(is_protected_root(Path::new("/media/Data")));
        assert!(!is_protected_root(Path::new(
            "/home/neo/Downloads/test.txt"
        )));
    }

    #[test]
    fn validates_single_names_and_sanitizes() {
        assert!(validate_single_name("notes.txt").is_ok());
        assert!(validate_single_name("../evil").is_err());
        assert!(validate_single_name("a/b").is_err());
        assert_eq!(sanitize_filename("a/b"), "a_b");
    }

    #[tokio::test]
    async fn lists_sorts_copies_zips_extracts_and_deletes_in_temp() {
        let base = std::env::temp_dir().join(format!("specter_fm_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let fm = FileManager::new(base.clone());
        let sub = fm.create_dir(&base, "alpha").await.unwrap();
        let file = fm
            .create_file(&sub, "hello.txt", "hello world\n")
            .await
            .unwrap();

        let listing = fm.list_current().await.unwrap();
        assert_eq!(listing.items.len(), 1);
        assert!(listing.items[0].is_dir);

        let preview = fm.read_text_preview(&file, 0).await.unwrap();
        assert_eq!(preview.content, "hello world\n");

        let zip_in_place = fm.compress_in_place(&sub).await.unwrap();
        assert!(zip_in_place.exists());

        let extracted = fm.extract_archive(&zip_in_place).await.unwrap();
        assert!(extracted.join("alpha/hello.txt").exists());

        fm.set_clipboard(Some(ClipboardOp::Copy(file.clone())))
            .await;
        let pasted = fm.paste_clipboard(&base).await.unwrap();
        assert!(pasted.exists());

        let hits = fm.search_files(&base, "hello", 10).await.unwrap();
        assert!(!hits.is_empty());

        fm.delete_path(&sub).await.unwrap();
        assert!(!sub.exists());

        let _ = fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn corrupt_and_uncorrupt_restores_exact_bytes_including_empty_files() {
        let base =
            std::env::temp_dir().join(format!("specter_corrupt_test_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();

        let fm = FileManager::new(base.clone());
        let png_like = base.join("image.png");
        let original = b"\x89PNG\r\n\x1a\nFAKE_PNG_DATA_1234567890_PAYLOAD".to_vec();
        fs::write(&png_like, &original).unwrap();
        let past_mtime = SystemTime::UNIX_EPOCH + Duration::new(1_700_000_000, 123_456_789);
        fs::File::options()
            .write(true)
            .open(&png_like)
            .unwrap()
            .set_modified(past_mtime)
            .unwrap();
        let expected_mtime = fs::metadata(&png_like).unwrap().modified().unwrap();

        fm.corrupt_file(&png_like).await.unwrap();
        assert_eq!(
            fs::metadata(&png_like).unwrap().modified().unwrap(),
            expected_mtime
        );
        let scrambled = fs::read(&png_like).unwrap();
        assert_ne!(scrambled, original);
        assert!(!scrambled.starts_with(b"\x89PNG"));
        let details = fm.inspect_path(&png_like).await.unwrap();
        assert!(details.is_corrupted);
        assert!(fm.corrupt_file(&png_like).await.is_err());

        fm.uncorrupt_file(&png_like).await.unwrap();
        assert_eq!(
            fs::metadata(&png_like).unwrap().modified().unwrap(),
            expected_mtime
        );
        assert_eq!(fs::read(&png_like).unwrap(), original);
        assert!(!fm.inspect_path(&png_like).await.unwrap().is_corrupted);

        let empty = base.join("empty.bin");
        fs::write(&empty, b"").unwrap();
        fs::File::options()
            .write(true)
            .open(&empty)
            .unwrap()
            .set_modified(past_mtime)
            .unwrap();
        let empty_mtime = fs::metadata(&empty).unwrap().modified().unwrap();
        fm.corrupt_file(&empty).await.unwrap();
        assert_eq!(
            fs::metadata(&empty).unwrap().modified().unwrap(),
            empty_mtime
        );
        assert!(fm.inspect_path(&empty).await.unwrap().is_corrupted);
        fm.uncorrupt_file(&empty).await.unwrap();
        assert_eq!(
            fs::metadata(&empty).unwrap().modified().unwrap(),
            empty_mtime
        );
        assert_eq!(fs::read(&empty).unwrap(), b"");

        let _ = fs::remove_dir_all(&base);
    }
}
