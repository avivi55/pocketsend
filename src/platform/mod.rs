/*
 * This program is free software. It comes without any warranty, to
 * the extent permitted by applicable law. You can redistribute it
 * and/or modify it under the terms of the Do What The Fuck You Want
 * To Public License, Version 2, as published by Sam Hocevar. See
 * http://www.wtfpl.net/ for more details.
 */

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

#[cfg(all(target_os = "linux", target_arch = "arm"))]
pub mod inkview;

#[cfg(not(all(target_os = "linux", target_arch = "arm")))]
pub mod mock;

/// Minimum interval between progress redraws on e-ink screens.
pub const PROGRESS_MIN_INTERVAL: Duration = Duration::from_millis(500);
/// Minimum percentage delta between progress redraws on e-ink screens.
pub const PROGRESS_MIN_DELTA_PCT: u8 = 5;

/// Pure-Rust e-ink refresh discipliner shared across platforms and unit-tested on host.
///
/// Throttles progress updates to at most once every 500 ms or 5% progress delta (or on
/// completion at 100%), and suppresses all drawing while in the background.
#[derive(Debug, Default)]
pub struct RefreshThrottler {
    last_draw: Option<Instant>,
    last_percent: u8,
    in_background: bool,
}

impl RefreshThrottler {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_background(&self) -> bool {
        self.in_background
    }

    /// Marks the app as entering background (pauses screen redraws).
    pub fn set_background(&mut self, bg: bool) {
        self.in_background = bg;
    }

    /// Call when returning to foreground (`EVT_FOREGROUND` / `EVT_SHOW`).
    /// Clears background state and returns `true` to trigger a full repaint.
    pub fn on_foreground(&mut self) -> bool {
        self.in_background = false;
        self.last_draw = None;
        true
    }

    /// Resets progress tracking when entering a new transfer or returning to Idle.
    pub fn reset_progress(&mut self) {
        self.last_draw = None;
        self.last_percent = 0;
    }

    /// Returns `true` if the screen should redraw for the given progress percentage at `now`.
    pub fn should_draw_progress(&mut self, now: Instant, percent: u8) -> bool {
        if self.in_background {
            return false;
        }
        let clamped = percent.min(100);
        let should = match self.last_draw {
            None => true,
            Some(prev) => {
                now.saturating_duration_since(prev) >= PROGRESS_MIN_INTERVAL
                    || clamped.abs_diff(self.last_percent) >= PROGRESS_MIN_DELTA_PCT
                    || (clamped == 100 && self.last_percent < 100)
            }
        };
        if should {
            self.last_draw = Some(now);
            self.last_percent = clamped;
        }
        should
    }

    /// Returns `true` if a full state-change redraw is permitted right now.
    pub fn can_draw_state_change(&mut self, now: Instant) -> bool {
        if self.in_background {
            return false;
        }
        self.last_draw = Some(now);
        true
    }
}

/// Computes integer percentage (0..=100) safely without floating point or division by zero.
pub fn progress_percent(received: u64, total: u64) -> u8 {
    if total == 0 {
        return 0;
    }
    let pct = received.saturating_mul(100) / total;
    pct.min(100) as u8
}

/// Formats byte sizes concisely for e-ink UI and CLI display.
pub fn format_bytes(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * 1024 * 1024;
    if bytes >= GIB {
        let whole = bytes / GIB;
        let tenths = (bytes % GIB) * 10 / GIB;
        format!("{whole}.{tenths} GB")
    } else if bytes >= MIB {
        let whole = bytes / MIB;
        let tenths = (bytes % MIB) * 10 / MIB;
        format!("{whole}.{tenths} MB")
    } else if bytes >= KIB {
        let whole = bytes / KIB;
        format!("{whole} KB")
    } else {
        format!("{bytes} B")
    }
}

