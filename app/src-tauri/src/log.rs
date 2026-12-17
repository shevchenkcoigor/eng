//! A small log file in the app data directory. A bundled app started with `open` has no visible
//! stderr, so the analysis writes its trace here (and to stderr as well, for `tauri dev`).

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock, PoisonError};

use chrono::Utc;

/// The log file name inside the app data directory.
pub const FILE: &str = "analysis.log";

/// At this size the file is moved to `<name>.1` (replacing the older copy) and a new one starts,
/// so the log never takes more than about twice this.
const MAX_BYTES: u64 = 512 * 1024;

/// Longest learner text written to a line, in characters.
const MAX_TEXT: usize = 60;

static PATH: OnceLock<PathBuf> = OnceLock::new();

/// Sets the log file; later calls are ignored. Without it lines go to stderr only (tests).
pub fn init(dir: &Path) {
    let _ = PATH.set(dir.join(FILE));
}

/// Longest error text written to a line, in characters.
const MAX_ERROR: usize = 300;

/// Only one line is written at a time, so lines do not interleave and rotation does not race.
static LOCK: Mutex<()> = Mutex::new(());

/// Writes one timestamped line to the log file and stderr; a failure to write is only reported on stderr.
pub fn line(text: &str) {
    let line = format!("{} {text}", Utc::now().format("%Y-%m-%dT%H:%M:%SZ"));
    eprintln!("{line}");
    if let Some(path) = PATH.get() {
        let _guard = LOCK.lock().unwrap_or_else(PoisonError::into_inner);
        if let Err(e) = append(path, &line, MAX_BYTES) {
            eprintln!("could not write the log {}: {e}", path.display());
        }
    }
}

/// Text on one line, cut to `max` characters (on a character boundary).
fn cut(text: &str, max: usize) -> String {
    text.chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(max)
        .collect()
}

/// A short, one-line, quoted copy of learner text for a log line.
pub fn short(text: &str) -> String {
    format!("{:?}", cut(text, MAX_TEXT))
}

/// An error message on one line, cut to a length that fits a log line.
pub fn flat(text: &str) -> String {
    cut(text, MAX_ERROR)
}

fn append(path: &Path, line: &str, max: u64) -> std::io::Result<()> {
    if std::fs::metadata(path).is_ok_and(|m| m.len() >= max) {
        let mut old = path.as_os_str().to_owned();
        old.push(".1");
        // A failed rotation must not stop the log: keep appending to the big file.
        let _ = std::fs::rename(path, old);
    }
    let mut options = std::fs::OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(path)?
        .write_all(format!("{line}\n").as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rotates_at_the_cap_and_keeps_one_old_file() {
        let dir = std::env::temp_dir().join(format!("eng-cards-log-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.log");
        for i in 0..10 {
            append(&path, &format!("line {i:04}"), 30).unwrap();
        }
        let now = std::fs::read_to_string(&path).unwrap();
        let old = std::fs::read_to_string(dir.join("t.log.1")).unwrap();
        assert!(now.len() < 60 && !now.is_empty(), "{now:?}");
        assert!(old.contains("line"), "{old:?}");
        assert!(now.ends_with("line 0009\n"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn short_text_is_one_line_and_cut() {
        let long = format!("a\nb{}", "x".repeat(100));
        let s = short(&long);
        assert!(!s.contains('\n'));
        assert!(s.chars().count() <= MAX_TEXT + 2);
    }

    #[test]
    fn multibyte_text_is_cut_on_a_character_boundary() {
        let s = short(&"я согласен ".repeat(20));
        assert_eq!(s.chars().count(), MAX_TEXT + 2, "{s}");
        assert!(s.starts_with("\"я согласен"));
        let e = flat(&format!("ошибка\n{}", "ж".repeat(1000)));
        assert_eq!(e.chars().count(), MAX_ERROR);
        assert!(!e.contains('\n'));
    }

    #[cfg(unix)]
    #[test]
    fn log_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("eng-cards-log-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.log");
        append(&path, "x", 1000).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
