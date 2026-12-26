/*
 * This program is free software. It comes without any warranty, to
 * the extent permitted by applicable law. You can redistribute it
 * and/or modify it under the terms of the Do What The Fuck You Want
 * To Public License, Version 2, as published by Sam Hocevar. See
 * http://www.wtfpl.net/ for more details.
 */

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use sha2::{Digest, Sha256};
use thiserror::Error;

/// Maximum chunk size written per syscall while streaming uploads (16 KiB).
pub const WRITE_CHUNK_SIZE: usize = 16 * 1024;
const MAX_FILENAME_BYTES: usize = 200;
const MAX_COLLISION_INDEX: u32 = 10_000;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("invalid filename")]
    InvalidFilename,
    #[error("path traversal detected in filename")]
    PathTraversal,
    #[error("resolved path escapes save directory")]
    PathEscape,
    #[error("symlink detected at target path")]
    SymlinkDetected,
    #[error("SHA-256 mismatch: expected {expected}, actual {actual}")]
    Sha256Mismatch { expected: String, actual: String },
    #[error("too many filename collisions in save directory")]
    CollisionLimitExceeded,
    #[error("storage I/O error: {0}")]
    Io(#[from] io::Error),
}

/// Sanitizes an untrusted filename from a LocalSend peer.
///
/// Rejects null bytes, control characters, path traversal (`..`) segments, and empty names.
/// Strips leading slashes/directory prefixes, replaces FAT32-illegal characters with `_`,
/// trims leading dots (to prevent hidden `.part` collisions) and trailing spaces/dots,
/// and caps the UTF-8 byte length while preserving any extension.
pub fn sanitize_filename(raw: &str) -> Result<String, StorageError> {
    if raw.is_empty() {
        return Err(StorageError::InvalidFilename);
    }

    if raw.contains('\0') || raw.chars().any(|c| c.is_control()) {
        return Err(StorageError::InvalidFilename);
    }

    let mut last_segment: Option<&str> = None;
    for seg in raw.split(['/', '\\']) {
        if seg == ".." {
            return Err(StorageError::PathTraversal);
        }
        if !seg.is_empty() {
            last_segment = Some(seg);
        }
    }

    let basename = last_segment.ok_or(StorageError::InvalidFilename)?;
    if basename == "." || basename == ".." {
        return Err(StorageError::PathTraversal);
    }

    let cleaned: String = basename
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '|' | '?' | '*' => '_',
            other => other,
        })
        .collect();

    let trimmed = cleaned.trim_start_matches('.').trim_end_matches([' ', '.']);
    if trimmed.is_empty() {
        return Err(StorageError::InvalidFilename);
    }

    Ok(truncate_preserving_ext(trimmed, MAX_FILENAME_BYTES))
}

fn truncate_preserving_ext(name: &str, max_bytes: usize) -> String {
    if name.len() <= max_bytes {
        return name.to_string();
    }

    let (stem, ext) = split_stem_ext(name);
    if !ext.is_empty() && ext.len() + 1 < max_bytes {
        let max_stem = max_bytes - ext.len() - 1;
        let truncated_stem = truncate_utf8(stem, max_stem);
        if !truncated_stem.is_empty() {
            return format!("{truncated_stem}.{ext}");
        }
    }
    truncate_utf8(name, max_bytes).to_string()
}

fn truncate_utf8(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

fn split_stem_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(idx) if idx > 0 && idx + 1 < name.len() => (&name[..idx], &name[idx + 1..]),
        _ => (name, ""),
    }
}

/// Creates `save_dir` if missing, ensures it is not a symlink pointing to a non-directory,
/// and returns its canonical path.
pub fn ensure_save_dir(save_dir: &Path) -> Result<PathBuf, StorageError> {
    fs::create_dir_all(save_dir)?;
    let canon = fs::canonicalize(save_dir)?;
    let meta = fs::metadata(&canon)?;
    if !meta.is_dir() {
        return Err(StorageError::Io(io::Error::new(
            io::ErrorKind::NotADirectory,
            "save path is not a directory",
        )));
    }
    Ok(canon)
}

