//! Atomic TSV search history persistence with ordinal case-insensitive dedup-to-front.

use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use ff_protocol::ui_protocol::K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS;

use crate::needle::ordinal_equal;
use crate::win32;

const K_MAX_HISTORY_LINE_BYTES: usize = (K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS as usize) * 4 + 64;
const K_MAX_HISTORY_FILE_BYTES: usize = 4 * 1024 * 1024;
const K_MAX_HISTORY_ENTRIES: usize = 1000;

static TEMP_SAVE_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone)]
pub struct SearchHistory {
    recording_enabled: bool,
    queries: Vec<String>,
    timestamps: Vec<u64>,
}

impl Default for SearchHistory {
    fn default() -> Self {
        Self::new(true)
    }
}

impl SearchHistory {
    #[must_use]
    pub fn new(recording_enabled: bool) -> Self {
        Self {
            recording_enabled,
            queries: Vec::new(),
            timestamps: Vec::new(),
        }
    }

    pub fn load(&mut self, path: &Path) -> bool {
        self.queries.clear();
        self.timestamps.clear();

        match fs::metadata(path) {
            Ok(meta) => {
                if meta.len() > K_MAX_HISTORY_FILE_BYTES as u64 {
                    return false;
                }
            }
            Err(err) if err.kind() == ErrorKind::NotFound => return true,
            Err(_) => return true,
        }

        let Ok(file) = File::open(path) else {
            return true;
        };
        let mut reader = BufReader::new(file);
        let mut bytes_read = 0usize;
        let mut line_buf = Vec::new();

        loop {
            line_buf.clear();
            let Ok(n) = reader.read_until(b'\n', &mut line_buf) else {
                return false;
            };
            if n == 0 {
                break;
            }
            bytes_read = bytes_read.saturating_add(n);
            if bytes_read > K_MAX_HISTORY_FILE_BYTES {
                break;
            }
            if line_buf.last() == Some(&b'\n') {
                line_buf.pop();
            }
            if line_buf.last() == Some(&b'\r') {
                line_buf.pop();
            }
            if line_buf.len() > K_MAX_HISTORY_LINE_BYTES {
                continue;
            }
            let Ok(text) = std::str::from_utf8(&line_buf) else {
                continue;
            };
            if text.is_empty() {
                continue;
            }
            let (timestamp, query) = match text.split_once('\t') {
                Some((ts_str, q)) => (ts_str.parse::<u64>().unwrap_or(0), q),
                None => (0, text),
            };
            if !query.is_empty()
                && query.encode_utf16().count() <= K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS as usize
                && !self
                    .queries
                    .iter()
                    .any(|existing| ordinal_equal(existing, query))
            {
                self.queries.push(query.to_string());
                self.timestamps.push(timestamp);
                if self.queries.len() >= K_MAX_HISTORY_ENTRIES {
                    break;
                }
            }
        }
        true
    }

    #[must_use]
    pub fn save(&self, path: &Path) -> bool {
        if path.as_os_str().is_empty() {
            return false;
        }
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
            && fs::create_dir_all(parent).is_err()
        {
            return false;
        }

        let mut serialized = String::new();
        for (idx, query) in self.queries.iter().enumerate() {
            let Some(&ts) = self.timestamps.get(idx) else {
                return false;
            };
            if query.is_empty()
                || query.encode_utf16().count() > K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS as usize
            {
                return false;
            }
            use std::fmt::Write as _;
            let _ = writeln!(serialized, "{ts}\t{query}");
        }

        let pid = std::process::id();
        let mut chosen: Option<(File, PathBuf)> = None;
        for _ in 0..64 {
            let seq = TEMP_SAVE_COUNTER.fetch_add(1, Ordering::Relaxed) + 1;
            let mut temp_os = path.as_os_str().to_os_string();
            temp_os.push(format!(".{pid}.{seq}.tmp"));
            let temp_path = PathBuf::from(temp_os);
            match OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&temp_path)
            {
                Ok(f) => {
                    chosen = Some((f, temp_path));
                    break;
                }
                Err(e) if e.kind() == ErrorKind::AlreadyExists => continue,
                Err(_) => return false,
            }
        }

