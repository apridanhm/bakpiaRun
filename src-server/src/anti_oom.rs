use serde::Serialize;
use std::fs;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, RwLock};

use crate::config::Config;
use crate::pool_manager::PoolManager;
use crate::worker::{Worker, WorkerStats};

/// Memory telemetry of an individual Linux process read from `/proc/[pid]/status`
#[derive(Debug, Clone, Default, Serialize)]
pub struct ProcMemoryStatus {
    pub pid: u32,
    /// Resident Set Size (actual physical RAM used by process in bytes)
    pub vm_rss_bytes: u64,
    /// High Water Mark (peak physical RAM used by process in bytes)
    pub vm_hwm_bytes: u64,
    /// Virtual Memory Size in bytes
    pub vm_size_bytes: u64,
}

/// Container / Host aggregate memory telemetry read from `cgroups v2` (with fallback to cgroup v1 / `/proc/meminfo`)
#[derive(Debug, Clone, Default, Serialize)]
pub struct CgroupMemoryStatus {
    /// Source of telemetry: "cgroup_v2", "cgroup_v1", or "proc_meminfo"
    pub source: String,
    /// Current aggregate memory usage in bytes
    pub current_bytes: u64,
    /// Maximum allowed memory limit in bytes (0 if unlimited)
    pub max_bytes: u64,
    /// Percentage of memory limit currently used (0.0 - 100.0)
    pub usage_percent: f64,
}

/// Reads `/proc/[pid]/status` on Linux to extract `VmRSS`, `VmHWM`, and `VmSize`.
pub fn read_process_proc_status(pid: u32) -> Option<ProcMemoryStatus> {
    let path = format!("/proc/{}/status", pid);
    let content = fs::read_to_string(&path).ok()?;

    let mut status = ProcMemoryStatus {
        pid,
        ..Default::default()
    };

    for line in content.lines() {
        if let Some(val) = line.strip_prefix("VmRSS:") {
            status.vm_rss_bytes = parse_kb_line(val);
        } else if let Some(val) = line.strip_prefix("VmHWM:") {
            status.vm_hwm_bytes = parse_kb_line(val);
        } else if let Some(val) = line.strip_prefix("VmSize:") {
            status.vm_size_bytes = parse_kb_line(val);
        }
    }

    Some(status)
}

fn parse_kb_line(raw: &str) -> u64 {
    // Format in /proc/[pid]/status is e.g. "   18432 kB"
    let trimmed = raw.trim();
    let num_str = trimmed.split_whitespace().next().unwrap_or("0");
    num_str.parse::<u64>().unwrap_or(0) * 1024
}

/// Reads aggregate container memory from `cgroups v2` (`memory.current` and `memory.max`),
/// falling back to `cgroups v1` or `/proc/meminfo` if `memory.max` is `"max"` or unavailable.
pub fn read_cgroup_v2_memory(current_path: &str, max_path: &str) -> CgroupMemoryStatus {
    // 1. Try cgroups v2 first
    if let Ok(curr_raw) = fs::read_to_string(current_path) {
        if let Ok(current_bytes) = curr_raw.trim().parse::<u64>() {
            let max_raw = fs::read_to_string(max_path).unwrap_or_else(|_| "max".to_string());
            let max_trimmed = max_raw.trim();

            let max_bytes = if max_trimmed == "max" {
                // Container has no hard cgroup v2 limit ("max"), use total system RAM from /proc/meminfo as ceiling
                read_host_memtotal_bytes().unwrap_or(0)
            } else {
                max_trimmed.parse::<u64>().unwrap_or(0)
            };

            let usage_percent = if max_bytes > 0 {
                (current_bytes as f64 / max_bytes as f64) * 100.0
            } else {
                0.0
            };

            return CgroupMemoryStatus {
                source: "cgroup_v2".to_string(),
                current_bytes,
                max_bytes,
                usage_percent,
            };
        }
    }

    // 2. Fallback: cgroups v1
    let v1_curr = "/sys/fs/cgroup/memory/memory.usage_in_bytes";
    let v1_max = "/sys/fs/cgroup/memory/memory.limit_in_bytes";
    if let Ok(curr_raw) = fs::read_to_string(v1_curr) {
        if let Ok(current_bytes) = curr_raw.trim().parse::<u64>() {
            let max_bytes = fs::read_to_string(v1_max)
                .ok()
                .and_then(|s| s.trim().parse::<u64>().ok())
                .filter(|&m| m < (1u64 << 60))
                .or_else(read_host_memtotal_bytes)
                .unwrap_or(0);

            let usage_percent = if max_bytes > 0 {
                (current_bytes as f64 / max_bytes as f64) * 100.0
            } else {
                0.0
            };

            return CgroupMemoryStatus {
                source: "cgroup_v1".to_string(),
                current_bytes,
                max_bytes,
                usage_percent,
            };
        }
    }

    // 3. Fallback: /proc/meminfo
    if let Some((used_bytes, total_bytes)) = read_host_meminfo_used_and_total() {
        let usage_percent = if total_bytes > 0 {
            (used_bytes as f64 / total_bytes as f64) * 100.0
        } else {
            0.0
        };
        return CgroupMemoryStatus {
            source: "proc_meminfo".to_string(),
            current_bytes: used_bytes,
            max_bytes: total_bytes,
            usage_percent,
        };
    }

    CgroupMemoryStatus {
        source: "unavailable".to_string(),
        current_bytes: 0,
        max_bytes: 0,
        usage_percent: 0.0,
    }
}

