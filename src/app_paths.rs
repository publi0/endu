use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use color_eyre::eyre::{Result, eyre};
use tracing_subscriber::fmt::writer::MakeWriterExt;
use tracing_subscriber::prelude::*;

static ATOMIC_TEMP_SEQUENCE: AtomicU64 = AtomicU64::new(0);

/// Atomically writes `bytes` to `path` with owner-only (`0o600`) permissions
/// from file creation, syncing file contents before rename and removing the
/// temporary file if any step fails.
pub(crate) fn write_private_file_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let temporary = unique_temporary_path(path);
    let write_result = (|| -> io::Result<()> {
        let mut options = OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temporary)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            file.set_permissions(fs::Permissions::from_mode(0o600))?;
        }
        file.write_all(bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(error) = write_result {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    if let Err(error) = fs::rename(&temporary, path) {
        let _ = fs::remove_file(&temporary);
        return Err(error);
    }
    Ok(())
}

pub(crate) fn unique_temporary_path(path: &Path) -> PathBuf {
    let sequence = ATOMIC_TEMP_SEQUENCE.fetch_add(1, Ordering::Relaxed);
    let mut name = path
        .file_name()
        .map(std::ffi::OsStr::to_os_string)
        .unwrap_or_else(|| std::ffi::OsString::from("file"));
    name.push(format!(".{}.{}.tmp", std::process::id(), sequence));
    path.with_file_name(name)
}

/// macOS keeps the name from before the Endu rename, which carries History
/// and settings across it; Windows starts as Endu.
const DATA_DIRECTORY: &str = if cfg!(target_os = "windows") {
    "Endu"
} else {
    "hex-openrouter"
};

pub fn support_dir() -> Result<PathBuf> {
    if let Some(path) = std::env::var_os("HEX_APPLICATION_SUPPORT_DIR") {
        return Ok(path.into());
    }
    // Local, not roaming, on Windows: recordings and logs stay on this
    // machine. The same directory as before on macOS.
    Ok(dirs::data_local_dir()
        .ok_or_else(|| eyre!("application data directory is unavailable"))?
        .join(DATA_DIRECTORY))
}

pub fn logs_dir() -> Result<PathBuf> {
    Ok(support_dir()?.join("logs"))
}

/// Diagnostics logs are append-only across launches, so cap each file at
/// startup: past the limit the previous content moves to a `.1` sibling and
/// the fresh file starts empty. One retained generation is plenty for
/// post-mortem work and bounds total disk use.
fn open_capped_log(path: PathBuf) -> io::Result<File> {
    const MAX_BYTES: u64 = 8 * 1024 * 1024;
    if let Ok(metadata) = fs::metadata(&path)
        && metadata.len() >= MAX_BYTES
    {
        let rotated = path.with_extension("log.1");
        let _ = fs::remove_file(&rotated);
        let _ = fs::rename(&path, &rotated);
    }
    let file = OpenOptions::new().create(true).append(true).open(&path)?;
    // Logs carry full transcripts and provider diagnostics; keep them
    // owner-only regardless of the ambient umask.
    crate::platform::fs::restrict_to_owner(&path)?;
    Ok(file)
}

/// Creates the logs directory, appends process diagnostics to `process.log`
/// alongside stderr, installs the global tracing subscriber, and routes Ctrl-C
/// to `shutdown`. Returns the logs directory.
pub fn init_process_logging(shutdown: &'static AtomicBool) -> Result<PathBuf> {
    let log_dir = logs_dir()?;
    fs::create_dir_all(&log_dir)?;
    // The directory holds full transcripts; keep it owner-only too.
    crate::platform::fs::restrict_to_owner(&log_dir)?;
    let process_log = open_capped_log(log_dir.join("process.log"))?;
    let filter = tracing_subscriber::EnvFilter::try_from_default_env()
        .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("voice_control=info"));
    tracing_subscriber::registry()
        .with(filter)
        .with(
            tracing_subscriber::fmt::layer()
                .with_writer(std::io::stderr.and(Mutex::new(process_log)))
                // These libraries may trace URLs (which contain keyterms), headers
                // or PCM frames. Apply this independently of RUST_LOG overrides.
                .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                    safe_log_target(metadata.target())
                })),
        )
        .init();
    ctrlc::set_handler(|| {
        shutdown.store(true, Ordering::Relaxed);
        crate::desktop::wake_ui();
    })?;
    Ok(log_dir)
}

fn safe_log_target(target: &str) -> bool {
    !["tungstenite", "ureq", "ureq_proto", "rustls"]
        .iter()
        .any(|name| {
            target == *name
                || target
                    .strip_prefix(name)
                    .is_some_and(|rest| rest.starts_with("::"))
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;
    #[derive(Clone)]
    struct Sink(std::sync::Arc<Mutex<Vec<u8>>>);
    impl Write for Sink {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    #[test]
    fn transport_traces_are_excluded_even_under_trace_logging() {
        let buffer = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = Sink(buffer.clone());
        let subscriber = tracing_subscriber::registry()
            .with(tracing_subscriber::EnvFilter::new(
                "trace,tungstenite::protocol=trace",
            ))
            .with(
                tracing_subscriber::fmt::layer()
                    .without_time()
                    .with_ansi(false)
                    .with_writer(move || sink.clone())
                    .with_filter(tracing_subscriber::filter::filter_fn(|metadata| {
                        safe_log_target(metadata.target())
                    })),
            );
        tracing::subscriber::with_default(subscriber, || {
            tracing::trace!(target: "tungstenite::protocol", "PRIVATE_PCM_MARKER");
            tracing::debug!(target: "ureq::request", "PRIVATE_TERMS_MARKER");
            tracing::debug!(target: "rustls", "PRIVATE_TLS_MARKER");
            tracing::info!(target: "voice_control::providers", "safe category");
        });
        let log = String::from_utf8(buffer.lock().unwrap().clone()).unwrap();
        assert!(!log.contains("PRIVATE_"));
        assert!(log.contains("safe category"));
    }
}
