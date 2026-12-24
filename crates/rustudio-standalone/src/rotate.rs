//! A log file that cannot fill the disk: at its limit it becomes `<name>.old`,
//! replacing the one before.

use std::io::Write;
use std::path::PathBuf;

pub const MAX_LOG: u64 = 1 << 20;
/// Longer lines are cut, so one game script cannot push everything else out.
const MAX_LINE: usize = 2000;

pub struct LogFile {
    path: PathBuf,
    limit: u64,
}

impl LogFile {
    pub fn new(path: PathBuf, limit: u64) -> Self {
        Self { path, limit }
    }

    /// Adds one line with its time. Errors are dropped: there is nowhere to
    /// report them.
    pub fn line(&self, text: &str) {
        let size = std::fs::metadata(&self.path).map_or(0, |m| m.len());
        if size >= self.limit {
            let mut old = self.path.clone().into_os_string();
            old.push(".old");
            let _ = std::fs::rename(&self.path, old);
        }
        let file = std::fs::OpenOptions::new().create(true).append(true).open(&self.path);
        if let Ok(mut file) = file {
            let _ = writeln!(file, "{} {}", stamp(crate::auth::unix_now()), cut(text));
        }
    }
}

pub fn cut(text: &str) -> &str {
    let mut end = text.len().min(MAX_LINE);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// "YYYY-MM-DD HH:MM:SS" in UTC.
fn stamp(unix: u64) -> String {
    let (days, secs) = (unix / 86_400, unix % 86_400);
    // Days to date, after Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + u64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}", secs / 3600, secs / 60 % 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_log_stays_small() {
        let dir = std::env::temp_dir().join(format!("rustudio-log-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let log = LogFile::new(dir.join("a.log"), 4096);
        for _ in 0..500 {
            log.line(&"x".repeat(100));
        }
        log.line(&"é".repeat(5000));
        let files: Vec<_> = std::fs::read_dir(&dir).unwrap().flatten().collect();
        assert_eq!(files.len(), 2);
        assert!(files.iter().all(|f| f.metadata().unwrap().len() < 4096 + 2100));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dates() {
        assert_eq!(stamp(0), "1970-01-01 00:00:00");
        assert_eq!(stamp(951_827_696), "2000-02-29 12:34:56");
    }
}
