use axum::{
    body::Body,
    extract::{ConnectInfo, Path, Query, State},
    http::{
        header::{HeaderName, HeaderValue},
        HeaderMap, Method, StatusCode, Uri,
    },
    response::{Html, IntoResponse, Response},
    Json,
};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Instant;
use tokio::io::AsyncWriteExt;

use crate::anti_oom::read_cgroup_v2_memory;
use crate::config::Config;
use crate::ipc::send_to_php_worker;
use crate::metrics::LATENCY_BUCKETS_MS;
use crate::security::apply_security_headers;
use crate::static_file;
use crate::types::{AppState, FileInfo, PhpRequest};
use crate::worker::Worker;
use crate::worker_pool::WorkerPool;

#[derive(Deserialize)]
pub struct SubmitJobRequest {
    pub task: String,
    pub payload: serde_json::Value,
}

#[derive(Serialize)]
pub struct JobResponse {
    pub job_id: String,
    pub status: String,
    pub message: String,
}

pub async fn php_handler(
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    Query(query_params): Query<HashMap<String, String>>,
    State(state): State<AppState>,
    ConnectInfo(addr): ConnectInfo<SocketAddr>,
    body: Body,
) -> Response {
    let start_time = Instant::now();

    let client_ip = if let Some(forwarded) = headers.get("x-forwarded-for") {
        forwarded
            .to_str()
            .unwrap_or("unknown")
            .split(',')
            .next()
            .unwrap_or("unknown")
            .trim()
            .to_string()
    } else if let Some(real_ip) = headers.get("x-real-ip") {
        real_ip.to_str().unwrap_or("unknown").trim().to_string()
    } else {
        addr.ip().to_string()
    };

    // RATE LIMIT CHECK (lock-free fast path when disabled)
    let rate_limit_headers = if let Ok(ip_addr) = client_ip.parse::<std::net::IpAddr>() {
        match state.rate_limiter.check_rate_limit(ip_addr).await {
            Ok(opt_headers) => opt_headers,
            Err(e) => {
                let duration_ms = start_time.elapsed().as_millis() as u64;
                state.logger.log_error(
                    "WARN",
                    &format!("Rate limit exceeded for IP: {} (URI: {})", client_ip, uri),
                );
                state
                    .logger
                    .log_access(&client_ip, &method.to_string(), &uri.to_string(), 429, duration_ms);

                return axum::http::Response::builder()
                    .status(StatusCode::TOO_MANY_REQUESTS)
                    .header("Content-Type", "application/json")
                    .header("X-RateLimit-Limit", e.limit.to_string())
                    .header("X-RateLimit-Remaining", "0")
                    .header("X-RateLimit-Reset", e.reset.to_string())
                    .header("Retry-After", e.reset.to_string())
                    .body(axum::body::Body::from(format!(
                        r#"{{"error":"Rate limit exceeded","limit":{},"reset":{}}}"#,
                        e.limit, e.reset
                    )))
                    .unwrap()
                    .into_response();
            }
        }
    } else {
        None
    };

    // ZERO-COPY CONFIG READ (shared RwLock + Arc bump, no Mutex contention or deep clone!)
    let config = Arc::clone(&*state.config.read().await);
    let is_debug = config.logging.is_debug();
    let path = uri.path();

    // STATIC FILE CHECK (serves existing files with ETag 304; lets missing paths fall through
    // to front_controller when enabled so Laravel routes like `/api/report.pdf` work cleanly!)
    if static_file::is_static_file(path) {
        let if_none_match = headers
            .get(axum::http::header::IF_NONE_MATCH)
            .and_then(|v| v.to_str().ok());
        if let Some(resp) = static_file::try_serve_static_file(
            &config.php.docroot,
            path,
            config.server.static_cache_max_age,
            if_none_match,
        )
        .await
        {
            if is_debug {
                println!("[Static] Serving: {} ({})", path, resp.status().as_u16());
            }
            let duration_ms = start_time.elapsed().as_millis() as u64;
            state.logger.log_access(
                &client_ip,
                &method.to_string(),
                &uri.to_string(),
                resp.status().as_u16(),
                duration_ms,
            );
            return resp;
        }
        if !config.php.front_controller {
            let duration_ms = start_time.elapsed().as_millis() as u64;
            state
                .logger
                .log_access(&client_ip, &method.to_string(), &uri.to_string(), 404, duration_ms);
            return Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::from("404 Not Found"))
                .unwrap();
        }
    }

    let file_path =
        match static_file::find_php_file(&config.php.docroot, path, config.php.front_controller)
            .await
        {
            Some(fp) => fp,
            None => {
                if is_debug {
                    println!("[404] Not found: {}", path);
                }
                let duration_ms = start_time.elapsed().as_millis() as u64;
                state.logger.log_access(
                    &client_ip,
                    &method.to_string(),
                    &uri.to_string(),
                    404,
                    duration_ms,
                );
                return Response::builder()
                    .status(StatusCode::NOT_FOUND)
                    .body(Body::from(
                        "<h1>404 Not Found</h1><p>The requested URL was not found on this server.</p>",
                    ))
                    .unwrap();
            }
        };

    // WORKLOAD-AWARE ROUTER: Shared parallel read lock on PoolManager (no exclusive contention!)
    let (pool_name, pool_arc) = {
        let pm = state.pool_manager.read().await;
        match pm.get_pool_name_for_request(path, &headers) {
            Some(name) => match pm.get_pool(&name) {
                Some(arc) => (name, arc.clone()),
                None => {
                    let duration_ms = start_time.elapsed().as_millis() as u64;
                    state.logger.log_error(
                        "ERROR",
                        &format!("Pool '{}' missing for path: {}", name, path),
                    );
                    state.logger.log_access(
                        &client_ip,
                        &method.to_string(),
                        &uri.to_string(),
                        500,
                        duration_ms,
                    );
                    return (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        Html("<h1>500 Error</h1><p>Selected worker pool unavailable</p>"),
                    )
                        .into_response();
                }
            },
            None => {
                let duration_ms = start_time.elapsed().as_millis() as u64;
                state.logger.log_error(
                    "ERROR",
                    &format!("No suitable pool for path: {} (URI: {})", path, uri),
                );
                state.logger.log_access(
                    &client_ip,
                    &method.to_string(),
                    &uri.to_string(),
                    500,
                    duration_ms,
                );
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Html("<h1>500 Error</h1><p>No suitable worker pool found</p>"),
                )
                    .into_response();
            }
        }
    };
    if is_debug {
        println!("[Router] {} → Pool: {}", path, pool_name);
    }

    // Parse headers, cookies, body
    let mut header_map = HashMap::with_capacity(headers.len());
    for (key, value) in headers.iter() {
        if let Ok(v) = value.to_str() {
            header_map.insert(key.as_str().to_string(), v.to_string());
        }
    }

    let mut cookies = HashMap::new();
    if let Some(cookie_header) = headers.get("cookie") {
        if let Ok(cookie_str) = cookie_header.to_str() {
            for cookie in cookie_str.split(';') {
                let parts: Vec<&str> = cookie.trim().splitn(2, '=').collect();
                if parts.len() == 2 {
                    cookies.insert(parts[0].to_string(), parts[1].to_string());
                }
            }
        }
    }

    let max_body_bytes = config.server.max_body_size_mb * 1024 * 1024;
    let body_bytes = match axum::body::to_bytes(body, max_body_bytes).await {
        Ok(b) => b,
        Err(e) => {
            let duration_ms = start_time.elapsed().as_millis() as u64;
            state
                .logger
                .log_error("ERROR", &format!("Failed to read body: {} (URI: {})", e, uri));
            state
                .logger
                .log_access(&client_ip, &method.to_string(), &uri.to_string(), 400, duration_ms);
            return (
                StatusCode::BAD_REQUEST,
                Html(format!("<h1>400 Bad Request</h1><p>Failed to read body: {}</p>", e)),
            )
                .into_response();
        }
    };

    let body_length = body_bytes.len();
    let mut post_params: HashMap<String, String> = HashMap::new();
    let mut uploaded_temp_files: Vec<String> = Vec::new();
    let mut files: HashMap<String, Vec<FileInfo>> = HashMap::new();

    let content_type = headers
        .get("content-type")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let is_multipart = content_type.contains("multipart/form-data");

    // Avoid converting multi-MB binary multipart uploads into UTF-8 JSON body strings
    let body_string = if is_multipart {
        String::new()
    } else if body_bytes.is_empty() {
        String::new()
    } else {
        String::from_utf8_lossy(&body_bytes).into_owned()
    };

    if is_multipart {
        let boundary = content_type
            .split("boundary=")
            .nth(1)
            .map(|b| b.trim().trim_matches('"'))
            .unwrap_or("");

        if !boundary.is_empty() {
            let body_stream =
                futures_util::stream::once(async move { Ok::<_, std::io::Error>(body_bytes) });
            let mut multipart = multer::Multipart::new(body_stream, boundary);

            while let Ok(Some(field)) = multipart.next_field().await {
                let name = field.name().unwrap_or("").to_string();
                let is_file = field.file_name().is_some();
                let filename = field.file_name().map(|f| f.to_string());
                let field_content_type = field.content_type().map(|ct| ct.to_string());

                if is_file {
                    if let Some(fname) = filename {
                        let upload_dir = config.php.upload_tmp_dir.trim_end_matches('/');
                        let _ = tokio::fs::create_dir_all(upload_dir).await;
                        let temp_path = format!("{}/{}", upload_dir, uuid::Uuid::new_v4());

                        match tokio::fs::File::create(&temp_path).await {
                            Ok(mut file) => {
                                let mut field_stream = field;
                                let mut total_size = 0usize;
                                let mut write_ok = true;

                                while write_ok {
                                    match field_stream.chunk().await {
                                        Ok(Some(chunk)) => {
                                            if let Err(e) = file.write_all(&chunk).await {
                                                eprintln!("[Upload] Write error: {}", e);
                                                write_ok = false;
                                                break;
                                            }
                                            total_size += chunk.len();
                                        }
                                        Ok(None) => break,
                                        Err(e) => {
                                            eprintln!("[Upload] Read error: {}", e);
                                            write_ok = false;
                                            break;
                                        }
                                    }
                                }

                                if write_ok {
                                    let _ = file.flush().await;
                                    println!("[Upload] File saved: {} ({} bytes)", fname, total_size);
                                    uploaded_temp_files.push(temp_path.clone());
                                    files.entry(name.clone()).or_default().push(FileInfo {
                                        name: fname,
                                        content_type: field_content_type
                                            .unwrap_or_else(|| "application/octet-stream".to_string()),
                                        size: total_size,
                                        tmp_path: temp_path,
                                    });
                                } else {
                                    let _ = tokio::fs::remove_file(&temp_path).await;
                                }
                            }
                            Err(e) => {
                                eprintln!("[Upload] Failed to create file {}: {}", temp_path, e);
                            }
                        }
                    }
                } else if let Ok(value) = field.text().await {
                    post_params.insert(name, value);
                }
            }
        }
    } else if content_type.contains("application/x-www-form-urlencoded") {
        for pair in body_string.split('&') {
            let parts: Vec<&str> = pair.splitn(2, '=').collect();
            if parts.len() == 2 {
                if let (Ok(key), Ok(value)) = (
                    urlencoding::decode(parts[0]),
                    urlencoding::decode(parts[1]),
                ) {
                    post_params.insert(key.to_string(), value.to_string());
                }
            }
        }
    }

    let query_string = uri.query().unwrap_or("").to_string();

    let request = PhpRequest {
        method: method.to_string(),
        uri: uri.to_string(),
        file_path,
        query_string,
        query_params,
        post_params,
        cookies,
        headers: header_map,
        body: body_string,
        content_type,
        content_length: body_length.to_string(),
        remote_addr: client_ip.clone(),
        files,
    };

    // POOL-LEVEL FIFO QUEUE + LOCK-FREE IDLE-FIRST WORKER CLAIM:
    // Queued requests wait on the pool's semaphore (not pre-bound to a busy worker),
    // eliminating internal Head-of-Line Blocking and letting `graceful_recycle` drain in ~0ms.
    let (selected, pool_config, queue_start) = match WorkerPool::acquire_worker(&pool_arc).await {
        Ok(acquired) => acquired,
        Err(reason) => {
            for tmp_file in &uploaded_temp_files {
                let _ = tokio::fs::remove_file(tmp_file).await;
            }
            let elapsed = start_time.elapsed();
            let duration_ms = elapsed.as_millis() as u64;
            let duration_us = elapsed.as_micros() as u64;
            state.logger.log_error(
                "ERROR",
                &format!("Pool '{}' worker acquisition failed ({}) for URI: {}", pool_name, reason, uri),
            );
            state.logger.log_access(
                &client_ip,
                &method.to_string(),
                &uri.to_string(),
                504,
                duration_ms,
            );
            state.metrics.record_pool_error(&pool_name, duration_us);
            return (
                StatusCode::GATEWAY_TIMEOUT,
                Html("<h1>504 Gateway Timeout</h1><p>All PHP workers in this pool remained busy past the configured timeout.</p>"),
            )
                .into_response();
        }
    };

    let worker_index = selected.index;
    let worker_arc = selected.worker;
    let worker_stats = selected.stats;
    let in_flight_guard = selected.guard;

    // Fast-path: jika worker sudah hidup (alive & PID > 0), langsung pakai handle IPC dari slot
    // TANPA pernah mengunci Mutex<Worker>!
    let (socket_path, ipc_stream, timed_out_pid) =
        if selected.pid != 0 && worker_stats.is_alive() {
            (selected.socket_path, selected.ipc_stream, Some(selected.pid))
        } else {
            let mut worker = worker_arc.lock().await;
            if let Err(e) = worker.ensure_running(&pool_config).await {
                drop(in_flight_guard);
                for tmp_file in &uploaded_temp_files {
                    let _ = tokio::fs::remove_file(tmp_file).await;
                }
                let duration_ms = start_time.elapsed().as_millis() as u64;
                state.logger.log_error(
                    "ERROR",
                    &format!(
                        "Worker #{} in pool '{}' failed to start: {} (URI: {})",
                        worker_index, pool_name, e, uri
                    ),
                );
                state.logger.log_access(
                    &client_ip,
                    &method.to_string(),
                    &uri.to_string(),
                    500,
                    duration_ms,
                );
                return (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    Html(format!("<h1>500 Error</h1><p>Failed to start worker: {}</p>", e)),
                )
                    .into_response();
            }
            (
                Arc::from(worker.socket_path.as_str()),
                worker.ipc_stream.clone(),
                worker.pid,
            )
        };

    // Enforce remaining timeout budget (pool timeout minus time spent waiting in semaphore queue)
    let total_timeout = std::time::Duration::from_millis(pool_config.php.timeout_ms);
    let remaining_timeout = total_timeout
        .saturating_sub(queue_start.elapsed())
        .max(std::time::Duration::from_millis(100));

    let result = tokio::time::timeout(
        remaining_timeout,
        send_to_php_worker(&socket_path, &ipc_stream, request),
    )
    .await;

    // Cleanup temporary uploaded files asynchronously
    for tmp_file in &uploaded_temp_files {
        let _ = tokio::fs::remove_file(tmp_file).await;
    }

    match result {
        Ok(Ok(php_response)) => {
            // LOCK-FREE worker telemetry update (ZERO Mutex<Worker> on hot path!)
            let req_count = worker_stats.record_request(
                php_response.memory,
                php_response.peak,
                &pool_config,
            );
            if is_debug {
                println!(
                    "[Pool:{}] Worker #{} (PID: {:?}) Request #{} handled. PHP Mem: {} MB, Peak: {} MB, /proc VmRSS: {} MB",
                    pool_name,
                    worker_index,
                    worker_stats.pid_opt(),
                    req_count,
                    php_response.memory / 1024 / 1024,
                    php_response.peak / 1024 / 1024,
                    worker_stats.rss_bytes() / 1024 / 1024
                );
            }

            let restart_reason = worker_stats.should_restart(worker_index, &pool_config);
            let initiated_recycle = if let Some(ref reason) = restart_reason {
                println!("[Anti-OOM] {}", reason);
                // Mark draining BEFORE releasing `in_flight_guard` / semaphore permit so the next
                // woken waiter skips this worker immediately!
                !worker_stats.draining.swap(true, Ordering::AcqRel)
            } else {
                false
            };

            // Release in_flight & semaphore permit NOW so next queued request immediately proceeds
            drop(in_flight_guard);

            if initiated_recycle {
                let worker_for_recycle = worker_arc.clone();
                let stats_for_recycle = worker_stats.clone();
                let cfg_for_recycle = Arc::clone(&pool_config);
                let pool_for_log = pool_name.clone();
                tokio::spawn(async move {
                    if let Err(e) = Worker::graceful_recycle_slot(
                        worker_for_recycle,
                        stats_for_recycle,
                        worker_index,
                        &cfg_for_recycle,
                        true,
                    )
                    .await
                    {
                        eprintln!(
                            "[Anti-OOM] Failed to recycle worker #{} in pool '{}': {}",
                            worker_index, pool_for_log, e
                        );
                    }
                });
            }

            let elapsed = start_time.elapsed();
            let duration_ms = elapsed.as_millis() as u64;
            let duration_us = elapsed.as_micros() as u64;
            state.logger.log_access(
                &client_ip,
                &method.to_string(),
                &uri.to_string(),
                php_response.status,
                duration_ms,
            );

            if php_response.status >= 500 {
                state.metrics.record_pool_error(&pool_name, duration_us);
            } else {
                state.metrics.record_pool_request(&pool_name, duration_us);
            }

            let content_type_hdr = php_response
                .headers
                .get("content-type")
                .or_else(|| php_response.headers.get("Content-Type"))
                .cloned()
                .unwrap_or_else(|| config.php.default_content_type.clone());

            let status_code =
                StatusCode::from_u16(php_response.status).unwrap_or(StatusCode::OK);
            let mut builder = axum::http::Response::builder().status(status_code);
            if let Ok(ct_val) = HeaderValue::from_str(&content_type_hdr) {
                builder = builder.header(axum::http::header::CONTENT_TYPE, ct_val);
            }
            if let Ok(pool_val) = HeaderValue::from_str(&pool_name) {
                builder = builder.header("X-BakpiaRun-Pool", pool_val);
            }

            for (hdr_k, hdr_v) in &php_response.headers {
                if !hdr_k.eq_ignore_ascii_case("content-type")
                    && !hdr_k.eq_ignore_ascii_case("content-length")
                    && !hdr_k.eq_ignore_ascii_case("transfer-encoding")
                {
                    if let (Ok(name), Ok(val)) = (
                        HeaderName::from_bytes(hdr_k.as_bytes()),
                        HeaderValue::from_str(hdr_v),
                    ) {
                        builder = builder.header(name, val);
                    }
                }
            }

            // Explicitly set Content-Length so Hyper avoids unnecessary chunked/close-delimited
            // framing when CompressionLayer skips small or uncompressed responses (e.g. `ab`/API JSON).
            // When CompressionLayer DOES compress, tower-http automatically removes Content-Length.
            if !matches!(status_code.as_u16(), 100..=199 | 204 | 304) && method != Method::HEAD {
                builder = builder.header(
                    axum::http::header::CONTENT_LENGTH,
                    php_response.body.len(),
                );
            }

            for cookie_hdr in &php_response.cookies {
                if let Ok(val) = HeaderValue::from_str(cookie_hdr) {
                    builder = builder.header(axum::http::header::SET_COOKIE, val);
                }
            }

            builder = apply_security_headers(builder, &config.security);

            if let Some(rl_headers) = rate_limit_headers {
                builder = builder
                    .header("X-RateLimit-Limit", rl_headers.limit.to_string())
                    .header("X-RateLimit-Remaining", rl_headers.remaining.to_string())
                    .header("X-RateLimit-Reset", rl_headers.reset.to_string());
            }

            builder
                .body(axum::body::Body::from(php_response.body))
                .unwrap_or_else(|_| {
                    Response::builder()
                        .status(StatusCode::INTERNAL_SERVER_ERROR)
                        .body(Body::from("500 Internal Server Error"))
                        .unwrap()
                })
                .into_response()
        }
        Ok(Err(e)) => {
            drop(in_flight_guard);
            let elapsed = start_time.elapsed();
            let duration_ms = elapsed.as_millis() as u64;
            let duration_us = elapsed.as_micros() as u64;
            state.logger.log_error(
                "ERROR",
                &format!(
                    "Worker #{} in pool '{}' failed: {} (URI: {})",
                    worker_index, pool_name, e, uri
                ),
            );
            state.logger.log_access(
                &client_ip,
                &method.to_string(),
                &uri.to_string(),
                500,
                duration_ms,
            );
            state.metrics.record_pool_error(&pool_name, duration_us);
            eprintln!("[Pool:{}] Worker #{} Error: {}", pool_name, worker_index, e);

            // Recover dead/broken worker asynchronously so response returns immediately
            let worker_for_recover = worker_arc.clone();
            let cfg_for_recover = Arc::clone(&pool_config);
            tokio::spawn(async move {
                let mut worker = worker_for_recover.lock().await;
                let _ = worker.ensure_running(&cfg_for_recover).await;
            });

            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Html(format!("<h1>500 Error</h1><p>{}</p>", e)),
            )
                .into_response()
        }
        Err(_) => {
            let initiated_recycle = !worker_stats.draining.swap(true, Ordering::AcqRel);
            drop(in_flight_guard);

            let elapsed = start_time.elapsed();
            let duration_ms = elapsed.as_millis() as u64;
            let duration_us = elapsed.as_micros() as u64;
            state.logger.log_error(
                "ERROR",
                &format!(
                    "Request timeout after {}ms (URI: {})",
                    pool_config.php.timeout_ms, uri
                ),
            );
            state.logger.log_access(
                &client_ip,
                &method.to_string(),
                &uri.to_string(),
                504,
                duration_ms,
            );
            state.metrics.record_pool_error(&pool_name, duration_us);

            if initiated_recycle {
                let worker_for_recycle = worker_arc.clone();
                let stats_for_recycle = worker_stats.clone();
                let cfg_for_recycle = Arc::clone(&pool_config);
                let pool_for_log = pool_name.clone();
                tokio::spawn(async move {
                    if timed_out_pid.is_some() && stats_for_recycle.pid_opt() != timed_out_pid {
                        stats_for_recycle.draining.store(false, Ordering::Release);
                        return;
                    }
                    println!(
                        "[Timeout] Gracefully recycling timed-out worker #{} in pool '{}'...",
                        worker_index, pool_for_log
                    );
                    let _ = Worker::graceful_recycle_slot(
                        worker_for_recycle,
                        stats_for_recycle,
                        worker_index,
                        &cfg_for_recycle,
                        true,
                    )
                    .await;
                });
            }

            (
                StatusCode::GATEWAY_TIMEOUT,
                Html(format!(
                    "<h1>504 Gateway Timeout</h1><p>The server did not receive a timely response from the PHP worker.</p><p>Timeout: {}ms</p>",
                    pool_config.php.timeout_ms
                )),
            )
                .into_response()
        }
    }
}

