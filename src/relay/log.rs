//! Relay log: one line per event, appended to a file per box.
//!
//! Nothing secret may be passed to [`Log::line`]. Callers log hosts, paths and
//! status codes, never headers or bodies.

use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone)]
pub struct Log {
    file: Option<Arc<Mutex<File>>>,
    /// Also print refusals to the terminal, so the user sees them while `up` runs.
    echo: bool,
    /// Refusals already shown, so a host the agent keeps asking for is printed once.
    shown: Arc<Mutex<HashSet<String>>>,
}

impl Log {
    pub fn to_file(path: &Path, echo: bool) -> std::io::Result<Self> {
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        Ok(Log { file: Some(Arc::new(Mutex::new(file))), echo, shown: Arc::default() })
    }

    /// A log that discards everything; for tests.
    #[cfg(test)]
    pub fn discard() -> Self {
        Log { file: None, echo: false, shown: Arc::default() }
    }

    pub fn line(&self, message: &str) {
        if let Some(file) = &self.file {
            if let Ok(mut file) = file.lock() {
                let _ = writeln!(file, "{} {message}", timestamp(now()));
            }
        }
    }

    /// Like [`Log::line`], and shown on the terminal the first time it happens.
    pub fn refused(&self, message: &str) {
        self.line(message);
        let first_time = self.shown.lock().map(|mut shown| shown.insert(message.to_string())).unwrap_or(false);
        if self.echo && first_time {
            eprintln!("relay: {message}");
        }
    }
}

/// Hosts the box was refused or could not reach lately, newest first and
/// each once: `(host:port, why)`. Read from the end of the log at `path`.
pub fn recent_refusals(path: &Path, limit: usize) -> Vec<(String, String)> {
    let Ok(text) = std::fs::read(path) else { return Vec::new() };
    // The tail is enough, and a long-running box has a long log.
    let text = String::from_utf8_lossy(&text[text.len().saturating_sub(64 * 1024)..]).into_owned();
    let mut found: Vec<(String, String)> = Vec::new();
    for line in text.lines().rev() {
        let Some((_, message)) = line.split_once(" egress: ") else { continue };
        let entry = if let Some(rest) = message.strip_prefix("refused ") {
            match rest.split_once(": ") {
                Some((target, why)) if !target.contains(' ') => (target.to_string(), why.to_string()),
                _ => continue,
            }
        } else if let Some((target, why)) = message.split_once(" failed: ") {
            (target.to_string(), why.to_string())
        } else {
            continue;
        };
        if !found.iter().any(|(target, _)| *target == entry.0) {
            found.push(entry);
            if found.len() == limit {
                break;
            }
        }
    }
    found
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// UTC timestamp like `2026-11-12T16:30:05Z` from seconds since 1970.
fn timestamp(secs: u64) -> String {
    let days = (secs / 86_400) as i64;
    let rest = secs % 86_400;
    // Civil date from day count (Howard Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recent_refusals_are_newest_first_and_once_each() {
        let path = std::env::temp_dir().join(format!("sandcastle-refusals-{}.log", std::process::id()));
        std::fs::write(
            &path,
            "2026-12-07T10:00:00Z egress: refused sentry.io:443: not on the allowlist\n\
             2026-12-07T10:00:01Z egress: allowed github.com:443\n\
             2026-12-07T10:00:02Z egress: pi.lan:8443 failed: resolves to a private address; put it on the private network list\n\
             2026-12-07T10:00:03Z egress: refused sentry.io:443: not on the allowlist\n\
             2026-12-07T10:00:04Z egress: refused GET http://x/: only CONNECT is supported\n",
        )
        .unwrap();
        let found = recent_refusals(&path, 5);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found[0], ("sentry.io:443".to_string(), "not on the allowlist".to_string()));
        assert!(found[1].1.contains("private network list"));
        assert_eq!(recent_refusals(&path, 1).len(), 1);
        assert!(recent_refusals(Path::new("/nonexistent"), 5).is_empty());
    }

    #[test]
    fn timestamps_are_utc_dates() {
        assert_eq!(timestamp(0), "1970-01-01T00:00:00Z");
        assert_eq!(timestamp(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(timestamp(1_794_501_005), "2026-11-12T16:30:05Z");
    }
}
