use serde::Serialize;
use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Instant;

const RING_CAPACITY: usize = 4096;

/// Standard HTTP latency buckets in milliseconds for Prometheus histograms
pub const LATENCY_BUCKETS_MS: [f64; 11] = [
    1.0, 2.5, 5.0, 10.0, 25.0, 50.0, 100.0, 250.0, 500.0, 1000.0, 5000.0,
];

#[derive(Debug, Clone, Serialize)]
pub struct LatencySummary {
    pub samples: usize,
    pub avg_ms: f64,
    pub p50_ms: f64,
    pub p95_ms: f64,
    pub p99_ms: f64,
    pub max_ms: f64,
}

impl Default for LatencySummary {
    fn default() -> Self {
        Self {
            samples: 0,
            avg_ms: 0.0,
            p50_ms: 0.0,
            p95_ms: 0.0,
            p99_ms: 0.0,
            max_ms: 0.0,
        }
    }
}

/// Lock-free snapshot of a pool's metrics taken under a brief per-pool lock so
/// percentile sorting (`sort_unstable`) always runs completely outside any lock.
#[derive(Debug, Clone)]
pub struct PoolMetricsSnapshot {
    pub requests: u64,
    pub errors: u64,
    pub duration_sum_ms: f64,
    pub bucket_counts: [u64; 11],
    ring_us: Vec<u64>,
}

impl PoolMetricsSnapshot {
    pub fn empty() -> Self {
        Self {
            requests: 0,
            errors: 0,
            duration_sum_ms: 0.0,
            bucket_counts: [0; 11],
            ring_us: Vec::new(),
        }
    }

    pub fn summary(&self) -> LatencySummary {
        if self.ring_us.is_empty() {
            return LatencySummary::default();
        }

        let mut sorted = self.ring_us.clone();
        sorted.sort_unstable();
        let n = sorted.len();
        let sum_us: u128 = sorted.iter().map(|&v| v as u128).sum();
        let avg_ms = (sum_us as f64 / n as f64) / 1000.0;

        let p50_ms = percentile_us(&sorted, 0.50) / 1000.0;
        let p95_ms = percentile_us(&sorted, 0.95) / 1000.0;
        let p99_ms = percentile_us(&sorted, 0.99) / 1000.0;
        let max_ms = (*sorted.last().unwrap_or(&0) as f64) / 1000.0;

        LatencySummary {
            samples: n,
            avg_ms: round2(avg_ms),
            p50_ms: round2(p50_ms),
            p95_ms: round2(p95_ms),
            p99_ms: round2(p99_ms),
            max_ms: round2(max_ms),
        }
    }
}

#[derive(Debug, Clone)]
pub struct PoolMetrics {
    pub requests: u64,
    pub errors: u64,
    /// Circular ring buffer of recent request durations in microseconds (O(1) zero-alloc updates)
    ring_us: Vec<u64>,
    write_pos: usize,
    /// Cumulative sum of all request durations in milliseconds (for Prometheus `_sum`)
    pub duration_sum_ms: f64,
    /// Cumulative counts per Prometheus `le` bucket
    pub bucket_counts: [u64; 11],
}

impl PoolMetrics {
    pub fn new() -> Self {
        Self {
            requests: 0,
            errors: 0,
            ring_us: Vec::with_capacity(RING_CAPACITY),
            write_pos: 0,
            duration_sum_ms: 0.0,
            bucket_counts: [0; 11],
        }
    }

    pub fn record_latency(&mut self, duration_us: u64) {
        self.requests += 1;
        let duration_ms = (duration_us as f64) / 1000.0;
        self.duration_sum_ms += duration_ms;

        for (i, &bound_ms) in LATENCY_BUCKETS_MS.iter().enumerate() {
            if duration_ms <= bound_ms {
                self.bucket_counts[i] += 1;
            }
        }

        if self.ring_us.len() < RING_CAPACITY {
            self.ring_us.push(duration_us);
        } else {
            self.ring_us[self.write_pos] = duration_us;
        }
        self.write_pos = (self.write_pos + 1) % RING_CAPACITY;
    }

    pub fn record_error(&mut self, duration_us: u64) {
        self.errors += 1;
        self.record_latency(duration_us);
    }

    pub fn snapshot(&self) -> PoolMetricsSnapshot {
        PoolMetricsSnapshot {
            requests: self.requests,
            errors: self.errors,
            duration_sum_ms: self.duration_sum_ms,
            bucket_counts: self.bucket_counts,
            ring_us: self.ring_us.clone(),
        }
    }
}

fn percentile_us(sorted: &[u64], quantile: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = ((sorted.len() as f64 - 1.0) * quantile).round() as usize;
    sorted[idx.min(sorted.len() - 1)] as f64
}

fn round2(val: f64) -> f64 {
    (val * 100.0).round() / 100.0
}

/// Sharded per-pool metrics store:
/// - `total_requests` / `total_errors` use lock-free atomics.
/// - Each workload pool (`fast`, `heavy`, ...) has its own fine-grained Mutex so heavy
///   pool recording or `/health` percentile sorting never contends with fast pool traffic.
pub struct Metrics {
    total_requests: AtomicU64,
    total_errors: AtomicU64,
    start_time: Instant,
    pools: RwLock<HashMap<String, Arc<Mutex<PoolMetrics>>>>,
}

impl Metrics {
    pub fn new(_worker_count: usize) -> Self {
        Self {
            total_requests: AtomicU64::new(0),
            total_errors: AtomicU64::new(0),
            start_time: Instant::now(),
            pools: RwLock::new(HashMap::new()),
        }
    }

    fn get_or_create_pool(&self, pool_name: &str) -> Arc<Mutex<PoolMetrics>> {
        if let Ok(guard) = self.pools.read() {
            if let Some(entry) = guard.get(pool_name) {
                return entry.clone();
            }
        }
        let mut guard = self.pools.write().unwrap_or_else(|e| e.into_inner());
        guard
            .entry(pool_name.to_string())
            .or_insert_with(|| Arc::new(Mutex::new(PoolMetrics::new())))
            .clone()
    }

    pub fn record_pool_request(&self, pool_name: &str, duration_us: u64) {
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        let pool_metrics = self.get_or_create_pool(pool_name);
        let mut guard = pool_metrics.lock().unwrap_or_else(|e| e.into_inner());
        guard.record_latency(duration_us);
    }

    pub fn record_pool_error(&self, pool_name: &str, duration_us: u64) {
        self.total_requests.fetch_add(1, Ordering::Relaxed);
        self.total_errors.fetch_add(1, Ordering::Relaxed);
        let pool_metrics = self.get_or_create_pool(pool_name);
        let mut guard = pool_metrics.lock().unwrap_or_else(|e| e.into_inner());
        guard.record_error(duration_us);
    }

    pub fn total_requests(&self) -> u64 {
        self.total_requests.load(Ordering::Relaxed)
    }

    pub fn total_errors(&self) -> u64 {
        self.total_errors.load(Ordering::Relaxed)
    }

    pub fn uptime_seconds(&self) -> u64 {
        self.start_time.elapsed().as_secs()
    }

    pub fn snapshot_pool(&self, pool_name: &str) -> PoolMetricsSnapshot {
        let pool_arc = {
            let guard = self.pools.read().unwrap_or_else(|e| e.into_inner());
            guard.get(pool_name).cloned()
        };
        match pool_arc {
            Some(arc) => {
                let guard = arc.lock().unwrap_or_else(|e| e.into_inner());
                guard.snapshot()
            }
            None => PoolMetricsSnapshot::empty(),
        }
    }
}