/// Lock-free Health & Telemetry endpoint:
/// - Snapshots pool handles under a brief `RwLock::read` and drops lock immediately.
/// - Reads every worker's stats purely from atomic `WorkerStats` (ZERO `Mutex<Worker>` waits!).
/// - Computes latency percentiles from per-pool metric snapshots completely outside any lock.
pub async fn health_handler(State(state): State<AppState>) -> Response {
    let config = Arc::clone(&*state.config.read().await);

    let pools_snapshot = {
        let pm = state.pool_manager.read().await;
        pm.pools
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>()
    };

    let cgroup_mem = read_cgroup_v2_memory(
        &config.anti_oom.cgroup_memory_current_path,
        &config.anti_oom.cgroup_memory_max_path,
    );

    let mut total_workers = 0;
    let mut workers_healthy = 0;
    let mut workers_unhealthy = 0;
    let mut total_recycles = 0u64;
    let mut all_pools_info = Vec::with_capacity(pools_snapshot.len());

    for (pool_name, pool_arc) in &pools_snapshot {
        let (slots, pool_config) = {
            let pool = pool_arc.read().await;
            (pool.slots.clone(), Arc::clone(&pool.config))
        };

        let mut pool_healthy = 0;
        let mut pool_workers_info = Vec::with_capacity(slots.len());

        for slot in &slots {
            let is_alive = slot.stats.is_alive();
            let is_draining = slot.stats.is_draining();
            if is_alive {
                workers_healthy += 1;
                pool_healthy += 1;
            } else if !is_draining {
                // Only count a non-alive worker as unhealthy if it is NOT in a planned graceful recycle
                workers_unhealthy += 1;
            }
            total_workers += 1;
            let recycles = slot.stats.recycle_count();
            total_recycles += recycles;

            pool_workers_info.push(serde_json::json!({
                "index": slot.index,
                "pid": slot.stats.pid_opt(),
                "alive": is_alive,
                "draining": is_draining,
                "active_requests": slot.stats.active_requests(),
                "requests": slot.stats.requests_handled(),
                "recycle_count": recycles,
                "memory_mb": slot.stats.last_memory() / 1024 / 1024,
                "peak_memory_mb": slot.stats.last_peak() / 1024 / 1024,
                "proc_rss_mb": slot.stats.rss_bytes() / 1024 / 1024,
                "proc_hwm_mb": slot.stats.hwm_bytes() / 1024 / 1024,
            }));
        }

        let pm_snap = state.metrics.snapshot_pool(pool_name);
        let latency_summary = pm_snap.summary();

        all_pools_info.push(serde_json::json!({
            "name": pool_name,
            "total": slots.len(),
            "healthy": pool_healthy,
            "memory_limit_mb": pool_config.php.memory_limit_mb,
            "worker_threshold_percent": pool_config.anti_oom.worker_threshold_percent,
            "pool_requests": pm_snap.requests,
            "pool_errors": pm_snap.errors,
            "latency": latency_summary,
            "workers": pool_workers_info,
        }));
    }

    let is_healthy = total_workers > 0 && workers_unhealthy == 0;

    let response = serde_json::json!({
        "status": if is_healthy { "healthy" } else { "unhealthy" },
        "uptime_seconds": state.metrics.uptime_seconds(),
        "total_requests": state.metrics.total_requests(),
        "total_errors": state.metrics.total_errors(),
        "anti_oom": {
            "enabled": config.anti_oom.enabled,
            "worker_threshold_percent": config.anti_oom.worker_threshold_percent,
            "cgroup_threshold_percent": config.anti_oom.cgroup_threshold_percent,
            "total_worker_recycles": total_recycles,
            "cgroup_memory": {
                "source": cgroup_mem.source,
                "current_bytes": cgroup_mem.current_bytes,
                "current_mb": cgroup_mem.current_bytes / 1024 / 1024,
                "max_bytes": cgroup_mem.max_bytes,
                "max_mb": cgroup_mem.max_bytes / 1024 / 1024,
                "usage_percent": (cgroup_mem.usage_percent * 100.0).round() / 100.0,
            }
        },
        "pools": all_pools_info,
        "workers": {
            "total": total_workers,
            "healthy": workers_healthy,
        }
    });

    let status = if is_healthy {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };

    let body = serde_json::to_string_pretty(&response).unwrap();
    Response::builder()
        .status(status)
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .header(axum::http::header::CONTENT_LENGTH, body.len())
        .body(Body::from(body))
        .unwrap()
        .into_response()
}

