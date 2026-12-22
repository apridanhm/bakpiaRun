use crate::anti_oom::read_process_proc_status;
use crate::config::Config;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use tokio::sync::Mutex;
use tokio::time::{sleep, Duration};

/// Lock-free atomic telemetry and lifecycle state shared between `Worker`, `WorkerSlot`,
/// `health_handler`, `metrics_handler`, and `AntiOomEngine`.
/// Reading `/health` or `/metrics` never needs to lock `Mutex<Worker>`.
#[derive(Default)]
pub struct WorkerStats {
    pub pid: AtomicU32,
    pub alive: AtomicBool,
    pub draining: AtomicBool,
    pub in_flight: AtomicUsize,
    pub requests_handled: AtomicU64,
    pub recycle_count: AtomicU64,
    pub last_memory: AtomicU64,
    pub last_peak: AtomicU64,
    pub rss_bytes: AtomicU64,
    pub hwm_bytes: AtomicU64,
}

impl WorkerStats {
    pub fn pid_opt(&self) -> Option<u32> {
        let p = self.pid.load(Ordering::Acquire);
        if p == 0 { None } else { Some(p) }
    }

    pub fn is_alive(&self) -> bool {
        self.alive.load(Ordering::Acquire)
    }

    pub fn is_draining(&self) -> bool {
        self.draining.load(Ordering::Acquire)
    }

    pub fn active_requests(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    pub fn requests_handled(&self) -> u64 {
        self.requests_handled.load(Ordering::Relaxed)
    }

    pub fn recycle_count(&self) -> u64 {
        self.recycle_count.load(Ordering::Relaxed)
    }

    pub fn last_memory(&self) -> u64 {
        self.last_memory.load(Ordering::Relaxed)
    }

    pub fn last_peak(&self) -> u64 {
        self.last_peak.load(Ordering::Relaxed)
    }

    pub fn rss_bytes(&self) -> u64 {
        self.rss_bytes.load(Ordering::Relaxed)
    }

    pub fn hwm_bytes(&self) -> u64 {
        self.hwm_bytes.load(Ordering::Relaxed)
    }

    /// Reads `/proc/[pid]/status` using the atomic PID without holding any Mutex.
    pub fn refresh_proc_memory(&self) {
        if let Some(pid) = self.pid_opt() {
            if let Some(proc_mem) = read_process_proc_status(pid) {
                self.rss_bytes.store(proc_mem.vm_rss_bytes, Ordering::Relaxed);
                self.hwm_bytes.store(proc_mem.vm_hwm_bytes, Ordering::Relaxed);
            }
        }
    }

    /// Lock-free hot-path stats update after a PHP request completes.
    /// Avoids `/proc/[pid]/status` syscalls on fast requests (Anti-OOM Engine refreshes
    /// `/proc` periodically in the background; we only sample inline on memory spikes).
    pub fn record_request(&self, memory: u64, peak: u64, config: &Config) -> u64 {
        let count = self.requests_handled.fetch_add(1, Ordering::Relaxed) + 1;
        self.last_memory.store(memory, Ordering::Relaxed);
        self.last_peak.store(peak, Ordering::Relaxed);

        let threshold_trigger = (config.php.memory_limit_mb * 1024 * 1024) * 3 / 4;
        if peak >= threshold_trigger || memory >= threshold_trigger {
            self.refresh_proc_memory();
        }
        count
    }

    /// Lock-free evaluation of whether this worker should be proactively recycled based on:
    /// 1. `/proc/[pid]/status` `VmRSS` exceeding `worker_threshold_percent` of `memory_limit_mb`
    /// 2. PHP `memory_get_peak_usage(true)` or `memory_get_usage(true)` exceeding threshold
    /// 3. `requests_handled` reaching `max_requests`
    pub fn should_restart(&self, index: usize, config: &Config) -> Option<String> {
        if !config.anti_oom.enabled {
            return None;
        }

        let limit_bytes = config.php.memory_limit_mb * 1024 * 1024;
        let threshold_pct = config.anti_oom.worker_threshold_percent.clamp(1, 100);
        let threshold_bytes = (limit_bytes * threshold_pct) / 100;
        let pid = self.pid_opt();

        // 1. Check OS-level VmRSS from /proc/[pid]/status
        let rss = self.rss_bytes();
        if rss > threshold_bytes {
            return Some(format!(
                "Worker #{} (PID {:?}): /proc/[pid]/status VmRSS exceeded threshold ({} MB > {} MB [{}% of {} MB])",
                index,
                pid,
                rss / 1024 / 1024,
                threshold_bytes / 1024 / 1024,
                threshold_pct,
                config.php.memory_limit_mb
            ));
        }

        // 2. Check PHP peak / current memory reported via UDS IPC
        let observed_php_mem = self.last_memory().max(self.last_peak());
        if observed_php_mem > threshold_bytes {
            return Some(format!(
                "Worker #{} (PID {:?}): PHP memory threshold exceeded ({} MB > {} MB [{}% of {} MB])",
                index,
                pid,
                observed_php_mem / 1024 / 1024,
                threshold_bytes / 1024 / 1024,
                threshold_pct,
                config.php.memory_limit_mb
            ));
        }

        // 3. Check max_requests lifecycle limit
        let reqs = self.requests_handled();
        if reqs >= config.php.max_requests {
            return Some(format!(
                "Worker #{} (PID {:?}): Max requests reached ({} >= {})",
                index, pid, reqs, config.php.max_requests
            ));
        }

        None
    }
}

/// Ensures `draining` flag is always cleared when recycling finishes or is aborted.
struct DrainingResetGuard(Arc<WorkerStats>);

impl Drop for DrainingResetGuard {
    fn drop(&mut self) {
        self.0.draining.store(false, Ordering::Release);
    }
}

pub struct Worker {
    pub index: usize,
    pub process: Option<Child>,
    pub pid: Option<u32>,
    pub socket_path: String,
    /// Shared lock-free atomic stats & flags
    pub stats: Arc<WorkerStats>,
    /// Dedicated persistent keep-alive Unix Domain Socket stream to this PHP worker
    pub ipc_stream: Arc<Mutex<Option<UnixStream>>>,
}

impl Worker {
    pub fn new(index: usize, socket_path: String) -> Self {
        Self {
            index,
            process: None,
            pid: None,
            socket_path,
            stats: Arc::new(WorkerStats::default()),
            ipc_stream: Arc::new(Mutex::new(None)),
        }
    }

