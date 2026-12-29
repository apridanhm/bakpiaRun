use crate::config::Config;
use crate::worker::{Worker, WorkerStats};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::net::UnixStream;
use tokio::sync::{Mutex, OwnedSemaphorePermit, RwLock, Semaphore};

/// Lock-free atomic state handle for fast Idle-First scheduling and zero-lock telemetry
/// without acquiring any per-worker Mutex on the hot path.
#[derive(Clone)]
pub struct WorkerSlot {
    pub index: usize,
    pub worker: Arc<Mutex<Worker>>,
    pub stats: Arc<WorkerStats>,
    pub ipc_stream: Arc<Mutex<Option<UnixStream>>>,
    pub socket_path: Arc<str>,
}

/// Result returned when acquiring a worker from a `WorkerPool`.
/// Dropping `guard` decrements `in_flight` BEFORE returning the pool semaphore permit,
/// so the next queued request wakes up and immediately claims the just-freed worker.
pub struct SelectedWorker {
    pub index: usize,
    pub worker: Arc<Mutex<Worker>>,
    pub stats: Arc<WorkerStats>,
    pub guard: InFlightGuard,
    pub ipc_stream: Arc<Mutex<Option<UnixStream>>>,
    pub socket_path: Arc<str>,
    pub pid: u32,
}

/// RAII guard that decrements `in_flight` BEFORE dropping `_permit` (Rust executes
/// `Drop::drop(&mut self)` before dropping struct fields in declaration order).
pub struct InFlightGuard {
    stats: Arc<WorkerStats>,
    _permit: OwnedSemaphorePermit,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        self.stats.in_flight.fetch_sub(1, Ordering::AcqRel);
    }
}

pub struct WorkerPool {
    /// Each worker has its own fine-grained Mutex only touched during start/stop/restart.
    pub workers: Vec<Arc<Mutex<Worker>>>,
    pub slots: Vec<WorkerSlot>,
    pub config: Arc<Config>,
    /// Pool-level FIFO concurrency gate (`worker_count` permits).
    /// Prevents static pre-binding of queued requests to a busy worker (eliminating internal
    /// Head-of-Line Blocking) and guarantees `in_flight <= 1` under saturation so
    /// `graceful_recycle` drains immediately without waiting behind queued heavy requests.
    pub concurrency_sem: Arc<Semaphore>,
    current_index: AtomicUsize,
}

impl WorkerPool {
    pub fn new(worker_count: usize, config: &Config) -> Self {
        let mut workers = Vec::with_capacity(worker_count);
        let mut slots = Vec::with_capacity(worker_count);

        for i in 0..worker_count {
            let socket_path = config.get_worker_socket_path(i);
            let socket_arc: Arc<str> = Arc::from(socket_path.as_str());
            let worker = Worker::new(i, socket_path);
            let stats = worker.stats.clone();
            let ipc_stream = worker.ipc_stream.clone();
            let worker_arc = Arc::new(Mutex::new(worker));

            slots.push(WorkerSlot {
                index: i,
                worker: worker_arc.clone(),
                stats,
                ipc_stream,
                socket_path: socket_arc,
            });
            workers.push(worker_arc);
        }

        Self {
            workers,
            slots,
            config: Arc::new(config.clone()),
            concurrency_sem: Arc::new(Semaphore::new(worker_count.max(1))),
            current_index: AtomicUsize::new(0),
        }
    }

    pub async fn start_all(&mut self, config: &Config) -> Result<(), String> {
        self.config = Arc::new(config.clone());
        for worker_arc in &self.workers {
            let mut worker = worker_arc.lock().await;
            worker.start(config).await?;
        }
        Ok(())
    }

    pub async fn stop_all(&mut self) {
        for worker_arc in &self.workers {
            let mut worker = worker_arc.lock().await;
            worker.stop().await;
        }
    }