        let Some((mut file, temp_path)) = chosen else {
            return false;
        };

        let write_ok = file.write_all(serialized.as_bytes()).is_ok() && file.sync_all().is_ok();
        drop(file);

        if !write_ok {
            let _ = fs::remove_file(&temp_path);
            return false;
        }
        if !win32::move_file_replace_write_through(&temp_path, path) {
            let _ = fs::remove_file(&temp_path);
            return false;
        }
        true
    }

    pub fn clear(&mut self, path: &Path) -> bool {
        self.queries.clear();
        self.timestamps.clear();
        match fs::remove_file(path) {
            Ok(()) => true,
            Err(e) if e.kind() == ErrorKind::NotFound => true,
            Err(_) => false,
        }
    }

    pub fn record(&mut self, query: impl Into<String>, path: &Path, limit: usize) -> bool {
        let query = query.into();
        if query.encode_utf16().count() > K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS as usize {
            return false;
        }
        if !self.record_query(query, limit) {
            return true;
        }
        self.save(path)
    }

    pub fn record_query(&mut self, query: impl Into<String>, limit: usize) -> bool {
        let query = query.into();
        if !self.recording_enabled || query.is_empty() {
            return false;
        }
        if query.encode_utf16().count() > K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS as usize {
            return false;
        }
        if let Some(pos) = self
            .queries
            .iter()
            .position(|existing| ordinal_equal(existing, &query))
        {
            self.queries.remove(pos);
            self.timestamps.remove(pos);
        }
        self.queries.insert(0, query);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        self.timestamps.insert(0, now);
        self.queries.truncate(limit);
        self.timestamps.truncate(limit);
        true
    }

    pub fn set_recording_enabled(&mut self, enabled: bool) {
        self.recording_enabled = enabled;
    }

    #[must_use]
    pub fn recording_enabled(&self) -> bool {
        self.recording_enabled
    }

    #[must_use]
    pub fn queries(&self) -> &[String] {
        &self.queries
    }

    #[must_use]
    pub fn timestamps(&self) -> &[u64] {
        &self.timestamps
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn in_memory_dedup_cap_and_disable_toggle() {
        let mut history = SearchHistory::new(true);
        assert!(history.record_query("alpha", 2));
        assert!(history.record_query("beta", 2));
        assert!(history.record_query("ALPHA", 2));
        assert_eq!(history.queries(), &["ALPHA", "beta"]);
        assert!(history.record_query("gamma", 2));
        assert_eq!(history.queries(), &["gamma", "ALPHA"]);

        history.set_recording_enabled(false);
        assert!(!history.record_query("delta", 2));
        assert_eq!(history.queries().len(), 2);
    }

    #[test]
    fn disk_atomic_save_load_and_clear() {
        let dir = tempdir().expect("tempdir");
        let path = dir.path().join("nested").join("history.tsv");

        let mut history = SearchHistory::new(true);
        assert!(history.load(&path));
        assert!(history.queries().is_empty());

        assert!(history.record("Caf\u{00E9} ext:md", &path, 10));
        assert!(history.record("alpha", &path, 10));
        assert!(history.record("CAF\u{00C9} EXT:MD", &path, 10));

        let mut reloaded = SearchHistory::new(true);
        assert!(reloaded.load(&path));
        assert_eq!(reloaded.queries(), &["CAF\u{00C9} EXT:MD", "alpha"]);

        assert!(reloaded.clear(&path));
        assert!(!path.exists());
        assert!(reloaded.queries().is_empty());

        let too_long = "x".repeat(K_MAX_INDEXED_SEARCH_QUERY_LENGTH_CHARS as usize + 1);
        assert!(!reloaded.record(too_long, &path, 10));
    }
}