/// Lock-free Single-Pass Prometheus Metrics endpoint (zero worker mutex locks).
pub async fn metrics_handler(State(state): State<AppState>) -> Response {
    let config = Arc::clone(&*state.config.read().await);

    let pools_snapshot = {
        let pm = state.pool_manager.read().await;
        pm.pools
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>()
    };

    let cgroup_mem = read_cgroup_v2_memory(
        &config.anti_oom.cgroup_memory_current_path,
        &config.anti_oom.cgroup_memory_max_path,
    );

    // Single pass snapshot across all pools (only atomic loads, zero worker mutexes!)
    struct WorkerMetricRow {
        pool_name: String,
        index: usize,
        requests: u64,
        last_memory: u64,
        rss_bytes: u64,
        recycles: u64,
        alive: u8,
    }

    let mut pool_snaps = Vec::with_capacity(pools_snapshot.len());
    let mut worker_rows = Vec::new();

    for (pool_name, pool_arc) in &pools_snapshot {
        let slots = {
            let pool = pool_arc.read().await;
            pool.slots.clone()
        };

        for slot in &slots {
            worker_rows.push(WorkerMetricRow {
                pool_name: pool_name.clone(),
                index: slot.index,
                requests: slot.stats.requests_handled(),
                last_memory: slot.stats.last_memory(),
                rss_bytes: slot.stats.rss_bytes(),
                recycles: slot.stats.recycle_count(),
                alive: if slot.stats.is_alive() { 1 } else { 0 },
            });
        }

        let pm_snap = state.metrics.snapshot_pool(pool_name);
        pool_snaps.push((pool_name.clone(), pm_snap));
    }

    let mut output = String::with_capacity(4096);

    output.push_str("# HELP bakpiarun_uptime_seconds Server uptime in seconds\n");
    output.push_str("# TYPE bakpiarun_uptime_seconds gauge\n");
    output.push_str(&format!(
        "bakpiarun_uptime_seconds {}\n\n",
        state.metrics.uptime_seconds()
    ));

    output.push_str("# HELP bakpiarun_requests_total Total number of requests\n");
    output.push_str("# TYPE bakpiarun_requests_total counter\n");
    output.push_str(&format!(
        "bakpiarun_requests_total {}\n\n",
        state.metrics.total_requests()
    ));

    output.push_str("# HELP bakpiarun_errors_total Total number of errors\n");
    output.push_str("# TYPE bakpiarun_errors_total counter\n");
    output.push_str(&format!(
        "bakpiarun_errors_total {}\n\n",
        state.metrics.total_errors()
    ));

    output.push_str("# HELP bakpiarun_cgroup_memory_current_bytes Aggregate container memory usage from cgroups v2\n");
    output.push_str("# TYPE bakpiarun_cgroup_memory_current_bytes gauge\n");
    output.push_str(&format!(
        "bakpiarun_cgroup_memory_current_bytes{{source=\"{}\"}} {}\n\n",
        cgroup_mem.source, cgroup_mem.current_bytes
    ));

    output.push_str("# HELP bakpiarun_cgroup_memory_max_bytes Maximum container memory limit from cgroups v2\n");
    output.push_str("# TYPE bakpiarun_cgroup_memory_max_bytes gauge\n");
    output.push_str(&format!(
        "bakpiarun_cgroup_memory_max_bytes{{source=\"{}\"}} {}\n\n",
        cgroup_mem.source, cgroup_mem.max_bytes
    ));

    output.push_str("# HELP bakpiarun_cgroup_memory_usage_percent Container cgroups v2 memory usage percentage\n");
    output.push_str("# TYPE bakpiarun_cgroup_memory_usage_percent gauge\n");
    output.push_str(&format!(
        "bakpiarun_cgroup_memory_usage_percent{{source=\"{}\"}} {:.2}\n\n",
        cgroup_mem.source, cgroup_mem.usage_percent
    ));

    output.push_str("# HELP bakpiarun_pool_requests_total Total requests routed to each workload pool\n");
    output.push_str("# TYPE bakpiarun_pool_requests_total counter\n");
    for (pool_name, pm_snap) in &pool_snaps {
        output.push_str(&format!(
            "bakpiarun_pool_requests_total{{pool=\"{}\"}} {}\n",
            pool_name, pm_snap.requests
        ));
    }
    output.push('\n');

    output.push_str("# HELP bakpiarun_pool_errors_total Total errors per workload pool\n");
    output.push_str("# TYPE bakpiarun_pool_errors_total counter\n");
    for (pool_name, pm_snap) in &pool_snaps {
        output.push_str(&format!(
            "bakpiarun_pool_errors_total{{pool=\"{}\"}} {}\n",
            pool_name, pm_snap.errors
        ));
    }
    output.push('\n');

    output.push_str("# HELP bakpiarun_pool_latency_ms Sliding-window request latency percentiles per pool in milliseconds\n");
    output.push_str("# TYPE bakpiarun_pool_latency_ms gauge\n");
    for (pool_name, pm_snap) in &pool_snaps {
        let summary = pm_snap.summary();
        output.push_str(&format!(
            "bakpiarun_pool_latency_ms{{pool=\"{}\",quantile=\"0.50\"}} {:.2}\n",
            pool_name, summary.p50_ms
        ));
        output.push_str(&format!(
            "bakpiarun_pool_latency_ms{{pool=\"{}\",quantile=\"0.95\"}} {:.2}\n",
            pool_name, summary.p95_ms
        ));
        output.push_str(&format!(
            "bakpiarun_pool_latency_ms{{pool=\"{}\",quantile=\"0.99\"}} {:.2}\n",
            pool_name, summary.p99_ms
        ));
        output.push_str(&format!(
            "bakpiarun_pool_latency_avg_ms{{pool=\"{}\"}} {:.2}\n",
            pool_name, summary.avg_ms
        ));
    }
    output.push('\n');

    output.push_str("# HELP bakpiarun_request_duration_milliseconds Request latency histogram per pool in milliseconds\n");
    output.push_str("# TYPE bakpiarun_request_duration_milliseconds histogram\n");
    for (pool_name, pm_snap) in &pool_snaps {
        if pm_snap.requests > 0 {
            for (i, &le) in LATENCY_BUCKETS_MS.iter().enumerate() {
                output.push_str(&format!(
                    "bakpiarun_request_duration_milliseconds_bucket{{pool=\"{}\",le=\"{}\"}} {}\n",
                    pool_name, le, pm_snap.bucket_counts[i]
                ));
            }
            output.push_str(&format!(
                "bakpiarun_request_duration_milliseconds_bucket{{pool=\"{}\",le=\"+Inf\"}} {}\n",
                pool_name, pm_snap.requests
            ));
            output.push_str(&format!(
                "bakpiarun_request_duration_milliseconds_sum{{pool=\"{}\"}} {:.3}\n",
                pool_name, pm_snap.duration_sum_ms
            ));
            output.push_str(&format!(
                "bakpiarun_request_duration_milliseconds_count{{pool=\"{}\"}} {}\n",
                pool_name, pm_snap.requests
            ));
        }
    }
    output.push('\n');

    output.push_str("# HELP bakpiarun_worker_requests_total Requests per worker\n");
    output.push_str("# TYPE bakpiarun_worker_requests_total counter\n");
    for row in &worker_rows {
        output.push_str(&format!(
            "bakpiarun_worker_requests_total{{pool=\"{}\",worker=\"{}\"}} {}\n",
            row.pool_name, row.index, row.requests
        ));
    }
    output.push('\n');

    output.push_str("# HELP bakpiarun_worker_memory_bytes PHP memory usage per worker in bytes\n");
    output.push_str("# TYPE bakpiarun_worker_memory_bytes gauge\n");
    for row in &worker_rows {
        output.push_str(&format!(
            "bakpiarun_worker_memory_bytes{{pool=\"{}\",worker=\"{}\"}} {}\n",
            row.pool_name, row.index, row.last_memory
        ));
    }
    output.push('\n');

    output.push_str("# HELP bakpiarun_worker_proc_rss_bytes OS VmRSS from /proc/[pid]/status per worker in bytes\n");
    output.push_str("# TYPE bakpiarun_worker_proc_rss_bytes gauge\n");
    for row in &worker_rows {
        output.push_str(&format!(
            "bakpiarun_worker_proc_rss_bytes{{pool=\"{}\",worker=\"{}\"}} {}\n",
            row.pool_name, row.index, row.rss_bytes
        ));
    }
    output.push('\n');

    output.push_str("# HELP bakpiarun_worker_recycles_total Total proactive graceful worker recycles by Anti-OOM Engine\n");
    output.push_str("# TYPE bakpiarun_worker_recycles_total counter\n");
    for row in &worker_rows {
        output.push_str(&format!(
            "bakpiarun_worker_recycles_total{{pool=\"{}\",worker=\"{}\"}} {}\n",
            row.pool_name, row.index, row.recycles
        ));
    }
    output.push('\n');

    output.push_str("# HELP bakpiarun_worker_alive Worker alive status\n");
    output.push_str("# TYPE bakpiarun_worker_alive gauge\n");
    for row in &worker_rows {
        output.push_str(&format!(
            "bakpiarun_worker_alive{{pool=\"{}\",worker=\"{}\"}} {}\n",
            row.pool_name, row.index, row.alive
        ));
    }

    let body_len = output.len();
    Response::builder()
        .status(StatusCode::OK)
        .header(axum::http::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .header(axum::http::header::CONTENT_LENGTH, body_len)
        .body(Body::from(output))
        .unwrap()
        .into_response()
}

pub async fn reload_handler(State(state): State<AppState>) -> Response {
    println!("[Reload] HTTP reload triggered");

    let config_path = {
        let current_config = state.config.read().await;
        if !current_config.config_path.is_empty() {
            current_config.config_path.clone()
        } else {
            "../config/bakpiarun.yaml".to_string()
        }
    };

    let mut new_config = match Config::load_from_file(&config_path) {
        Ok(c) => c,
        Err(e) => {
            let response = serde_json::json!({
                "status": "error",
                "message": format!("Failed to load config: {}", e)
            });
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                [(axum::http::header::CONTENT_TYPE, "application/json")],
                Body::from(serde_json::to_string_pretty(&response).unwrap()),
            )
                .into_response();
        }
    };

    new_config.apply_env_overrides();

    if let Err(e) = new_config.validate() {
        let response = serde_json::json!({
            "status": "error",
            "message": format!("Invalid config: {}", e)
        });
        return (
            StatusCode::BAD_REQUEST,
            [(axum::http::header::CONTENT_TYPE, "application/json")],
            Body::from(serde_json::to_string_pretty(&response).unwrap()),
        )
            .into_response();
    }

    {
        let mut config = state.config.write().await;
        *config = Arc::new(new_config.clone());
    }

    state
        .rate_limiter
        .update_config(
            new_config.rate_limit.enabled,
            new_config.rate_limit.requests_per_minute,
            new_config.rate_limit.burst_size,
        )
        .await;

    if let Some(ref q) = state.queue {
        q.set_max_jobs(new_config.queue.max_jobs);
    }

    // Reload semua pools secara zero-downtime tanpa menahan lock PoolManager atau WorkerPool selama restart
    let pools_snapshot = {
        let mut pm = state.pool_manager.write().await;
        pm.update_routing_table(&new_config);
        pm.pools
            .iter()
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Vec<_>>()
    };

    let mut reload_results = Vec::new();

    for (name, pool_arc) in pools_snapshot {
        println!("[Reload] Reloading pool '{}'...", name);
        let pool_specific_config = if let Some(pc) = new_config.pools.iter().find(|p| p.name == name)
        {
            crate::pool_manager::PoolManager::build_pool_config(&new_config, pc)
        } else {
            new_config.clone()
        };
        match WorkerPool::reload_pool(&pool_arc, &pool_specific_config).await {
            Ok(_) => reload_results.push(format!("Pool '{}': OK", name)),
            Err(e) => {
                eprintln!("[Reload] Failed to reload pool '{}': {}", name, e);
                reload_results.push(format!("Pool '{}': FAILED - {}", name, e));
            }
        }
    }

    let response = serde_json::json!({
        "status": "success",
        "message": "Configuration reloaded successfully",
        "pools": reload_results
    });

    (
        StatusCode::OK,
        [(axum::http::header::CONTENT_TYPE, "application/json")],
        Body::from(serde_json::to_string_pretty(&response).unwrap()),
    )
        .into_response()
}