    /// Claims an idle non-draining worker using **Hot-First Idle Dispatch** (lock-free atomics)
    /// once the caller already holds a pool-level `OwnedSemaphorePermit`:
    /// 1. Fast-path: scans `0..len` so low-concurrency traffic (e.g., interactive browser browsing)
    ///    consistently reuses the hottest already-warmed worker (warm Laravel/Blade/OPcache/PDO +
    ///    CPU cache locality) instead of cold-warming all N workers one by one.
    /// 2. High-concurrency: concurrent callers atomically claim distinct idle workers (`0`, `1`,
    ///    `2`, ...) via `compare_exchange(0, 1)` with zero lock contention.
    /// 3. Fallback: if every non-draining worker briefly has `in_flight >= 1`, rotates via
    ///    `current_index` to spread least-loaded selection evenly.
    /// Returns `Err(permit)` only if every single worker in the pool is currently `draining`.
    pub fn try_claim_worker(
        &self,
        permit: OwnedSemaphorePermit,
    ) -> Result<SelectedWorker, OwnedSemaphorePermit> {
        let len = self.slots.len();
        if len == 0 {
            return Err(permit);
        }

        // Phase 1: Hot-First Idle scan (0..len) — reuses already-warm idle workers first
        for idx in 0..len {
            let slot = &self.slots[idx];

            if slot.stats.is_draining() {
                continue;
            }

            if slot
                .stats
                .in_flight
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return Ok(SelectedWorker {
                    index: idx,
                    worker: slot.worker.clone(),
                    stats: slot.stats.clone(),
                    guard: InFlightGuard {
                        stats: slot.stats.clone(),
                        _permit: permit,
                    },
                    ipc_stream: slot.ipc_stream.clone(),
                    socket_path: Arc::clone(&slot.socket_path),
                    pid: slot.stats.pid.load(Ordering::Acquire),
                });
            }
        }

        // Phase 2: All non-draining workers currently have >= 1 active request;
        // pick the least-loaded non-draining worker starting from rotating offset.
        let start = self.current_index.fetch_add(1, Ordering::Relaxed) % len;
        let mut best_idx: Option<usize> = None;
        let mut min_load = usize::MAX;

        for offset in 0..len {
            let idx = (start + offset) % len;
            let slot = &self.slots[idx];
            if slot.stats.is_draining() {
                continue;
            }
            let current_load = slot.stats.in_flight.load(Ordering::Acquire);
            if current_load < min_load {
                min_load = current_load;
                best_idx = Some(idx);
            }
        }

        if let Some(chosen) = best_idx {
            let slot = &self.slots[chosen];
            slot.stats.in_flight.fetch_add(1, Ordering::AcqRel);

            return Ok(SelectedWorker {
                index: chosen,
                worker: slot.worker.clone(),
                stats: slot.stats.clone(),
                guard: InFlightGuard {
                    stats: slot.stats.clone(),
                    _permit: permit,
                },
                ipc_stream: slot.ipc_stream.clone(),
                socket_path: Arc::clone(&slot.socket_path),
                pid: slot.stats.pid.load(Ordering::Acquire),
            });
        }