/// Returns `true` if `mounts` (in `/proc/mounts` format) contains an exact mount point `target`.
pub fn proc_mounts_contains_target(mounts: &str, target: &str) -> bool {
    mounts.lines().any(|line| {
        line.split_ascii_whitespace()
            .nth(1)
            .is_some_and(|mount_point| {
                let decoded = mount_point.replace("\\040", " ");
                decoded == target
            })
    })
}

/// Returns `true` if `path` is an existing directory and appears as a mount point in
/// `/proc/mounts`. If `/proc/mounts` cannot be read, falls back to `path.is_dir()`.
pub fn is_mounted_dir(path: &Path) -> bool {
    if !path.is_dir() {
        return false;
    }
    let Some(target) = path.to_str() else {
        return true;
    };
    match fs::read_to_string("/proc/mounts") {
        Ok(contents) => proc_mounts_contains_target(&contents, target),
        Err(_) => true,
    }
}

/// Returns `true` if `path` has a book, document, or comic extension supported by PocketBook.
pub fn is_book_file(path: &Path) -> bool {
    let Some(file_name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    let lower_name = file_name.to_ascii_lowercase();
    if lower_name.ends_with(".fb2.zip") && lower_name.len() > ".fb2.zip".len() {
        return true;
    }

    let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "epub"
            | "pdf"
            | "fb2"
            | "djvu"
            | "mobi"
            | "azw"
            | "azw3"
            | "prc"
            | "txt"
            | "rtf"
            | "doc"
            | "docx"
            | "chm"
            | "htm"
            | "html"
            | "cbr"
            | "cbz"
            | "acsm"
    )
}

/// Pure-Rust directory browser confined strictly inside one or more allowed storage roots
/// (e.g. `/mnt/ext2` SD Card and `/mnt/ext1` Internal storage).
///
/// Skips hidden directories (starting with `.`) and symlinks whose canonical target escapes
/// all allowed roots, and paginates entries cleanly for e-ink screens.
#[derive(Debug)]
pub struct FolderBrowser {
    roots: Vec<PathBuf>,
    current: Option<PathBuf>,
    entries: Vec<PathBuf>,
    page: usize,
    page_size: usize,
}

impl FolderBrowser {
    pub fn open(root: PathBuf, initial: &Path, page_size: usize) -> Self {
        Self::open_roots(vec![root], initial, page_size)
    }

    pub fn open_roots(roots: Vec<PathBuf>, initial: &Path, page_size: usize) -> Self {
        let mut canon_roots = Vec::new();
        for r in &roots {
            if let Ok(canon) = fs::canonicalize(r) {
                if canon.is_dir() && !canon_roots.contains(&canon) {
                    canon_roots.push(canon);
                }
            }
        }
        if canon_roots.is_empty() {
            for r in roots {
                if !canon_roots.contains(&r) {
                    canon_roots.push(r);
                }
            }
        }

        let current = match fs::canonicalize(initial) {
            Ok(cand)
                if cand.is_dir() && canon_roots.iter().any(|r| cand.starts_with(r)) =>
            {
                Some(cand)
            }
            _ => canon_roots.first().cloned(),
        };

        let mut browser = Self {
            roots: canon_roots,
            current,
            entries: Vec::new(),
            page: 0,
            page_size: page_size.max(1),
        };
        browser.refresh();
        browser
    }

    pub fn current_dir(&self) -> Option<&Path> {
        self.current.as_deref()
    }

    pub fn roots(&self) -> &[PathBuf] {
        &self.roots
    }

    pub fn is_at_root_boundary(&self) -> bool {
        match &self.current {
            Some(cur) => self.roots.iter().any(|r| r == cur),
            None => false,
        }
    }

    pub fn can_go_up(&self) -> bool {
        let Some(cur) = &self.current else {
            return false;
        };
        if self.roots.iter().any(|r| r == cur) {
            return self.roots.len() > 1;
        }
        self.containing_root(cur).is_some()
    }