    pub async fn start(&mut self, config: &Config) -> Result<(), String> {
        println!("[Supervisor] Starting PHP worker #{}...", self.index);

        // Drop any stale keep-alive UDS stream before unlinking old socket
        {
            let mut stream_guard = self.ipc_stream.lock().await;
            *stream_guard = None;
        }
        let _ = std::fs::remove_file(&self.socket_path);

        let timeout_sec = (config.php.timeout_ms as f64 / 1000.0).max(1.0);
        let connect_host = if config.server.host == "0.0.0.0" {
            "127.0.0.1"
        } else {
            &config.server.host
        };
        let base_url = format!("http://{}:{}", connect_host, config.server.port);

        let mut cmd = Command::new(&config.php.binary_path);
        // Anti-PHP2Shell & Hardening INI flags
        cmd.arg("-d").arg("allow_url_include=0");
        if !config.php.disable_functions.trim().is_empty() {
            cmd.arg("-d")
                .arg(format!("disable_functions={}", config.php.disable_functions));
        }
        if config.php.open_basedir_docroot {
            let worker_dir = std::path::Path::new(&config.php.worker_path)
                .parent()
                .and_then(|p| p.to_str())
                .unwrap_or(&config.php.docroot);

            let mut allowed_paths = vec![
                config.php.docroot.clone(),
                worker_dir.to_string(),
                config.socket.directory.clone(),
                config.php.upload_tmp_dir.clone(),
                "/tmp".to_string(),
            ];

            // Always allow BakpiaRun's own `lib/` directory (sibling of `src-worker/`) for BakpiaLaravelBridge & BakpiaQueue
            if let Some(bakpia_root) = std::path::Path::new(worker_dir).parent() {
                let bakpia_lib = bakpia_root.join("lib");
                if bakpia_lib.exists() {
                    if let Some(s) = bakpia_lib.to_str() {
                        allowed_paths.push(s.to_string());
                    }
                }
            }

            if let Some(parent) = std::path::Path::new(&config.php.docroot).parent() {
                let lib_path = parent.join("lib");
                if lib_path.exists() {
                    if let Some(s) = lib_path.to_str() {
                        allowed_paths.push(s.to_string());
                    }
                }

                // Auto-detect modern PHP framework root (Laravel, Symfony, CI4, Composer)
                let is_framework_root = parent.join("vendor").exists()
                    || parent.join("composer.json").exists()
                    || parent.join("artisan").exists()
                    || parent.join("spark").exists();
                let parent_str = parent.to_str().unwrap_or("");
                let unsafe_system_root = matches!(
                    parent_str,
                    "" | "/" | "/etc" | "/var" | "/usr" | "/root" | "/home"
                );
                if is_framework_root && !unsafe_system_root {
                    allowed_paths.push(parent_str.to_string());
                }
            }

            for extra in &config.php.open_basedir_extra_paths {
                if !extra.trim().is_empty() {
                    allowed_paths.push(extra.trim().to_string());
                }
            }

            let open_basedir = allowed_paths.join(":");
            cmd.arg("-d").arg(format!("open_basedir={}", open_basedir));
        }

        cmd.arg(&config.php.worker_path)
            .current_dir(&config.php.docroot)
            .env("BAKPIARUN_SOCKET_PATH", &self.socket_path)
            .env("BAKPIARUN_TIMEOUT_SEC", timeout_sec.to_string())
            .env("BAKPIARUN_MAX_PAYLOAD_MB", config.php.max_payload_mb.to_string())
            .env("BAKPIARUN_SERVER_HOST", &config.server.host)
            .env("BAKPIARUN_SERVER_PORT", config.server.port.to_string())
            .env("BAKPIARUN_BASE_URL", &base_url)
            .env("BAKPIARUN_LOG_LEVEL", &config.logging.level);

        if let Some(ref token) = config.server.admin_token {
            cmd.env("BAKPIARUN_ADMIN_TOKEN", token);
        }

        let child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn worker #{}: {}", self.index, e))?;

        let new_pid = child.id();
        self.pid = new_pid;
        self.process = Some(child);
        self.stats.requests_handled.store(0, Ordering::Release);
        self.stats.last_memory.store(0, Ordering::Release);
        self.stats.last_peak.store(0, Ordering::Release);

        println!(
            "[Supervisor] PHP worker #{} started (PID: {:?}, Socket: {})",
            self.index, self.pid, self.socket_path
        );

        // Wait until socket is ready or up to worker_startup_delay_ms
        let max_wait_ms = config.php.worker_startup_delay_ms;
        let mut waited_ms = 0;
        while waited_ms < max_wait_ms {
            if std::path::Path::new(&self.socket_path).exists() {
                break;
            }
            sleep(Duration::from_millis(5)).await;
            waited_ms += 5;
        }

        // Publish PID and alive status AFTER socket is ready for connections
        self.stats.pid.store(new_pid.unwrap_or(0), Ordering::Release);
        self.stats.alive.store(true, Ordering::Release);
        self.stats.refresh_proc_memory();
        Ok(())
    }