// Endpoint untuk submit job baru
pub async fn submit_job(
    State(state): State<AppState>,
    Json(req): Json<SubmitJobRequest>,
) -> Response {
    let queue = match &state.queue {
        Some(q) => q,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": "Queue system is disabled"
                })),
            )
                .into_response();
        }
    };

    match queue.submit(req.task, req.payload).await {
        Ok(job_id) => Json(JobResponse {
            job_id,
            status: "pending".to_string(),
            message: "Job successfully queued".to_string(),
        })
        .into_response(),
        Err(err_msg) => (
            StatusCode::TOO_MANY_REQUESTS,
            Json(serde_json::json!({
                "error": err_msg
            })),
        )
            .into_response(),
    }
}

// Endpoint untuk cek status job
pub async fn get_job_status(
    State(state): State<AppState>,
    Path(id): Path<String>,
) -> Response {
    let queue = match &state.queue {
        Some(q) => q,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(serde_json::json!({
                    "error": "Queue system is disabled"
                })),
            )
                .into_response();
        }
    };

    match queue.get_status(&id).await {
        Some(job) => Json(job).into_response(),
        None => (
            StatusCode::NOT_FOUND,
            Json(serde_json::json!({
                "error": "Job not found"
            })),
        )
            .into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::Request;
    use axum::routing::get;
    use axum::Router;
    use tower::ServiceExt;
    use tower_http::compression::{predicate::SizeAbove, CompressionLayer};
    use tower_http::CompressionLevel;

    #[tokio::test]
    async fn test_explicit_content_length_preserved_by_compression_layer_when_uncompressed() {
        let app = Router::new()
            .route(
                "/small",
                get(|| async {
                    let payload = r#"{"ok":true,"pool":"fast"}"#;
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(axum::http::header::CONTENT_TYPE, "application/json")
                        .header(axum::http::header::CONTENT_LENGTH, payload.len())
                        .body(Body::from(payload))
                        .unwrap()
                }),
            )
            .route(
                "/large",
                get(|| async {
                    let payload = "a".repeat(2048);
                    Response::builder()
                        .status(StatusCode::OK)
                        .header(axum::http::header::CONTENT_TYPE, "application/json")
                        .header(axum::http::header::CONTENT_LENGTH, payload.len())
                        .body(Body::from(payload))
                        .unwrap()
                }),
            )
            .layer(
                CompressionLayer::new()
                    .quality(CompressionLevel::Precise(6))
                    .compress_when(SizeAbove::new(1024)),
            );

        // Small response (even with Accept-Encoding: gzip) keeps exact Content-Length -> no chunked/Nagle stall
        let small_resp = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri("/small")
                    .header("accept-encoding", "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(small_resp.status(), StatusCode::OK);
        assert_eq!(
            small_resp
                .headers()
                .get(axum::http::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some("25")
        );
        assert!(small_resp
            .headers()
            .get(axum::http::header::CONTENT_ENCODING)
            .is_none());

        // Large response without Accept-Encoding (e.g. ApacheBench `ab`) keeps exact Content-Length
        let large_plain = app
            .clone()
            .oneshot(Request::builder().uri("/large").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(
            large_plain
                .headers()
                .get(axum::http::header::CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some("2048")
        );

        // Large response with Accept-Encoding: gzip is compressed and Content-Length is removed cleanly
        let large_gzip = app
            .oneshot(
                Request::builder()
                    .uri("/large")
                    .header("accept-encoding", "gzip")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(
            large_gzip
                .headers()
                .get(axum::http::header::CONTENT_ENCODING)
                .and_then(|v| v.to_str().ok()),
            Some("gzip")
        );
        assert!(large_gzip
            .headers()
            .get(axum::http::header::CONTENT_LENGTH)
            .is_none());
    }
}