        // Every worker in the pool is currently draining; return permit so caller can briefly wait
        Err(permit)
    }

    /// Acquires a worker from `pool_arc` with pool-level FIFO queueing and deadline enforcement.
    /// Returns `Ok((SelectedWorker, Arc<Config>))` or `Err(reason)` on timeout/shutdown.
    pub async fn acquire_worker(
        pool_arc: &Arc<RwLock<WorkerPool>>,
    ) -> Result<(SelectedWorker, Arc<Config>, std::time::Instant), &'static str> {
        let (sem, pool_config) = {
            let pool = pool_arc.read().await;
            (pool.concurrency_sem.clone(), Arc::clone(&pool.config))
        };

        let start = std::time::Instant::now();
        let timeout_duration = std::time::Duration::from_millis(pool_config.php.timeout_ms);
        let deadline = tokio::time::Instant::now() + timeout_duration;

        let mut permit = match tokio::time::timeout_at(deadline, sem.acquire_owned()).await {
            Ok(Ok(p)) => p,
            Ok(Err(_)) => return Err("pool_closed"),
            Err(_) => return Err("queue_timeout"),
        };

        loop {
            let claim_res = {
                let pool = pool_arc.read().await;
                pool.try_claim_worker(permit)
            };
            match claim_res {
                Ok(selected) => return Ok((selected, pool_config, start)),
                Err(returned_permit) => {
                    permit = returned_permit;
                    if tokio::time::Instant::now() >= deadline {
                        return Err("queue_timeout");
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
            }
        }
    }

    /// True Zero-Downtime Rolling Reload WITHOUT holding `RwLock<WorkerPool>` write lock
    /// during multi-second worker restarts!
    pub async fn reload_pool(
        pool_arc: &Arc<RwLock<WorkerPool>>,
        config: &Config,
    ) -> Result<(), String> {
        println!("[Reload] Starting zero-downtime rolling reload of workers...");

        let new_count = config.php.worker_count.max(1);
        let delay_ms = config.php.rolling_restart_delay_ms;

        // 1. Update pool config and scale UP if needed (brief write lock only)
        let (old_count, common_slots) = {
            let mut pool = pool_arc.write().await;
            pool.config = Arc::new(config.clone());
            let old_count = pool.workers.len();

            if new_count > old_count {
                println!("[Reload] Scaling up workers: {} → {}", old_count, new_count);
                for i in old_count..new_count {
                    let socket_path = config.get_worker_socket_path(i);
                    let socket_arc: Arc<str> = Arc::from(socket_path.as_str());
                    let mut worker = Worker::new(i, socket_path);
                    worker.start(config).await?;
                    let stats = worker.stats.clone();
                    let ipc_stream = worker.ipc_stream.clone();
                    let worker_arc = Arc::new(Mutex::new(worker));

                    pool.slots.push(WorkerSlot {
                        index: i,
                        worker: worker_arc.clone(),
                        stats,
                        ipc_stream,
                        socket_path: socket_arc,
                    });
                    pool.workers.push(worker_arc);
                }
                pool.concurrency_sem.add_permits(new_count - old_count);
            }

            let common_count = old_count.min(new_count);
            let mut to_recycle = Vec::with_capacity(common_count);
            for i in 0..common_count {
                let new_sock = config.get_worker_socket_path(i);
                pool.slots[i].socket_path = Arc::from(new_sock.as_str());
                to_recycle.push((i, pool.slots[i].worker.clone(), pool.slots[i].stats.clone(), new_sock));
            }
            (old_count, to_recycle)
        };

        // 2. Gracefully recycle existing workers ONE BY ONE without holding pool lock!
        let common_len = common_slots.len();
        for (pos, (idx, worker_arc, stats, new_sock)) in common_slots.into_iter().enumerate() {
            {
                let mut w = worker_arc.lock().await;
                w.socket_path = new_sock;
            }
            Worker::graceful_recycle_slot(worker_arc, stats, idx, config, false).await?;
            if delay_ms > 0 && pos + 1 < common_len {
                tokio::time::sleep(tokio::time::Duration::from_millis(delay_ms)).await;
            }
        }

        // 3. Scale DOWN excess workers gracefully if worker_count decreased
        if new_count < old_count {
            println!("[Reload] Scaling down workers: {} → {}", old_count, new_count);
            let excess_slots = {
                let mut pool = pool_arc.write().await;
                let drained_slots = pool.slots.split_off(new_count);
                pool.workers.truncate(new_count);
                pool.concurrency_sem = Arc::new(Semaphore::new(new_count));
                drained_slots
            };

            for slot in excess_slots {
                slot.stats.draining.store(true, Ordering::Release);
                let mut waited = 0u64;
                while slot.stats.active_requests() > 0 && waited < 2000 {
                    tokio::time::sleep(tokio::time::Duration::from_millis(10)).await;
                    waited += 10;
                }
                let mut worker = slot.worker.lock().await;
                worker.stop().await;
            }
        }

        let active_len = pool_arc.read().await.workers.len();
        println!(
            "[Reload] Zero-downtime rolling reload complete! {} workers active",
            active_len
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    fn test_config(worker_count: usize) -> Config {
        serde_yaml::from_str(&format!(
            r#"
server:
  host: "127.0.0.1"
  port: 8080
  https_port: 8443
  tls:
    enabled: false
    cert_path: ""
    key_path: ""
php:
  docroot: "/tmp"
  worker_path: "/tmp/worker.php"
  worker_count: {wc}
  memory_limit_mb: 128
  max_requests: 100
  timeout_ms: 5000
socket:
  directory: "/tmp/bakpia_test_sem"
logging:
  access_log_enabled: false
  access_log: ""
  error_log_enabled: false
  error_log: ""
rate_limit:
  enabled: false
  requests_per_minute: 60
  burst_size: 10
security:
  x_content_type_options: true
  x_xss_protection: true
compression:
  enabled: false
  min_size_bytes: 1024
  level: 6
pools:
  - name: "heavy"
    worker_count: {wc}
    patterns: ["/*"]
queue:
  enabled: false
db_proxy:
  enabled: false
  target:
    host: "127.0.0.1"
    port: 3306
    username: ""
    password: ""
    database: ""
  pool:
    min_connections: 1
    max_connections: 2
"#,
            wc = worker_count
        ))
        .unwrap()
    }

    #[tokio::test]
    async fn test_pool_semaphore_prevents_overbinding_and_reuses_freed_worker() {
        let cfg = test_config(2);
        let pool_arc = Arc::new(RwLock::new(WorkerPool::new(2, &cfg)));

        let (w1, _, _) = WorkerPool::acquire_worker(&pool_arc).await.unwrap();
        let (w2, _, _) = WorkerPool::acquire_worker(&pool_arc).await.unwrap();
        assert_ne!(w1.index, w2.index);
        assert_eq!(w1.stats.active_requests(), 1);
        assert_eq!(w2.stats.active_requests(), 1);

        // 3rd concurrent request queues on the pool semaphore rather than pre-binding to busy workers
        let sem = pool_arc.read().await.concurrency_sem.clone();
        assert!(sem.try_acquire_owned().is_err());

        // Dropping w1 decrements in_flight BEFORE returning the permit, so w3 immediately claims w1's slot
        let freed_idx = w1.index;
        drop(w1);

        let (w3, _, _) = WorkerPool::acquire_worker(&pool_arc).await.unwrap();
        assert_eq!(w3.index, freed_idx);
        assert_eq!(w3.stats.active_requests(), 1);
    }

    #[tokio::test]
    async fn test_lock_free_telemetry_never_blocks_when_worker_mutex_is_held() {
        let cfg = test_config(2);
        let pool = WorkerPool::new(2, &cfg);

        // Simulate worker #0 holding its Mutex<Worker> for a long graceful_recycle stop/start
        let _held_guard = pool.slots[0].worker.lock().await;
        pool.slots[0].stats.draining.store(true, Ordering::Release);
        pool.slots[0].stats.requests_handled.store(42, Ordering::Relaxed);

        // Telemetry reads complete immediately with ZERO contention on Mutex<Worker>
        assert!(pool.slots[0].stats.is_draining());
        assert_eq!(pool.slots[0].stats.requests_handled(), 42);

        // Scheduler skips draining worker #0 and picks non-draining worker #1
        let permit = pool.concurrency_sem.clone().acquire_owned().await.unwrap();
        let selected = pool.try_claim_worker(permit).ok().expect("worker #1 available");
        assert_eq!(selected.index, 1);
    }

    #[tokio::test]
    async fn test_hot_first_idle_dispatch_reuses_warm_worker() {
        let cfg = test_config(4);
        let pool_arc = Arc::new(RwLock::new(WorkerPool::new(4, &cfg)));

        // Sequential requests reuse hot worker #0 instead of cold-warming workers #1..#3
        for _ in 0..3 {
            let (w, _, _) = WorkerPool::acquire_worker(&pool_arc).await.unwrap();
            assert_eq!(w.index, 0);
        }

        // Concurrent requests fan out cleanly across workers #0, #1, #2
        let (w0, _, _) = WorkerPool::acquire_worker(&pool_arc).await.unwrap();
        let (w1, _, _) = WorkerPool::acquire_worker(&pool_arc).await.unwrap();
        let (w2, _, _) = WorkerPool::acquire_worker(&pool_arc).await.unwrap();
        assert_eq!(w0.index, 0);
        assert_eq!(w1.index, 1);
        assert_eq!(w2.index, 2);
    }
}
