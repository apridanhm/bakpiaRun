use chrono::Local;
use std::fs::OpenOptions;
use std::io::{BufWriter, Write};
use std::sync::mpsc::{self, SyncSender, TryRecvError};
use std::thread;

const LOG_CHANNEL_CAPACITY: usize = 8192;
const LOG_BUFFER_BYTES: usize = 32 * 1024;

enum LogTarget {
    Stdout,
    Stderr,
    BufferedChannel(SyncSender<String>),
}

pub struct Logger {
    access_enabled: bool,
    access_target: Option<LogTarget>,
    error_enabled: bool,
    error_target: Option<LogTarget>,
}

impl Logger {
    fn open_target(path: &str, label: &str) -> Option<LogTarget> {
        match path.trim() {
            "/dev/stdout" | "stdout" => Some(LogTarget::Stdout),
            "/dev/stderr" | "stderr" => Some(LogTarget::Stderr),
            file_path => {
                if let Some(parent) = std::path::Path::new(file_path).parent() {
                    if !parent.as_os_str().is_empty() {
                        let _ = std::fs::create_dir_all(parent);
                    }
                }
                match OpenOptions::new().create(true).append(true).open(file_path) {
                    Ok(file) => {
                        let (tx, rx) = mpsc::sync_channel::<String>(LOG_CHANNEL_CAPACITY);
                        let thread_name = format!("bakpiarun-{}-logger", label);
                        let _ = thread::Builder::new().name(thread_name).spawn(move || {
                            let mut writer = BufWriter::with_capacity(LOG_BUFFER_BYTES, file);
                            while let Ok(first_line) = rx.recv() {
                                let _ = writer.write_all(first_line.as_bytes());
                                // Drain all immediately queued log lines in one batch before flushing
                                let mut drained = 0usize;
                                while drained < 256 {
                                    match rx.try_recv() {
                                        Ok(next_line) => {
                                            let _ = writer.write_all(next_line.as_bytes());
                                            drained += 1;
                                        }
                                        Err(TryRecvError::Empty) => break,
                                        Err(TryRecvError::Disconnected) => {
                                            let _ = writer.flush();
                                            return;
                                        }
                                    }
                                }
                                let _ = writer.flush();
                            }
                            let _ = writer.flush();
                        });
                        Some(LogTarget::BufferedChannel(tx))
                    }
                    Err(e) => {
                        eprintln!("[Logger] Failed to open {} log {}: {}", label, file_path, e);
                        None
                    }
                }
            }
        }
    }

    pub fn new(
        access_enabled: bool,
        access_path: &str,
        error_enabled: bool,
        error_path: &str,
    ) -> Self {
        let access_target = if access_enabled {
            Self::open_target(access_path, "access")
        } else {
            None
        };

        let error_target = if error_enabled {
            Self::open_target(error_path, "error")
        } else {
            None
        };

        Self {
            access_enabled,
            access_target,
            error_enabled,
            error_target,
        }
    }

    fn write_line(target: &LogTarget, line: String) {
        match target {
            LogTarget::Stdout => print!("{}", line),
            LogTarget::Stderr => eprint!("{}", line),
            LogTarget::BufferedChannel(tx) => {
                // Non-blocking send: never stall Tokio worker threads if disk I/O is slow
                let _ = tx.try_send(line);
            }
        }
    }

    pub fn log_access(&self, ip: &str, method: &str, uri: &str, status: u16, duration_ms: u64) {
        if !self.access_enabled {
            return;
        }

        if let Some(target) = &self.access_target {
            let timestamp = Local::now().format("%d/%b/%Y:%H:%M:%S %z");
            let log_line = format!(
                "[{}] {} {} {} {} {}ms\n",
                timestamp, ip, method, uri, status, duration_ms
            );
            Self::write_line(target, log_line);
        }
    }

    pub fn log_error(&self, level: &str, message: &str) {
        if !self.error_enabled {
            return;
        }

        if let Some(target) = &self.error_target {
            let timestamp = Local::now().format("%d/%b/%Y:%H:%M:%S %z");
            let log_line = format!(
                "[{}] [{}] {}\n",
                timestamp,
                level.to_uppercase(),
                message
            );
            Self::write_line(target, log_line);
        }
    }
}
