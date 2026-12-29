mod config;
mod static_file;
mod types;
mod ipc;
mod worker;
mod worker_pool;
mod metrics;
mod handlers;
mod logger;
mod rate_limiter;
mod security;
mod pool_manager; 
mod queue;
mod job_handlers;
mod middleware;
mod db_proxy;
mod anti_oom;

use anti_oom::AntiOomEngine;
use queue::JobQueue;
use job_handlers::HandlerRegistry;
use clap::Parser;
use config::Config;
use types::AppState;
use metrics::Metrics;
use handlers::{php_handler, health_handler, metrics_handler, reload_handler};
use logger::Logger;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::RwLock;
use axum::routing::{any, get, post};
use axum::Router;
use rate_limiter::RateLimiter;
use tower_http::compression::{CompressionLayer, predicate::SizeAbove};
use tower_http::CompressionLevel;
use pool_manager::PoolManager;
use std::time::Duration;
use middleware::admin_auth::admin_auth_middleware;
use axum::middleware as axum_middleware;

#[derive(Parser, Debug)]
#[command(name = "bakpiarun", about = "PHP Runtime Server")]
struct Cli {
    #[arg(short, long, default_value = "../config/bakpiarun.yaml")]
    config: String,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();

    println!("Initializing bakpiaRun Server...");