    pub async fn stop(&mut self) {
        self.stats.alive.store(false, Ordering::Release);

        // Close keep-alive UDS stream first so PHP worker breaks out of stream_select cleanly
        {
            let mut stream_guard = self.ipc_stream.lock().await;
            *stream_guard = None;
        }

        if let Some(mut child) = self.process.take() {
            println!(
                "[Supervisor] Stopping PHP worker #{} (PID: {:?})...",
                self.index, self.pid
            );

            if let Err(e) = child.kill().await {
                eprintln!("[Supervisor] Error killing worker #{}: {}", self.index, e);
            }

            let _ = child.wait().await;
            self.pid = None;
            self.stats.pid.store(0, Ordering::Release);
            self.stats.rss_bytes.store(0, Ordering::Release);
            self.stats.hwm_bytes.store(0, Ordering::Release);
            println!("[Supervisor] PHP worker #{} stopped", self.index);
        }
    }

    /// Non-blocking Graceful Worker Recycling:
    /// 1. Atomically marks worker as `draining = true` (unless caller already marked it).
    /// 2. Waits for any active in-flight request (`in_flight` atomic counter) to finish
    ///    **WITHOUT holding `Mutex<Worker>`** so nothing blocks while draining.
    /// 3. Acquires `Mutex<Worker>` only for the brief `stop` -> `start` swap, then clears `draining`.
    pub async fn graceful_recycle_slot(
        worker_arc: Arc<Mutex<Worker>>,
        stats: Arc<WorkerStats>,
        index: usize,
        config: &Config,
        already_marked_draining: bool,
    ) -> Result<(), String> {
        if !already_marked_draining && stats.draining.swap(true, Ordering::AcqRel) {
            return Ok(());
        }
        let _reset_guard = DrainingResetGuard(stats.clone());

        println!(
            "[Anti-OOM] Gracefully recycling worker #{} (PID: {:?}, active_requests: {})...",
            index,
            stats.pid_opt(),
            stats.active_requests()
        );

        // Wait OUTSIDE worker mutex so telemetry and other tasks are never stalled
        let mut waited_ms = 0u64;
        while stats.active_requests() > 0 && waited_ms < 2000 {
            sleep(Duration::from_millis(10)).await;
            waited_ms += 10;
        }

        let mut worker = worker_arc.lock().await;
        worker.stop().await;
        stats.recycle_count.fetch_add(1, Ordering::AcqRel);
        worker.start(config).await
    }

    pub async fn check_health(&mut self) -> bool {
        if let Some(ref mut child) = self.process {
            match child.try_wait() {
                Ok(Some(status)) => {
                    println!("[Supervisor] Worker #{} exited: {}", self.index, status);
                    self.pid = None;
                    self.stats.pid.store(0, Ordering::Release);
                    self.stats.alive.store(false, Ordering::Release);
                    false
                }
                Ok(None) => {
                    self.stats.alive.store(true, Ordering::Release);
                    true
                }
                Err(e) => {
                    eprintln!("[Supervisor] Error checking worker #{}: {}", self.index, e);
                    self.stats.alive.store(false, Ordering::Release);
                    false
                }
            }
        } else {
            self.stats.alive.store(false, Ordering::Release);
            false
        }
    }

    pub async fn ensure_running(&mut self, config: &Config) -> Result<(), String> {
        if !self.check_health().await {
            println!("[Supervisor] Worker #{} is dead, restarting...", self.index);
            self.stop().await;
            self.start(config).await?;
        }
        Ok(())
    }
}