    pub fn go_up(&mut self) -> bool {
        let Some(cur) = self.current.clone() else {
            return false;
        };
        if self.roots.iter().any(|r| r == &cur) {
            if self.roots.len() > 1 {
                self.current = None;
                self.page = 0;
                self.refresh();
                return true;
            }
            return false;
        }
        let Some(root) = self.containing_root(&cur).cloned() else {
            return false;
        };
        let Some(parent) = cur.parent() else {
            return false;
        };
        if !parent.starts_with(&root) {
            return false;
        }
        self.current = Some(parent.to_path_buf());
        self.page = 0;
        self.refresh();
        true
    }

    pub fn enter(&mut self, dir: &Path) -> bool {
        let Ok(canon) = fs::canonicalize(dir) else {
            return false;
        };
        if !canon.is_dir() || !self.roots.iter().any(|r| canon.starts_with(r)) {
            return false;
        }
        self.current = Some(canon);
        self.page = 0;
        self.refresh();
        true
    }

    fn containing_root(&self, path: &Path) -> Option<&PathBuf> {
        self.roots.iter().find(|r| path.starts_with(r))
    }

    pub fn refresh(&mut self) {
        let Some(cur) = self.current.clone() else {
            self.entries = self.roots.clone();
            let max_page = self.total_pages().saturating_sub(1);
            if self.page > max_page {
                self.page = max_page;
            }
            return;
        };

        let allowed_root = self.containing_root(&cur).cloned();
        let mut dirs = Vec::new();
        if let (Some(root), Ok(read_dir)) = (allowed_root, fs::read_dir(&cur)) {
            for entry in read_dir.flatten() {
                let name = entry.file_name();
                let Some(name_str) = name.to_str() else {
                    continue;
                };
                if name_str.starts_with('.') {
                    continue;
                }
                let path = entry.path();
                let Ok(meta) = fs::symlink_metadata(&path) else {
                    continue;
                };
                if meta.file_type().is_symlink() {
                    if let Ok(target) = fs::canonicalize(&path) {
                        if target.is_dir() && target.starts_with(&root) {
                            dirs.push(target);
                        }
                    }
                    continue;
                }
                if meta.is_dir() {
                    if let Ok(canon) = fs::canonicalize(&path) {
                        if canon.starts_with(&root) {
                            dirs.push(canon);
                        }
                    }
                }
            }
        }
        dirs.sort_by_key(|p| {
            p.file_name()
                .map(|n| n.to_string_lossy().to_ascii_lowercase())
                .unwrap_or_default()
        });
        self.entries = dirs;
        let max_page = self.total_pages().saturating_sub(1);
        if self.page > max_page {
            self.page = max_page;
        }
    }

    pub fn page(&self) -> usize {
        self.page
    }

    pub fn total_pages(&self) -> usize {
        if self.entries.is_empty() {
            1
        } else {
            self.entries.len().div_ceil(self.page_size)
        }
    }

    pub fn page_entries(&self) -> &[PathBuf] {
        let start = self.page.saturating_mul(self.page_size);
        let end = (start + self.page_size).min(self.entries.len());
        if start >= self.entries.len() {
            &[]
        } else {
            &self.entries[start..end]
        }
    }

    pub fn prev_page(&mut self) -> bool {
        if self.page == 0 {
            return false;
        }
        self.page -= 1;
        true
    }

    pub fn next_page(&mut self) -> bool {
        if self.page + 1 >= self.total_pages() {
            return false;
        }
        self.page += 1;
        true
    }
}