fn ensure_contained_no_symlink(canonical_dir: &Path, candidate: &Path) -> Result<(), StorageError> {
    if candidate.parent() != Some(canonical_dir) {
        return Err(StorageError::PathEscape);
    }
    match fs::symlink_metadata(candidate) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(StorageError::SymlinkDetected);
            }
            Ok(())
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(StorageError::Io(e)),
    }
}

/// Streaming writer that writes into `<save_dir>/.<name>.part` in <= 16 KiB slices while
/// computing a running SHA-256 digest. Automatically removes the `.part` file on drop if
/// not finalized.
#[derive(Debug)]
pub struct PartWriter {
    canonical_dir: PathBuf,
    sanitized_name: String,
    part_path: PathBuf,
    file: Option<File>,
    hasher: Sha256,
    bytes_written: u64,
    finalized: bool,
}

impl PartWriter {
    /// Creates a new `.part` file inside `save_dir` for `sanitized_name`.
    /// If `unique_tag` is provided, the partial filename becomes `.<sanitized_name>.<tag>.part`.
    pub fn create(
        save_dir: &Path,
        sanitized_name: &str,
        unique_tag: Option<&str>,
    ) -> Result<Self, StorageError> {
        let canonical_dir = ensure_save_dir(save_dir)?;
        let safe_name = sanitize_filename(sanitized_name)?;

        let part_file_name = match unique_tag {
            Some(tag) if !tag.is_empty() => {
                let safe_tag: String = tag
                    .chars()
                    .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
                    .collect();
                if safe_tag.is_empty() {
                    format!(".{safe_name}.part")
                } else {
                    format!(".{safe_name}.{safe_tag}.part")
                }
            }
            _ => format!(".{safe_name}.part"),
        };

        let part_path = canonical_dir.join(part_file_name);
        ensure_contained_no_symlink(&canonical_dir, &part_path)?;

        // Remove any stale non-symlink partial file with the same name.
        if let Ok(meta) = fs::symlink_metadata(&part_path) {
            if meta.file_type().is_symlink() {
                return Err(StorageError::SymlinkDetected);
            }
            if meta.is_file() {
                fs::remove_file(&part_path)?;
            }
        }

        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&part_path)?;

        Ok(Self {
            canonical_dir,
            sanitized_name: safe_name,
            part_path,
            file: Some(file),
            hasher: Sha256::new(),
            bytes_written: 0,
            finalized: false,
        })
    }

    pub fn part_path(&self) -> &Path {
        &self.part_path
    }

    pub fn bytes_written(&self) -> u64 {
        self.bytes_written
    }

    /// Writes `data` in fixed slices of at most `WRITE_CHUNK_SIZE` (16 KiB) while updating
    /// the running SHA-256 hasher.
    pub fn write_chunk(&mut self, data: &[u8]) -> Result<(), StorageError> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| StorageError::Io(io::Error::other("part writer already closed")))?;
        for slice in data.chunks(WRITE_CHUNK_SIZE) {
            file.write_all(slice)?;
            self.hasher.update(slice);
            self.bytes_written = self.bytes_written.saturating_add(slice.len() as u64);
        }
        Ok(())
    }

    /// Verifies optional expected SHA-256 digest, `fsync`s the `.part` file, and atomically
    /// renames it to a collision-free destination path inside the save directory.
    ///
    /// On hash mismatch or error, the `.part` file is removed.
    pub fn finalize(
        mut self,
        expected_sha256: Option<&str>,
        rename_lock: &Mutex<()>,
    ) -> Result<PathBuf, StorageError> {
        let mut file = self
            .file
            .take()
            .ok_or_else(|| StorageError::Io(io::Error::other("part writer already closed")))?;
        file.flush()?;

        let actual_hex = hex::encode(self.hasher.clone().finalize());
        if let Some(expected) = expected_sha256.map(str::trim).filter(|s| !s.is_empty()) {
            if !actual_hex.eq_ignore_ascii_case(expected) {
                drop(file);
                let _ = fs::remove_file(&self.part_path);
                self.finalized = true;
                return Err(StorageError::Sha256Mismatch {
                    expected: expected.to_ascii_lowercase(),
                    actual: actual_hex,
                });
            }
        }

        file.sync_all()?;
        drop(file);

        let _guard = rename_lock
            .lock()
            .map_err(|_| StorageError::Io(io::Error::other("rename lock poisoned")))?;

        let dest_path = resolve_unique_dest(&self.canonical_dir, &self.sanitized_name)?;
        ensure_contained_no_symlink(&self.canonical_dir, &dest_path)?;

        fs::rename(&self.part_path, &dest_path)?;
        self.finalized = true;
        Ok(dest_path)
    }
}