    let mut config = match Config::load_from_file(&cli.config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("Failed to load config: {}", e);
            std::process::exit(1);
        }
    };

    config.apply_env_overrides();

    if let Err(e) = config.validate() {
        eprintln!("Invalid config: {}", e);
        std::process::exit(1);
    }
        // Set admin token from config to environment variable (if not already set)
    if std::env::var("BAKPIA_ADMIN_TOKEN").is_err() {
        if let Some(ref token) = config.server.admin_token {
            std::env::set_var("BAKPIA_ADMIN_TOKEN", token);
            println!("Admin token loaded from config file");
        }
    } else {
        println!("Admin token loaded from environment variable");
    }

    println!("   Configuration:");
    println!("   - Server: {}:{}", config.server.host, config.server.port);
    println!("   - Docroot: {}", config.php.docroot);
    println!("   - Worker Path: {}", config.php.worker_path);
    println!("   - Workers: {}", config.php.worker_count);
    println!("   - Memory Limit: {} MB", config.php.memory_limit_mb);
    println!("   - Max Requests: {}", config.php.max_requests);
    println!("   - Socket Dir: {}", config.socket.directory);
    println!("   - Queue Enabled: {}", config.queue.enabled);

    // Bind HTTP port FIRST before spawning PHP workers so we don't leave orphan workers or overwrite sockets if port is already in use
    let addr = format!("{}:{}", config.server.host, config.server.port);
    let listener = match tokio::net::TcpListener::bind(&addr).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("\n❌ Failed to bind HTTP server on {}: {}", addr, e);
            eprintln!("💡 Hint: Port {} sedang dipakai (kemungkinan instance bakpiarun lama masih berjalan).", config.server.port);
            eprintln!("   Hentikan dulu proses lama dengan:");
            eprintln!("     pkill -f bakpiarun; pkill -f worker.php");
            eprintln!("   Atau ubah 'server.port' di {}", cli.config);
            std::process::exit(1);
        }
    };

    let https_std_listener = if config.server.tls.enabled {
        let https_addr = format!("{}:{}", config.server.host, config.server.https_port);
        match std::net::TcpListener::bind(&https_addr) {
            Ok(l) => {
                let _ = l.set_nonblocking(true);
                Some(l)
            }
            Err(e) => {
                eprintln!("\n❌ Failed to bind HTTPS server on {}: {}", https_addr, e);
                eprintln!("💡 Hint: Port HTTPS {} sedang dipakai. Hentikan proses lama atau ubah 'server.https_port' di {}", config.server.https_port, cli.config);
                std::process::exit(1);
            }
        }
    } else {
        None
    };

    std::fs::create_dir_all(&config.socket.directory)
        .expect("Failed to create socket directory");

    // Initialize Pool Manager
    println!("Initializing Pool Manager...");
    let pool_manager = PoolManager::new(&config).await;
    let pool_manager = Arc::new(RwLock::new(pool_manager));

    let metrics = Metrics::new(config.php.worker_count);

    let logger = Logger::new(
        config.logging.access_log_enabled,
        &config.logging.access_log,
        config.logging.error_log_enabled,
        &config.logging.error_log,
    );

    let rate_limiter = RateLimiter::new(
        config.rate_limit.enabled,
        config.rate_limit.requests_per_minute,
        config.rate_limit.burst_size,
    );

    // Initialize Job Queue (only if enabled)
    let job_queue: Option<Arc<JobQueue>> = if config.queue.enabled {
        let queue = Arc::new(JobQueue::new(config.queue.max_jobs));
        println!("Queue System initialized (max jobs: {})", config.queue.max_jobs);
        Some(queue)
    } else {
        println!("Queue System DISABLED in config");
        None
    };

    // Initialize Job Handlers Registry (only if queue enabled)
    let handler_registry: Option<Arc<HandlerRegistry>> = if config.queue.enabled {
        let registry = Arc::new(HandlerRegistry::new());
        println!("Job Handlers Registry initialized");
        Some(registry)
    } else {
        None
    };


    // Initialize Secure DB Proxy (Fase 2)
    if config.db_proxy.enabled {
        let db_config = config.clone();
        tokio::spawn(async move {
            if let Err(e) = db_proxy::DbProxy::start(&db_config).await {
                eprintln!("❌ DB Proxy failed to start: {}", e);
            }
        });
    }

    let state = AppState {
        config: Arc::new(RwLock::new(Arc::new(config.clone()))),
        pool_manager: pool_manager.clone(),
        metrics: Arc::new(metrics),
        logger: Arc::new(logger),
        rate_limiter: Arc::new(rate_limiter),
        queue: job_queue.clone(),
    };

    // Start Proactive Anti-OOM Engine (/proc/[pid]/status + cgroups v2 + graceful worker recycling)
    AntiOomEngine::start_monitor(state.config.clone(), state.pool_manager.clone());

    // Build Router
    //let mut app = Router::new()
    //    .route("/", get(php_handler).post(php_handler))
    //    .route("/*path", get(php_handler).post(php_handler))
    //    .route("/health", get(health_handler))
    //    .route("/metrics", get(metrics_handler))
    //    .route("/reload", get(reload_handler));

    // Build Router (mendukung seluruh HTTP method REST: GET, POST, PUT, PATCH, DELETE, OPTIONS, HEAD)
    let mut app = Router::new()
        .route("/", any(php_handler))
        .route("/*path", any(php_handler));

    // Add admin routes with authentication (reads live token from AppState)
    if config.queue.enabled {
        let admin_routes = Router::new()
            .route("/health", get(health_handler))
            .route("/metrics", get(metrics_handler))
            .route("/reload", get(reload_handler))
            .route("/api/queue/submit", post(handlers::submit_job))
            .route("/api/queue/status/:id", get(handlers::get_job_status))
            .layer(axum_middleware::from_fn_with_state(
                state.clone(),
                admin_auth_middleware,
            ));

        app = app.merge(admin_routes);
        println!("Queue API routes registered WITH authentication");
    } else {
        let admin_routes = Router::new()
            .route("/health", get(health_handler))
            .route("/metrics", get(metrics_handler))
            .route("/reload", get(reload_handler))
            .layer(axum_middleware::from_fn_with_state(
                state.clone(),
                admin_auth_middleware,
            ));
        app = app.merge(admin_routes);
        println!("Queue API routes DISABLED");
    }

    let app = app.with_state(state.clone());

    // compression middleware
    let app = if config.compression.enabled {
        let level = CompressionLevel::Precise(config.compression.level.clamp(1, 9) as i32);
        let min_size = config.compression.min_size_bytes.min(u16::MAX as usize) as u16;
        app.layer(
            CompressionLayer::new()
                .quality(level)
                .compress_when(SizeAbove::new(min_size))
        )
    } else {
        app
    };

    let addr = format!("{}:{}", config.server.host, config.server.port);
    println!("Listening on http://{}", addr);
    println!("Anti-OOM system active!");
    println!("Worker pool: {} workers with round-robin load balancing", config.php.worker_count);
    println!("Request timeout: {}ms", config.php.timeout_ms);
    println!("Health check: http://{}/health", addr);
    println!("Metrics: http://{}/metrics", addr);

    // Logging config
    println!("Logging Configuration:");
    println!("  - Level:      {}", config.logging.level);
    println!("  - Access Log: {}", if config.logging.access_log_enabled { 
        format!("Enabled ({})", config.logging.access_log) 
    } else { 
        "Disabled".to_string() 
    });
    println!("  - Error Log:  {}", if config.logging.error_log_enabled { 
        format!("Enabled ({})", config.logging.error_log) 
    } else { 
        "Disabled".to_string() 
    });

    // Rate limit
    println!("Rate Limiting: {}", if config.rate_limit.enabled { 
        format!("Enabled ({} req/min, burst: {})", 
            config.rate_limit.requests_per_minute,
            config.rate_limit.burst_size)
    } else { 
        "Disabled".to_string() 
    });

    // Security Headers
    println!("Security Headers:");
    println!("  - X-Frame-Options: {}", config.security.x_frame_options.as_deref().unwrap_or("Disabled"));
    println!("  - X-Content-Type-Options: {}", if config.security.x_content_type_options { "Enabled" } else { "Disabled" });
    println!("  - X-XSS-Protection: {}", if config.security.x_xss_protection { "Enabled" } else { "Disabled" });
    println!("  - Content-Security-Policy: {}", if config.security.content_security_policy.is_some() { "Enabled" } else { "Disabled" });
    println!("  - Referrer-Policy: {}", config.security.referrer_policy.as_deref().unwrap_or("Disabled"));

    // Compression
    println!("Compression: {}", if config.compression.enabled {
        format!("Enabled (level: {}, min: {} bytes)", 
            config.compression.level,
            config.compression.min_size_bytes)
    } else {
        "Disabled".to_string()
    });

    // HTTPS
    if config.server.tls.enabled {
        println!("HTTPS: Enabled (port {})", config.server.https_port);
        println!("  - Certificate: {}", config.server.tls.cert_path);
        println!("  - Key: {}", config.server.tls.key_path);
    } else {
        println!("HTTPS: Disabled");
    }

    // Start Background Queue Worker (only if enabled)
    let queue_poll_interval_ms = config.queue.poll_interval_ms;
    if let (Some(queue_worker), Some(handlers)) = (job_queue.clone(), handler_registry.clone()) {
        tokio::spawn(async move {
            println!("[Queue Worker] Background worker started with Handlers!");
            loop {
                tokio::time::sleep(Duration::from_millis(queue_poll_interval_ms)).await;
                
                if let Some(job_id) = queue_worker.dequeue().await {
                    println!("[Queue Worker] Processing job: {}", job_id);
                    queue_worker.mark_processing(&job_id).await;
                    
                    if let Some(job) = queue_worker.get_status(&job_id).await {
                        match handlers.execute(&job.task, job.payload.clone()) {
                            Ok(result) => {
                                queue_worker.mark_completed(&job_id, result).await;
                            }
                            Err(error) => {
                                println!("[Queue Worker] Job failed: {}", error);
                                queue_worker.mark_failed(&job_id, error).await;
                            }
                        }
                    }
                }
            }
        });
    } else {
        println!("[Queue Worker] DISABLED (queue is off)");
    }

    // Graceful reload (SIGHUP)
    let state_for_reload = state.clone();
    let config_path = cli.config.clone();
    tokio::spawn(async move {
        let mut sig = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::hangup())
            .expect("Failed to install SIGHUP handler");
        
        loop {
            sig.recv().await;
            println!("\n[SIGHUP] Received reload signal...");
            
            let mut new_config = match Config::load_from_file(&config_path) {
                Ok(c) => c,
                Err(e) => {
                    eprintln!("[Reload] Failed to load config: {}", e);
                    continue;
                }
            };
            
            new_config.apply_env_overrides();
            
            if let Err(e) = new_config.validate() {
                eprintln!("[Reload] Invalid config: {}", e);
                continue;
            }
            
            println!("[Reload] Config reloaded successfully");
            
            {
                let mut config = state_for_reload.config.write().await;
                *config = Arc::new(new_config.clone());
            }

            state_for_reload
                .rate_limiter
                .update_config(
                    new_config.rate_limit.enabled,
                    new_config.rate_limit.requests_per_minute,
                    new_config.rate_limit.burst_size,
                )
                .await;

            if let Some(ref q) = state_for_reload.queue {
                q.set_max_jobs(new_config.queue.max_jobs);
            }
            
            let pools_snapshot = {
                let mut pm = state_for_reload.pool_manager.write().await;
                pm.update_routing_table(&new_config);
                pm.pools
                    .iter()
                    .map(|(k, v)| (k.clone(), v.clone()))
                    .collect::<Vec<_>>()
            };

            for (name, pool_arc) in pools_snapshot {
                println!("[Reload] Reloading pool '{}'...", name);
                let pool_specific_config = if let Some(pc) = new_config.pools.iter().find(|p| &p.name == &name) {
                    PoolManager::build_pool_config(&new_config, pc)
                } else {
                    new_config.clone()
                };
                if let Err(e) = worker_pool::WorkerPool::reload_pool(&pool_arc, &pool_specific_config).await {
                    eprintln!("[Reload] Failed to reload pool '{}': {}", name, e);
                }
            }
        }
    });

    // Cloud-Native Graceful Shutdown Coordinator (SIGINT / Ctrl+C & SIGTERM from Docker/Kubernetes)
    use axum_server::tls_rustls::RustlsConfig;
    let https_handle = axum_server::Handle::new();
    let https_handle_for_signal = https_handle.clone();
    let shutdown_notify = Arc::new(tokio::sync::Notify::new());
    let shutdown_notify_waiter = shutdown_notify.clone();

    tokio::spawn(async move {
        let mut sigterm = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to install SIGTERM handler");

        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                println!("\n[Server] Received SIGINT (Ctrl+C), draining active connections...");
            }
            _ = sigterm.recv() => {
                println!("\n[Server] Received SIGTERM (Container Stop), draining active connections...");
            }
        }

        https_handle_for_signal.graceful_shutdown(Some(Duration::from_secs(10)));
        shutdown_notify.notify_waiters();
    });

    // HTTPS setup
    if let Some(https_listener) = https_std_listener {
        println!("Setting up HTTPS server...");
        
        let https_addr: std::net::SocketAddr = format!("{}:{}", config.server.host, config.server.https_port)
            .parse()
            .expect("Invalid HTTPS address");
        
        let rustls_config = RustlsConfig::from_pem_file(
            &config.server.tls.cert_path,
            &config.server.tls.key_path,
        )
        .await
        .expect("Failed to load TLS config");
        
        println!("HTTPS (HTTP/2) listening on https://{}", https_addr);
        
        let app_clone = app.clone();
        let pool_manager_for_https = state.pool_manager.clone();
        tokio::spawn(async move {
            if let Err(e) = axum_server::from_tcp_rustls(https_listener, rustls_config)
                .unwrap()
                .handle(https_handle)
                .serve(app_clone.into_make_service_with_connect_info::<SocketAddr>())
                .await
            {
                eprintln!("❌ HTTPS server failed on {}: {}", https_addr, e);
                let pm = pool_manager_for_https.read().await;
                pm.stop_all().await;
                std::process::exit(1);
            }
        });
    }

    // Start HTTP server using pre-bound listener with TCP_NODELAY (prevents 200ms Nagle +
    // Delayed-ACK stalls on small JSON/HTTP responses) and graceful connection draining
    if let Err(e) = axum::serve(
        listener,
        app.into_make_service_with_connect_info::<SocketAddr>(),
    )
    .tcp_nodelay(true)
    .with_graceful_shutdown(async move {
        shutdown_notify_waiter.notified().await;
    })
    .await
    {
        eprintln!("❌ HTTP server failed: {}", e);
        let pm = state.pool_manager.read().await;
        pm.stop_all().await;
        std::process::exit(1);
    }

    // Stop all PHP workers cleanly after HTTP & HTTPS servers finish draining in-flight requests
    println!("[Server] Active HTTP connections drained. Stopping PHP worker pools...");
    let pm = state.pool_manager.read().await;
    pm.stop_all().await;
    println!("[Server] Shutdown complete.");
}