/// Dispatches to the InkView UI on ARM Linux or the CLI mock harness on host platforms.
pub fn run(config_dir: PathBuf) {
    #[cfg(all(target_os = "linux", target_arch = "arm"))]
    {
        inkview::run(config_dir);
    }
    #[cfg(not(all(target_os = "linux", target_arch = "arm")))]
    {
        mock::run(config_dir);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttler_respects_interval_delta_and_background() {
        let mut t = RefreshThrottler::new();
        let t0 = Instant::now();

        assert!(t.should_draw_progress(t0, 0));
        // Too soon and < 5% delta.
        assert!(!t.should_draw_progress(t0 + Duration::from_millis(100), 2));
        assert!(!t.should_draw_progress(t0 + Duration::from_millis(499), 4));
        // Delta >= 5% triggers redraw immediately.
        assert!(t.should_draw_progress(t0 + Duration::from_millis(150), 5));
        // Elapsed >= 500ms triggers redraw even with 1% delta.
        assert!(t.should_draw_progress(t0 + Duration::from_millis(650), 6));
        // 100% completion always redraws.
        assert!(t.should_draw_progress(t0 + Duration::from_millis(700), 100));
        // Duplicate 100% within 500ms is suppressed.
        assert!(!t.should_draw_progress(t0 + Duration::from_millis(800), 100));

        // Background suppresses everything until foreground.
        t.set_background(true);
        assert!(!t.can_draw_state_change(t0 + Duration::from_secs(10)));
        assert!(!t.should_draw_progress(t0 + Duration::from_secs(10), 50));
        assert!(t.on_foreground());
        assert!(t.can_draw_state_change(t0 + Duration::from_secs(11)));
    }

    #[test]
    fn progress_percent_and_format_bytes_handle_bounds() {
        assert_eq!(progress_percent(0, 0), 0);
        assert_eq!(progress_percent(50, 100), 50);
        assert_eq!(progress_percent(150, 100), 100);
        assert_eq!(format_bytes(512), "512 B");
        assert_eq!(format_bytes(2048), "2 KB");
        assert_eq!(format_bytes(3 * 1024 * 1024 + 512 * 1024), "3.5 MB");
    }

    #[test]
    fn folder_browser_confines_to_root_filters_hidden_and_paginates() {
        let root_tmp = tempfile::TempDir::new().expect("root");
        let outside_tmp = tempfile::TempDir::new().expect("outside");

        fs::create_dir(root_tmp.path().join(".hidden")).expect("hidden");
        fs::create_dir(root_tmp.path().join("Beta")).expect("beta");
        fs::create_dir(root_tmp.path().join("alpha")).expect("alpha");
        fs::create_dir(root_tmp.path().join("gamma")).expect("gamma");
        fs::create_dir_all(root_tmp.path().join("alpha/sub")).expect("sub");

        #[cfg(unix)]
        std::os::unix::fs::symlink(outside_tmp.path(), root_tmp.path().join("escape"))
            .expect("symlink");

        // Initial path outside root falls back to root.
        let mut browser = FolderBrowser::open(root_tmp.path().to_path_buf(), outside_tmp.path(), 2);
        assert_eq!(
            browser.current_dir(),
            Some(fs::canonicalize(root_tmp.path()).unwrap().as_path())
        );
        assert!(!browser.can_go_up());
        assert!(!browser.go_up());

        // Hidden dir and escaping symlink excluded; case-insensitive sort applied.
        assert_eq!(browser.total_pages(), 2);
        let p0: Vec<_> = browser
            .page_entries()
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(p0, vec!["alpha", "Beta"]);

        assert!(browser.next_page());
        let p1: Vec<_> = browser
            .page_entries()
            .iter()
            .map(|p| p.file_name().unwrap().to_str().unwrap().to_string())
            .collect();
        assert_eq!(p1, vec!["gamma"]);
        assert!(!browser.next_page());
        assert!(browser.prev_page());

        // Reject entering directory outside root.
        assert!(!browser.enter(outside_tmp.path()));

        // Enter nested directory and go back up.
        let alpha = root_tmp.path().join("alpha");
        assert!(browser.enter(&alpha));
        assert!(browser.can_go_up());
        assert_eq!(browser.page_entries().len(), 1);
        assert!(browser.go_up());
        assert!(!browser.can_go_up());
    }

    #[test]
    fn folder_browser_multi_root_switches_between_ext2_and_ext1() {
        let ext2 = tempfile::TempDir::new().expect("ext2");
        let ext1 = tempfile::TempDir::new().expect("ext1");
        let outside = tempfile::TempDir::new().expect("outside");

        fs::create_dir(ext2.path().join("Books")).expect("books");
        fs::create_dir(ext1.path().join("LocalSend")).expect("localsend");

        let mut browser = FolderBrowser::open_roots(
            vec![ext2.path().to_path_buf(), ext1.path().to_path_buf()],
            ext2.path(),
            6,
        );
        let ext2_canon = fs::canonicalize(ext2.path()).unwrap();
        let ext1_canon = fs::canonicalize(ext1.path()).unwrap();

        assert_eq!(browser.current_dir(), Some(ext2_canon.as_path()));
        assert!(browser.is_at_root_boundary());
        assert!(browser.can_go_up());

        // Stepping up from a root with multiple roots enters the storage selector.
        assert!(browser.go_up());
        assert_eq!(browser.current_dir(), None);
        assert!(!browser.can_go_up());
        assert_eq!(browser.page_entries(), &[ext2_canon.clone(), ext1_canon.clone()]);

        // Reject entering anything outside both roots.
        assert!(!browser.enter(outside.path()));

        // Enter ext1.
        assert!(browser.enter(&ext1_canon));
        assert_eq!(browser.current_dir(), Some(ext1_canon.as_path()));
        assert!(browser.is_at_root_boundary());
    }

    #[test]
    fn is_book_file_matches_pocketbook_formats() {
        for book in [
            "novel.epub",
            "PAPER.PDF",
            "/mnt/ext2/Books/book.fb2",
            "/mnt/ext2/Books/archive.FB2.ZIP",
            "scan.djvu",
            "kindle.mobi",
            "kindle.azw",
            "kindle.azw3",
            "old.prc",
            "notes.txt",
            "essay.rtf",
            "legacy.doc",
            "modern.docx",
            "manual.chm",
            "page.htm",
            "page.html",
            "comic.cbr",
            "manga.CBZ",
            "drm.acsm",
        ] {
            assert!(is_book_file(Path::new(book)), "expected book: {book}");
        }

        for non_book in [
            "photo.png",
            "cover.jpg",
            "archive.zip",
            "config.json",
            "novel.epub.part",
            ".epub",
            ".fb2.zip",
            "README",
            "",
        ] {
            assert!(
                !is_book_file(Path::new(non_book)),
                "expected non-book: {non_book}"
            );
        }
    }

    #[test]
    fn proc_mounts_detects_mounted_sd_card() {
        let with_sd = "\
/dev/mmcblk0p7 / ext4 ro,relatime 0 0
/dev/mmcblk0p1 /mnt/ext1 vfat rw,relatime 0 0
/dev/mmcblk1p1 /mnt/ext2 vfat rw,relatime 0 0
/dev/mmcblk2p1 /mnt/ext20 vfat rw,relatime 0 0
";
        assert!(proc_mounts_contains_target(with_sd, "/mnt/ext2"));
        assert!(proc_mounts_contains_target(with_sd, "/mnt/ext1"));

        let without_sd = "\
/dev/mmcblk0p7 / ext4 ro,relatime 0 0
/dev/mmcblk0p1 /mnt/ext1 vfat rw,relatime 0 0
/dev/mmcblk2p1 /mnt/ext20 vfat rw,relatime 0 0
";
        assert!(!proc_mounts_contains_target(without_sd, "/mnt/ext2"));
        assert!(proc_mounts_contains_target(without_sd, "/mnt/ext1"));
        assert!(!proc_mounts_contains_target(without_sd, "/mnt/ext"));
        assert!(!proc_mounts_contains_target("", "/mnt/ext2"));
    }
}