fn read_host_memtotal_bytes() -> Option<u64> {
    let content = fs::read_to_string("/proc/meminfo").ok()?;
    for line in content.lines() {
        if let Some(val) = line.strip_prefix("MemTotal:") {
            return Some(parse_kb_line(val));
        }
    }
    None
}

fn read_host_meminfo_used_and_total() -> Option<(u64, u64)> {
    let content = fs::read_to_string("/proc/meminfo").ok()?;
    let mut total_bytes = 0u64;
    let mut available_bytes = 0u64;

    for line in content.lines() {
        if let Some(val) = line.strip_prefix("MemTotal:") {
            total_bytes = parse_kb_line(val);
        } else if let Some(val) = line.strip_prefix("MemAvailable:") {
            available_bytes = parse_kb_line(val);
        }
    }

    if total_bytes > 0 {
        let used = total_bytes.saturating_sub(available_bytes);
        Some((used, total_bytes))
    } else {
        None
    }
}

/// Proactive Anti-OOM Engine background task.
/// Periodically inspects `/proc/[pid]/status` for every worker across all pools
/// and `cgroups v2` aggregate container memory, performing graceful worker recycling
/// when a worker or container approaches its memory threshold.
pub struct AntiOomEngine;

impl AntiOomEngine {
    pub fn start_monitor(
        config_arc: Arc<RwLock<Arc<Config>>>,
        pool_manager_arc: Arc<RwLock<PoolManager>>,
    ) {
        tokio::spawn(async move {
            println!("[Anti-OOM Engine] Proactive background monitor started (/proc/[pid]/status + cgroups v2)");

            loop {
                let (enabled, interval_ms, cgroup_curr_path, cgroup_max_path, cgroup_threshold_pct) = {
                    let cfg = Arc::clone(&*config_arc.read().await);
                    (
                        cfg.anti_oom.enabled,
                        cfg.anti_oom.check_interval_ms.max(200),
                        cfg.anti_oom.cgroup_memory_current_path.clone(),
                        cfg.anti_oom.cgroup_memory_max_path.clone(),
                        cfg.anti_oom.cgroup_threshold_percent,
                    )
                };

                tokio::time::sleep(Duration::from_millis(interval_ms)).await;

                if !enabled {
                    continue;
                }

                // 1. Check aggregate cgroup v2 memory pressure
                let cgroup_mem = read_cgroup_v2_memory(&cgroup_curr_path, &cgroup_max_path);
                let cgroup_pressure = cgroup_mem.max_bytes > 0
                    && cgroup_mem.usage_percent >= (cgroup_threshold_pct as f64);

                if cgroup_pressure {
                    println!(
                        "[Anti-OOM Engine] Container cgroups v2 memory pressure detected: {:.1}% ({} MB / {} MB, threshold: {}%)",
                        cgroup_mem.usage_percent,
                        cgroup_mem.current_bytes / 1024 / 1024,
                        cgroup_mem.max_bytes / 1024 / 1024,
                        cgroup_threshold_pct
                    );
                }

                // 2. Inspect each pool and refresh /proc/[pid]/status VmRSS lock-free for all workers
                let pools_snapshot = {
                    let pm = pool_manager_arc.read().await;
                    pm.pools
                        .iter()
                        .map(|(k, v)| (k.clone(), v.clone()))
                        .collect::<Vec<_>>()
                };

                let mut heaviest_candidate: Option<(String, usize, Arc<Mutex<Worker>>, Arc<WorkerStats>, Arc<Config>, u64)> = None;

                for (pool_name, pool_arc) in &pools_snapshot {
                    let (slots_list, pool_config) = {
                        let pool = pool_arc.read().await;
                        (pool.slots.clone(), Arc::clone(&pool.config))
                    };

                    for slot in slots_list {
                        // Lock-free /proc/[pid]/status refresh — never contends with php_handler or recycle!
                        slot.stats.refresh_proc_memory();

                        // If worker is dead (not currently draining), try non-blocking check/restart
                        if !slot.stats.is_draining() {
                            if let Ok(mut worker) = slot.worker.try_lock() {
                                if !worker.check_health().await {
                                    let w_arc = slot.worker.clone();
                                    let cfg = Arc::clone(&pool_config);
                                    let p_name = pool_name.clone();
                                    let idx = slot.index;
                                    drop(worker);
                                    tokio::spawn(async move {
                                        let mut w = w_arc.lock().await;
                                        if let Err(e) = w.ensure_running(&cfg).await {
                                            eprintln!(
                                                "[Anti-OOM Engine] Failed to restart dead worker #{} in pool '{}': {}",
                                                idx, p_name, e
                                            );
                                        }
                                    });
                                    continue;
                                }
                            }
                        }

                        // Check if individual worker exceeded its proactive memory or request threshold
                        if !slot.stats.is_draining() {
                            if let Some(reason) = slot.stats.should_restart(slot.index, &pool_config) {
                                println!(
                                    "[Anti-OOM Engine] Pool '{}' {} -> initiating non-blocking graceful worker recycling",
                                    pool_name, reason
                                );
                                let w_arc = slot.worker.clone();
                                let stats = slot.stats.clone();
                                let idx = slot.index;
                                let cfg = Arc::clone(&pool_config);
                                let p_name = pool_name.clone();
                                // Spawn recycling asynchronously so one pool/worker never stalls monitoring others
                                tokio::spawn(async move {
                                    if let Err(e) = Worker::graceful_recycle_slot(w_arc, stats, idx, &cfg, false).await {
                                        eprintln!(
                                            "[Anti-OOM Engine] Failed to recycle worker #{} in pool '{}': {}",
                                            idx, p_name, e
                                        );
                                    }
                                });
                                continue;
                            }
                        }

                        // Track heaviest non-draining worker in case container cgroup memory pressure requires proactive eviction
                        let rss = slot.stats.rss_bytes();
                        if cgroup_pressure && rss > 0 && !slot.stats.is_draining() {
                            match &heaviest_candidate {
                                Some((_, _, _, _, _, max_rss)) if rss <= *max_rss => {}
                                _ => {
                                    heaviest_candidate = Some((
                                        pool_name.clone(),
                                        slot.index,
                                        slot.worker.clone(),
                                        slot.stats.clone(),
                                        Arc::clone(&pool_config),
                                        rss,
                                    ));
                                }
                            }
                        }
                    }
                }

                // 3. If container cgroup memory is above threshold, proactively recycle the worker with highest VmRSS.
                if cgroup_pressure {
                    if let Some((target_pool, idx, worker_arc, stats, pool_config, rss_bytes)) = heaviest_candidate {
                        println!(
                            "[Anti-OOM Engine] Recycling heaviest worker #{} in pool '{}' (VmRSS: {} MB) due to cgroup memory pressure",
                            idx,
                            target_pool,
                            rss_bytes / 1024 / 1024
                        );
                        tokio::spawn(async move {
                            let _ = Worker::graceful_recycle_slot(worker_arc, stats, idx, &pool_config, false).await;
                        });
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_read_process_proc_status_current_pid() {
        let pid = std::process::id();
        let status = read_process_proc_status(pid).expect("Should read /proc/[pid]/status on Linux");
        assert_eq!(status.pid, pid);
        assert!(status.vm_rss_bytes > 0, "VmRSS must be > 0 bytes");
        assert!(status.vm_hwm_bytes >= status.vm_rss_bytes || status.vm_hwm_bytes > 0);
    }

    #[test]
    fn test_read_cgroup_v2_memory_custom_files() {
        let dir = tempfile::tempdir().unwrap();
        let curr_file = dir.path().join("memory.current");
        let max_file = dir.path().join("memory.max");

        std::fs::write(&curr_file, "201326592\n").unwrap(); // 192 MB
        std::fs::write(&max_file, "402653184\n").unwrap();  // 384 MB

        let cg = read_cgroup_v2_memory(
            curr_file.to_str().unwrap(),
            max_file.to_str().unwrap(),
        );
        assert_eq!(cg.source, "cgroup_v2");
        assert_eq!(cg.current_bytes, 201_326_592);
        assert_eq!(cg.max_bytes, 402_653_184);
        assert!((cg.usage_percent - 50.0).abs() < 0.01);
    }
}