impl Drop for PartWriter {
    fn drop(&mut self) {
        self.file.take();
        if !self.finalized {
            let _ = fs::remove_file(&self.part_path);
        }
    }
}

fn resolve_unique_dest(canonical_dir: &Path, sanitized_name: &str) -> Result<PathBuf, StorageError> {
    let first = canonical_dir.join(sanitized_name);
    if !entry_exists_no_follow(&first)? {
        return Ok(first);
    }

    let (stem, ext) = split_stem_ext(sanitized_name);
    for idx in 1..=MAX_COLLISION_INDEX {
        let candidate_name = if ext.is_empty() {
            format!("{stem} ({idx})")
        } else {
            format!("{stem} ({idx}).{ext}")
        };
        let candidate = canonical_dir.join(candidate_name);
        if candidate.parent() != Some(canonical_dir) {
            return Err(StorageError::PathEscape);
        }
        if !entry_exists_no_follow(&candidate)? {
            return Ok(candidate);
        }
    }
    Err(StorageError::CollisionLimitExceeded)
}

fn entry_exists_no_follow(path: &Path) -> Result<bool, StorageError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(StorageError::Io(e)),
    }
}

/// Removes incomplete `.*.part` regular files directly inside `save_dir` without following
/// symlinks. Returns the number of removed files.
pub fn cleanup_part_files(save_dir: &Path) -> usize {
    let Ok(entries) = fs::read_dir(save_dir) else {
        return 0;
    };
    let mut removed = 0usize;
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        if !(name_str.starts_with('.') && name_str.ends_with(".part")) {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_file() && fs::remove_file(&path).is_ok() {
            removed += 1;
        }
    }
    removed
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn sanitize_rejects_traversal_null_and_control_chars() {
        assert!(matches!(
            sanitize_filename("../etc/passwd"),
            Err(StorageError::PathTraversal)
        ));
        assert!(matches!(
            sanitize_filename("a/../b.epub"),
            Err(StorageError::PathTraversal)
        ));
        assert!(matches!(
            sanitize_filename(".."),
            Err(StorageError::PathTraversal)
        ));
        assert!(matches!(
            sanitize_filename("."),
            Err(StorageError::PathTraversal)
        ));
        assert!(matches!(
            sanitize_filename("bad\0name.txt"),
            Err(StorageError::InvalidFilename)
        ));
        assert!(matches!(
            sanitize_filename("line\nbreak.txt"),
            Err(StorageError::InvalidFilename)
        ));
        assert!(matches!(
            sanitize_filename(""),
            Err(StorageError::InvalidFilename)
        ));
        assert!(matches!(
            sanitize_filename("   "),
            Err(StorageError::InvalidFilename)
        ));
        assert!(matches!(
            sanitize_filename("..."),
            Err(StorageError::InvalidFilename)
        ));
    }

    #[test]
    fn sanitize_strips_paths_and_fat32_chars() {
        assert_eq!(sanitize_filename("/etc/passwd").unwrap(), "passwd");
        assert_eq!(
            sanitize_filename(r"books\novel:1?.epub").unwrap(),
            "novel_1_.epub"
        );
        assert_eq!(sanitize_filename("...hidden.pdf").unwrap(), "hidden.pdf");
    }

    #[test]
    fn part_writer_streams_verifies_sha256_and_handles_collisions() {
        let dir = TempDir::new().expect("tempdir");
        let lock = Mutex::new(());
        let payload = vec![0x42u8; WRITE_CHUNK_SIZE * 2 + 123];
        let digest = hex::encode(Sha256::digest(&payload));

        let mut w1 = PartWriter::create(dir.path(), "book.epub", None).expect("w1");
        w1.write_chunk(&payload).expect("write");
        let p1 = w1.finalize(Some(&digest), &lock).expect("finalize");
        assert_eq!(p1.file_name().unwrap(), "book.epub");
        assert_eq!(fs::read(&p1).unwrap(), payload);

        let mut w2 = PartWriter::create(dir.path(), "book.epub", None).expect("w2");
        w2.write_chunk(b"second").expect("write");
        let p2 = w2.finalize(None, &lock).expect("finalize");
        assert_eq!(p2.file_name().unwrap(), "book (1).epub");

        let mut w3 = PartWriter::create(dir.path(), "book.epub", None).expect("w3");
        w3.write_chunk(b"third").expect("write");
        let p3 = w3.finalize(None, &lock).expect("finalize");
        assert_eq!(p3.file_name().unwrap(), "book (2).epub");

        assert_eq!(cleanup_part_files(dir.path()), 0);
    }

    #[test]
    fn part_writer_deletes_part_on_sha256_mismatch_and_drop() {
        let dir = TempDir::new().expect("tempdir");
        let lock = Mutex::new(());

        let mut w = PartWriter::create(dir.path(), "bad.epub", None).expect("writer");
        let part_path = w.part_path().to_path_buf();
        w.write_chunk(b"hello world").expect("write");
        let err = w
            .finalize(Some(&"0".repeat(64)), &lock)
            .expect_err("must mismatch");
        assert!(matches!(err, StorageError::Sha256Mismatch { .. }));
        assert!(!part_path.exists());

        let dropped_path = {
            let mut wd = PartWriter::create(dir.path(), "aborted.epub", None).expect("wd");
            wd.write_chunk(b"partial").expect("write");
            wd.part_path().to_path_buf()
        };
        assert!(!dropped_path.exists());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_at_part_or_dest_is_never_overwritten() {
        use std::os::unix::fs::symlink;
        let save_dir = TempDir::new().expect("save_dir");
        let outside = TempDir::new().expect("outside");
        let outside_file = outside.path().join("secret.txt");
        fs::write(&outside_file, b"keep-me").expect("write outside");

        let evil_part = save_dir.path().join(".evil.txt.part");
        symlink(&outside_file, &evil_part).expect("symlink");
        assert!(matches!(
            PartWriter::create(save_dir.path(), "evil.txt", None),
            Err(StorageError::SymlinkDetected)
        ));
        assert_eq!(fs::read(&outside_file).unwrap(), b"keep-me");

        // Symlink at final destination is skipped by collision resolution.
        let evil_dest = save_dir.path().join("safe.txt");
        symlink(&outside_file, &evil_dest).expect("symlink dest");
        let lock = Mutex::new(());
        let mut w = PartWriter::create(save_dir.path(), "safe.txt", None).expect("writer");
        w.write_chunk(b"new").expect("write");
        let saved = w.finalize(None, &lock).expect("finalize");
        assert_eq!(saved.file_name().unwrap(), "safe (1).txt");
        assert_eq!(fs::read(&outside_file).unwrap(), b"keep-me");
    }
}
