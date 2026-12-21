//! Logs go to stderr, and warnings, errors and panics also to one file a day
//! in the platform's log folder, so a problem leaves a trace when the app was
//! opened from the desktop. Only the last [`KEEP_DAYS`] files are kept, and a
//! run writes at most [`MAX_BYTES_PER_RUN`] to them.
//!
//! What is logged is the error itself: never SQL, results or passwords.

use std::{
    io,
    path::PathBuf,
    sync::atomic::{AtomicU64, Ordering},
};

use tracing_appender::rolling::{RollingFileAppender, Rotation};
use tracing_subscriber::{
    EnvFilter, Layer as _,
    filter::{LevelFilter, Targets},
    fmt::{self, MakeWriter},
    layer::SubscriberExt as _,
    util::SubscriberInitExt as _,
};

const KEEP_DAYS: usize = 7;
const MAX_BYTES_PER_RUN: u64 = 10 * 1024 * 1024;
const LIMIT_NOTE: &[u8] = b"-- log limit reached; the rest of this run is not saved --\n";

/// Starts logging; call once, first thing in `main`.
pub fn init() {
    let stderr = fmt::layer()
        .with_writer(io::stderr)
        .with_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()));
    let (file, file_error) = match log_dir().map(open_file) {
        Some(Ok(file)) => (Some(file), None),
        Some(Err(err)) => (None, Some(err)),
        None => (None, None),
    };
    let file = file.map(|file| {
        fmt::layer().with_ansi(false).with_writer(file).with_filter(
            Targets::new()
                .with_default(LevelFilter::WARN)
                // gpui-kit probes for a font that is never there on every launch.
                .with_target("gpui::text_system", LevelFilter::ERROR),
        )
    });
    tracing_subscriber::registry()
        .with(stderr)
        .with(file)
        .init();
    if let Some(err) = file_error {
        tracing::warn!("logging to a file: {err}");
    }

    let report = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!("{info}\n{backtrace}");
        report(info);
    }));
}

/// Where the files go: `~/Library/Logs/Dataforge` on macOS,
/// `%LOCALAPPDATA%\Dataforge\logs` on Windows and
/// `$XDG_STATE_HOME/dataforge/logs` elsewhere. `DATAFORGE_LOG_DIR` overrides it.
pub fn log_dir() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("DATAFORGE_LOG_DIR") {
        return Some(dir.into());
    }
    if cfg!(target_os = "macos") {
        let base = directories::BaseDirs::new()?;
        Some(base.home_dir().join("Library/Logs/Dataforge"))
    } else if cfg!(windows) {
        let base = directories::BaseDirs::new()?;
        Some(base.data_local_dir().join("Dataforge").join("logs"))
    } else {
        let project = directories::ProjectDirs::from("", "", "Dataforge")?;
        let state = project.state_dir().unwrap_or(project.data_local_dir());
        Some(state.join("logs"))
    }
}

fn open_file(dir: PathBuf) -> Result<Capped<RollingFileAppender>, String> {
    std::fs::create_dir_all(&dir).map_err(|err| format!("{}: {err}", dir.display()))?;
    let file = RollingFileAppender::builder()
        .rotation(Rotation::DAILY)
        .filename_prefix("dataforge")
        .filename_suffix("log")
        .max_log_files(KEEP_DAYS)
        .build(&dir)
        .map_err(|err| format!("{}: {err}", dir.display()))?;
    Ok(Capped::new(file, MAX_BYTES_PER_RUN))
}

/// A writer that stops writing after `limit` bytes, noting once that it did.
struct Capped<M> {
    inner: M,
    limit: u64,
    written: AtomicU64,
}

impl<M> Capped<M> {
    fn new(inner: M, limit: u64) -> Self {
        Self {
            inner,
            limit,
            written: AtomicU64::new(0),
        }
    }
}

impl<'a, M: MakeWriter<'a>> MakeWriter<'a> for Capped<M> {
    type Writer = CappedWriter<'a, M::Writer>;

    fn make_writer(&'a self) -> Self::Writer {
        CappedWriter {
            inner: self.inner.make_writer(),
            limit: self.limit,
            written: &self.written,
        }
    }
}

struct CappedWriter<'a, W> {
    inner: W,
    limit: u64,
    written: &'a AtomicU64,
}

impl<W: io::Write> io::Write for CappedWriter<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let before = self.written.fetch_add(buf.len() as u64, Ordering::Relaxed);
        if before < self.limit {
            if before + buf.len() as u64 <= self.limit {
                self.inner.write_all(buf)?;
            } else {
                self.inner.write_all(LIMIT_NOTE)?;
            }
        }
        // Past the limit the text is dropped, not refused: the caller keeps
        // running as if it had been written.
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write as _;

    use super::*;

    #[test]
    fn writes_until_the_limit_then_notes_it_once() {
        let written = AtomicU64::new(0);
        let mut out = Vec::new();
        for line in ["first\n", "second\n", "third\n", "fourth\n"] {
            let mut writer = CappedWriter {
                inner: &mut out,
                limit: 14,
                written: &written,
            };
            writer.write_all(line.as_bytes()).unwrap();
        }
        let mut expected = b"first\nsecond\n".to_vec();
        expected.extend_from_slice(LIMIT_NOTE);
        assert_eq!(
            String::from_utf8(out).unwrap(),
            String::from_utf8(expected).unwrap()
        );
    }

    #[test]
    fn has_a_folder_on_this_platform() {
        let dir = log_dir().expect("a log folder");
        assert!(
            dir.ends_with("Dataforge") || dir.ends_with("logs"),
            "{}",
            dir.display()
        );
    }
}
