//! v1 の FileLogger と同じ書式で `%LOCALAPPDATA%\4KVRC Recorder\logs\4kvrc-yyyy-MM-dd.log` に追記する。

use std::fs::OpenOptions;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

#[derive(Debug)]
pub struct FileLogger {
    path: PathBuf,
    gate: Mutex<()>,
}

impl FileLogger {
    pub fn new(directory: &Path) -> Arc<Self> {
        let _ = std::fs::create_dir_all(directory);
        let file_name = format!("4kvrc-{}.log", chrono::Local::now().format("%Y-%m-%d"));
        Arc::new(Self { path: directory.join(file_name), gate: Mutex::new(()) })
    }

    pub fn log_path(&self) -> &Path {
        &self.path
    }

    pub fn info(&self, message: impl AsRef<str>) {
        self.write("INFO", message.as_ref(), None);
    }

    pub fn warn(&self, message: impl AsRef<str>) {
        self.write("WARN", message.as_ref(), None);
    }

    pub fn error(&self, message: impl AsRef<str>, error: Option<&dyn std::fmt::Debug>) {
        self.write("ERROR", message.as_ref(), error);
    }

    fn write(&self, level: &str, message: &str, error: Option<&dyn std::fmt::Debug>) {
        let mut line = format!(
            "{} [{}] {}",
            chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f %:z"),
            level,
            message
        );
        if let Some(error) = error {
            line.push_str(&format!("\r\n{error:?}"));
        }
        line.push_str("\r\n");

        let _guard = self.gate.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        // ログ出力の失敗で録画を止めてはいけない。
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&self.path) {
            let _ = file.write_all(line.as_bytes());
        }
    }
}

/// `log` クレート (GPUI 内部) の警告以上をアプリのログへ流す。
struct LogBridge(Arc<FileLogger>);

impl log::Log for LogBridge {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
    }

    fn log(&self, record: &log::Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let message = format!("[{}] {}", record.target(), record.args());
        match record.level() {
            log::Level::Error => self.0.error(message, None),
            _ => self.0.warn(message),
        }
    }

    fn flush(&self) {}
}

pub fn install_log_bridge(logger: Arc<FileLogger>) {
    if log::set_boxed_logger(Box::new(LogBridge(logger))).is_ok() {
        log::set_max_level(log::LevelFilter::Warn);
    }
}
