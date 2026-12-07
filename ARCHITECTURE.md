# Dokumentasi Arsitektur Lengkap bakpiaRun

Dokumen ini menjelaskan arsitektur teknis **bakpiaRun** secara menyeluruh dalam dua bagian utama:
1. **Bagian 1: Arsitektur Alur Kerja Sistem (System Workflow Architecture)** — menjelaskan bagaimana sistem berjalan dari ujung ke ujung beserta peran setiap komponen di dalamnya.
2. **Bagian 2: Arsitektur Kode (Codebase Architecture)** — menjelaskan struktur direktori, pembagian modul Rust dan PHP, relasi antar-*struct*, model konkurensi memori, serta protokol komunikasi internal.

---

## Daftar Isi

- [Bagian 1: Arsitektur Alur Kerja Sistem](#bagian-1-arsitektur-alur-kerja-sistem)
  - [1.1 Paradigma Dasar: Dual-Layer Cloud-Native Runtime](#11-paradigma-dasar-dual-layer-cloud-native-runtime)
  - [1.2 Diagram Arsitektur Sistem Utuh](#12-diagram-arsitektur-sistem-utuh)
  - [1.3 Alur Kerja Request dari Ujung ke Ujung (Request Lifecycle)](#13-alur-kerja-request-dari-ujung-ke-ujung-request-lifecycle)
  - [1.4 Penjelasan Detail Setiap Komponen Sistem](#14-penjelasan-detail-setiap-komponen-sistem)
- [Bagian 2: Arsitektur Kode (Codebase Architecture)](#bagian-2-arsitektur-kode-codebase-architecture)
  - [2.1 Peta Direktori Proyek](#21-peta-direktori-proyek)
  - [2.2 Diagram Relasi Modul dan Hierarki State Konkurensi](#22-diagram-relasi-modul-dan-hierarki-state-konkurensi)
  - [2.3 Bedah Modul Sisi Rust (`src-server/src/`)](#23-bedah-modul-sisi-rust-src-serversrc)
  - [2.4 Bedah Modul Sisi PHP Worker dan Library (`src-worker/` & `lib/`)](#24-bedah-modul-sisi-php-worker-dan-library-src-worker--lib)
  - [2.5 Spesifikasi Protokol Komunikasi Internal](#25-spesifikasi-protokol-komunikasi-internal)
  - [2.6 Arsitektur Kontainer dan Lab Evaluasi (`Dockerfile` & `benchmarks/`)](#26-arsitektur-kontainer-dan-lab-evaluasi-dockerfile--benchmarks)

---
---

<a id="bagian-1-arsitektur-alur-kerja-sistem"></a>

# Bagian 1: Arsitektur Alur Kerja Sistem

## 1.1 Paradigma Dasar: Dual-Layer Cloud-Native Runtime

Pada arsitektur tradisional (seperti Nginx + PHP-FPM), web server dan manajer proses PHP berjalan sebagai dua sistem terpisah yang tidak saling memahami beban kerja maupun tekanan memori kontainer. Semua request dilempar ke satu kolam pekerja yang sama (*workload-agnostic*), dan setiap request harus membangun ulang konteks dari nol (*share-nothing*).

**bakpiaRun** menggantikan pendekatan tersebut dengan arsitektur **Dual-Layer Runtime**:

1. **Layer 1 — Control & Ingress Plane (Bahasa Rust: `Axum` + `Tokio` + `Hyper`)**  
   Berfungsi sebagai pintu masuk jaringan berkecepatan tinggi (*non-blocking event-driven I/O*), pelayan aset statis langsung, pembatas laju trafik (*rate limiter*), pengarah beban kerja cerdas (*Workload-Aware Router*), pengawas proses (*Process Supervisor*), penjaga memori proaktif (*Proactive Anti-OOM Engine*), antrean tugas asinkron (*Async Job Queue*), serta proxy koneksi database (*Secure DB Proxy*).

2. **Layer 2 — Execution Data Plane (Persistent PHP 8.3 CLI Workers)**  
   Sekumpulan proses `php8.3` mode CLI yang dinyalakan sejak awal oleh Rust dan terus hidup di memori (*warm state*). Worker tidak pernah dimatikan selesai melayani satu request, melainkan langsung siap menerima request berikutnya melalui pipa memori kernel **Unix Domain Socket (UDS)** yang tetap terbuka (*keep-alive*).

---

## 1.2 Diagram Arsitektur Sistem Utuh

### Diagram Visual (Mermaid)

```mermaid
flowchart TD
    Client["Client / Browser / API Consumer"]

    subgraph RustLayer["Layer 1: Rust Control & Ingress Plane (bakpiarun-server)"]
        Ingress["HTTP/1.1 & HTTPS (HTTP/2 TLS) Listener"]
        SecRate["Rate Limiter (Token Bucket) & Security Headers"]
        StaticSrv["Static File Engine (CSS, JS, Images, Fonts)"]
        Router["Workload-Aware Router (1. HTTP Headers -> 2. URL Patterns)"]

        subgraph Pools["Multi-Pool Supervisor & Lock-Free Dispatcher"]
            FastPool["Fast Pool (Idle-First Atomic Dispatch)"]
            HeavyPool["Heavy Pool (Isolated Workers & Higher Timeout)"]
        end

        AntiOOM["Proactive Anti-OOM Engine (/proc/pid/status + cgroups v2)"]
        JobQueue["Bounded Async Job Queue (/api/queue/*)"]
        DbProxy["Secure MySQL/MariaDB Wire Proxy (127.0.0.1:3307)"]
        Telemetry["Observability (/health JSON & /metrics Prometheus)"]
    end

    subgraph PhpLayer["Layer 2: Persistent Execution Data Plane (PHP 8.3 CLI)"]
        FastWorkers["Fast PHP Workers (/tmp/bakpiarun/fast/worker_*.sock)"]
        HeavyWorkers["Heavy PHP Workers (/tmp/bakpiarun/heavy/worker_*.sock)"]
    end

    ExtDB[("Backend MySQL / MariaDB Server")]

    Client -->|"HTTP :8080 / HTTPS :8443"| Ingress
    Ingress --> SecRate
    SecRate -->|"File Statis"| StaticSrv
    StaticSrv -->|"Response + ETag"| Client
    SecRate -->|"Request Dinamis PHP"| Router

    Router -->|"Trafik Ringan"| FastPool
    Router -->|"Trafik Berat"| HeavyPool

    FastPool <-->|"Keep-Alive UDS (4B Len + JSON)"| FastWorkers
    HeavyPool <-->|"Keep-Alive UDS (4B Len + JSON)"| HeavyWorkers

    AntiOOM -.->|"Pantau VmRSS & Graceful Recycle"| FastPool
    AntiOOM -.->|"Pantau VmRSS & Graceful Recycle"| HeavyPool

    FastWorkers -.->|"HTTP Lokal :8080"| JobQueue
    FastWorkers -->|"TCP Loopback :3307"| DbProxy
    HeavyWorkers -->|"TCP Loopback :3307"| DbProxy
    DbProxy <-->|"Pooled Connections"| ExtDB
```

### Diagram Teks (ASCII)

```text
                        [ Klien HTTP/1.1 & HTTPS (HTTP/2) ]
                                         |
                                         v
+---------------------------------------------------------------------------------+
|                 LAYER 1: RUST ENGINE (Axum + Tokio + Rustls)                    |
|                                                                                 |
|  1. Rate Limiter (Token Bucket per IP) & Middleware Autentikasi Admin           |
|  2. Static File Interceptor --> Jika file statis, langsung dilayani oleh Rust   |
|  3. Path Resolver & Front Controller Fallback (/api/v1/books -> /index.php)     |
|  4. Workload-Aware Router:                                                      |
|       - Prioritas 1: Cek Atribut HTTP Header (mis. X-Workload: heavy)           |
|       - Prioritas 2: Cek Pola URL (mis. /heavy-*, /api/report/*)                |
|             |                                             |                     |
|             v (Jalur Cepat)                               v (Jalur Berat)       |
|     [ Fast Worker Pool ]                          [ Heavy Worker Pool ]         |
|     Idle-First Atomic Dispatch                    Idle-First Atomic Dispatch    |
|             |                                             |                     |
|  5. Proactive Anti-OOM Engine (/proc/[pid]/status VmRSS + cgroups v2)           |
|  6. Async Job Queue (In-Memory Bounded) & Secure DB Proxy (127.0.0.1:3307)      |
+-------------|---------------------------------------------|---------------------+
              | Keep-Alive UDS                              | Keep-Alive UDS
              v                                             v
+-------------------------------+             +-----------------------------------+
| Fast Pool PHP 8.3 Workers     |             | Heavy Pool PHP 8.3 Workers        |
| - Closure Scope Sandbox       |             | - Closure Scope Sandbox           |
| - Laravel Persistent Bridge   |             | - Auto RAM Reclaim (gc_mem_caches)|
| - Anti-PHP2Shell INI Sandbox  |             | - Anti-PHP2Shell INI Sandbox      |
+-------------------------------+             +-----------------------------------+
              |                                             |
              +------------------> [127.0.0.1:3307] <-------+
                                          |
                                          v
                           [ Pooled MySQL / MariaDB Server ]
```

---

## 1.3 Alur Kerja Request dari Ujung ke Ujung (Request Lifecycle)

Berikut adalah urutan langkah yang terjadi di dalam sistem saat sebuah request masuk hingga respons diterima kembali oleh pengguna:

```mermaid
sequenceDiagram
    participant C as Client
    participant R as Rust HTTP/Router
    participant P as WorkerPool (Atomic)
    participant W as PHP 8.3 Worker (UDS)
    participant O as Anti-OOM Engine

    C->>R: 1. Kirim HTTP Request (GET/POST/PUT/dll.)
    R->>R: 2. Cek Rate Limit IP & Sanitasi Path (anti "..")
    alt Request adalah File Statis (.css, .js, .png)
        R-->>C: Langsung kirim file dari disk + ETag & Cache-Control
    else Request Dinamis PHP / Clean URL
        R->>R: 3. Klasifikasi Pool (Cek HTTP Header lalu URL Pattern)
        R->>R: 4. Baca Body / Multipart Upload & Simpan Temp File
        R->>P: 5. Pilih Worker (Lock-Free Idle-First compare_exchange)
        P-->>R: Worker Terpilih + InFlightGuard (in_flight + 1)
        R->>W: 6. Kirim Frame [4-Byte Panjang + JSON Request] via Keep-Alive UDS
        W->>W: 7. Injeksi Superglobals & Eksekusi di Isolated Closure / Laravel Bridge
        W->>W: 8. Rekam Peak Memory & Jalankan gc_mem_caches() jika > 8 MB
        W-->>R: 9. Balas Frame [4-Byte Panjang + JSON Response]
        R->>R: 10. Lepas InFlightGuard (in_flight - 1) & Catat Latensi Pool
        R->>R: 11. Baca /proc/[pid]/status (VmRSS) & Cek Ambang Batas Memori
        opt VmRSS atau Request Count melewati ambang batas
            R-)O: Spawn Graceful Worker Recycling secara asinkron di background
        end
        R-->>C: 12. Kirim HTTP Response + Security Headers + Set-Cookie (0ms Recycle Delay)
    end
```

### Rincian Tahapan Alur Kerja:

1. **Penerimaan Koneksi Non-Blocking**: Socket TCP pada port `8080` (HTTP) dan `8443` (HTTPS HTTP/2 via `rustls`) sudah di-*bind* lebih awal sebelum worker PHP dinyalakan. Ribuan koneksi konkuren ditangani secara asinkron oleh *event loop* Tokio (`epoll`).
2. **Ekstraksi IP & Pembatasan Laju (*Rate Limiting*)**: Sistem membaca IP asli klien (mendukung pemisahan IP pertama pada header `X-Forwarded-For` atau `X-Real-IP`) lalu memeriksanya ke algoritma *Token Bucket*. Jika kuota habis, server langsung membalas `429 Too Many Requests` tanpa menyentuh PHP.
3. **Intersepsi Aset Statis (*Static Short-Circuit*)**: Jika ekstensi URL merupakan aset statis (`.css`, `.js`, `.png`, `.woff2`, dll.), Rust membacanya langsung dari disk, menghitung `ETag` dan `Last-Modified`, lalu mengirimkannya ke klien. Worker PHP sama sekali tidak terbebani oleh trafik file statis.
4. **Resolusi Skrip & *Front Controller Fallback***: Untuk request dinamis, sistem mencari kecocokan file `.php` di dalam `docroot`. Jika file fisik tidak ditemukan dan opsi `front_controller: true` aktif, *clean URL* (seperti `/api/v1/books/42` pada Laravel atau CodeIgniter 4) otomatis diarahkan ke `{docroot}/index.php` (sedangkan akses ke nama file `.php` fiktif atau pola `..` tetap ditolak dengan `404`).
5. **Klasifikasi *Workload-Aware Router***: Sebelum menyentuh worker, router memeriksa tabel aturan:
   - **Langkah A (Atribut HTTP Header)**: Mencocokkan header request terhadap aturan header tiap pool (misalnya `X-Workload: heavy` atau `X-Pool: fast`).
   - **Langkah B (Pola URL)**: Jika tidak ada header khusus, mencocokkan path URL terhadap daftar `patterns` (misalnya `/heavy-*` masuk ke kolam `heavy`, sisanya `/*` masuk ke kolam `fast`).
6. **Penjadwalan *Lock-Free Idle-First***: Di dalam kolam yang terpilih, dispatcher mencari worker yang tidak sedang `draining` dan sedang menganggur (`in_flight == 0`) menggunakan instruksi atomik CPU `compare_exchange(0, 1)`. Jika seluruh worker sedang sibuk, sistem memilih worker dengan antrean aktif (`in_flight`) paling sedikit.
7. **Pengiriman Data lewat *Persistent Keep-Alive UDS***: Request yang sudah diserialisasi menjadi JSON dikirim melalui koneksi Unix Domain Socket yang terus terbuka milik worker tersebut, diawali 4 byte panjang pesan (*Big-Endian*).
8. **Eksekusi Terisolasi di PHP 8.3 Worker**:
   - Jika aplikasi terdeteksi sebagai proyek **Laravel**, request langsung diteruskan ke `BakpiaLaravelBridge` yang mengeksekusi `Http\Kernel::handle()` di atas instans Laravel yang sudah ter-*boot* sekali di RAM.
   - Jika aplikasi **PHP Native / lainnya**, file dieksekusi di dalam *Isolated Static Closure* sehingga variabel lokal skrip langsung hancur begitu eksekusi selesai dan tidak bocor ke request berikutnya. Jika memori alokasi melewati 8 MB, worker memanggil `gc_collect_cycles()` dan `gc_mem_caches()` untuk mengembalikan halaman memori langsung ke kernel Linux.
9. **Pembaruan Telemetri & Evaluasi Anti-OOM**: Begitu respons diterima Rust, `InFlightGuard` dilepas, waktu respons dicatat ke *ring buffer* metrik pool, dan Rust membaca `/proc/[pid]/status` milik PID worker tersebut untuk memperbarui angka pemakaian RAM fisik OS (`VmRSS`). Jika `VmRSS`, `Peak Memory`, atau jumlah request melewati ambang batas, proses *Graceful Worker Recycling* dijadwalkan di background (`tokio::spawn`) sementara respons HTTP langsung dikirimkan ke klien tanpa jeda tambahan.

---

## 1.4 Penjelasan Detail Setiap Komponen Sistem

### 1. Process Supervisor & Anti-PHP2Shell Sandbox
Komponen pengawas yang bertugas menghidupkan, memeriksa kesehatan (`try_wait`), dan menghidupkan ulang proses PHP worker jika terjadi *crash*. Saat men-*spawn* proses `php8.3`, Supervisor menyuntikkan proteksi keamanan tingkat *engine* melalui argumen `-d`:
- `allow_url_include=0` untuk menutup celah *Remote File Inclusion*.
- `disable_functions=exec,passthru,shell_exec,system,proc_open,popen,pcntl_exec` untuk mematikan fungsi eksekusi shell OS (mitigasi eksploitasi RCE / *PHP2Shell*).
- `open_basedir=...` untuk mengurung akses baca/tulis sistem berkas PHP hanya pada direktori aplikasi, direktori `lib` bakpiaRun, dan `/tmp` (memblokir pembacaan berkas sensitif OS seperti `/etc/passwd`).

### 2. Workload-Aware Multi-Pool Router
Komponen isolasi beban kerja yang mencegah fenomena *Head-of-Line (HoL) Blocking* dan *Noisy Neighbor*. Setiap pool memiliki jumlah pekerja (`worker_count`), batas memori (`memory_limit_mb`), batas siklus hidup (`max_requests`), dan batas waktu tunggu (`timeout_ms`) sendiri-sendiri. Antrean panjang di kolam `heavy` tidak akan pernah mengambil jatah worker milik kolam `fast`.

### 3. Proactive Anti-OOM Engine & Graceful Worker Recycling
Mesin manajemen memori ruang pengguna (*user-space*) yang bekerja melalui dua jalur sekaligus (evaluasi pasca-request dan *background monitor* periodik):
- **Pemantauan Tingkat Proses (`/proc/[pid]/status`)**: Mengukur `VmRSS` (*Resident Set Size* — RAM fisik riil proses di Linux, termasuk alokasi ekstensi C yang tidak terlihat oleh `memory_get_usage()` PHP) dan `VmHWM` (*High Water Mark*).
- **Pemantauan Tingkat Kontainer (`cgroups v2`)**: Membaca `/sys/fs/cgroup/memory.current` dan `/sys/fs/cgroup/memory.max` (beserta fallback otomatis ke `cgroups v1` dan `/proc/meminfo` jika dijalankan di luar kontainer). Jika pemakaian RAM kontainer melewati `cgroup_threshold_percent` (misal 85%), mesin otomatis mencari dan mendaur ulang worker dengan `VmRSS` terbesar.
- **Mekanisme *Graceful Recycling***: Menyetel flag atomik `draining = true` agar router melompati worker tersebut untuk tugas baru, menunggu hingga `in_flight == 0`, menghentikan proses lama, lalu langsung menyalakan proses pengganti yang bersih.

### 4. Secure MySQL/MariaDB Wire-Protocol Proxy (`127.0.0.1:3307`)
Proxy database internal berbahasa Rust yang berbicara langsung menggunakan protokol biner asli MySQL 4.1:
- **Credential Masking & Loopback Guard**: Hanya menerima koneksi dari `127.0.0.1`. Aplikasi PHP cukup terhubung ke port lokal `3307` tanpa perlu menyimpan username/password database produksi yang asli.
- **Connection Multiplexing & Transaction Pinning**: Query biasa berbagi pakai kolam koneksi (`mysql_async::Pool`) secara bergantian agar hemat slot koneksi database. Namun begitu aplikasi memulai `BEGIN`, `START TRANSACTION`, `SET autocommit=0`, `LOCK TABLES`, atau `USE db`, proxy otomatis mengunci (*pin*) satu koneksi backend khusus untuk sesi tersebut hingga `COMMIT` / `ROLLBACK` selesai (serta melakukan *auto-rollback* jika koneksi klien terputus di tengah transaksi).
- **Native Binary Prepared Statements**: Menangani penuh opcode `COM_STMT_PREPARE` (`0x16`), `COM_STMT_EXECUTE` (`0x17`), `COM_STMT_SEND_LONG_DATA` (`0x18`), `COM_STMT_CLOSE` (`0x19`), `COM_STMT_RESET` (`0x1A`), hingga koneksi persisten `COM_RESET_CONNECTION` (`0x1F`) dan `COM_CHANGE_USER` (`0x11`) tanpa penggabungan string manual sehingga 100% aman dari SQL Injection.

### 5. Bounded Async In-Memory Job Queue
Sistem antrean latar belakang di memori Rust yang diekspos melalui `/api/queue/submit` dan `/api/queue/status/:id`. Dilindungi oleh kapasitas maksimum `max_jobs` (otomatis menolak lonjakan berlebih dengan `HTTP 429` dan membersihkan riwayat job selesai paling tua) serta memakai sistem **Handler Whitelist Registry** sehingga hanya tugas yang sudah didaftarkan secara resmi di kode server yang boleh dijalankan.

### 6. Observabilitas & Cloud-Native Lifecycle Manager
- **Endpoint `/health`**: Menyajikan JSON lengkap berisi status tiap pool, PID, `proc_rss_mb`, `recycle_count`, status `cgroup_memory`, dan ringkasan latensi `avg`/`P50`/`P95`/`P99`/`max` per pool.
- **Endpoint `/metrics`**: Menyajikan metrik standar **Prometheus** (counter request/error per pool, gauge `VmRSS` & `cgroups v2`, serta histogram distribusi latensi).
- **Zero-Downtime Reload & Graceful Shutdown**: Mendukung *rolling reload* satu per satu tanpa memutus trafik melalui endpoint `/reload` atau sinyal `SIGHUP`, serta menangkap sinyal `SIGTERM` (standar penghentian pod Docker/Kubernetes) dan `SIGINT` untuk menguras koneksi aktif sebelum mematikan worker.

---
---

<a id="bagian-2-arsitektur-kode-codebase-architecture"></a>

# Bagian 2: Arsitektur Kode (Codebase Architecture)

## 2.1 Peta Direktori Proyek

```text
bakpiarun/
├── Dockerfile                         # Multi-stage build (Alpine 3.21 Rust Builder + PHP 8.3 CLI Runtime)
├── .dockerignore                      # Filter konteks build Docker
├── README.md                          # Dokumentasi pengantar dua bahasa (Inggris & Indonesia)
├── ARCHITECTURE.md                    # Dokumen arsitektur sistem & kode (berkas ini)
│
├── config/                            # Pusat konfigurasi YAML (tanpa hardcode di source code)
│   ├── bakpiarun.yaml                 # Konfigurasi utama pengembangan/produksi host
│   ├── bakpiarun.docker.yaml          # Konfigurasi khusus di dalam image Docker
│   └── bakpiarun.example.yaml         # Template referensi konfigurasi
│
├── src-server/                        # LAYER 1: Proyek Cargo Rust (bakpiarun-server)
│   ├── Cargo.toml                     # Definisi dependensi crate Rust
│   └── src/
│       ├── main.rs                    # Entry point, pre-bind socket, router Axum, SIGHUP & SIGTERM
│       ├── config.rs                  # Deserialisasi YAML, env override, & validasi ketat
│       ├── types.rs                   # Kontrak struct IPC (PhpRequest, PhpResponse) & AppState
│       ├── handlers.rs                # Handler HTTP utama, /health, /metrics, /reload, & /api/queue
│       ├── static_file.rs             # Pelayan file statis, MIME, ETag, & Front Controller resolver
│       ├── pool_manager.rs            # Multi-pool orchestrator & Workload-Aware Router
│       ├── worker_pool.rs             # Lock-free Idle-First dispatcher, InFlightGuard, & rolling reload
│       ├── worker.rs                  # Lifecycle proses PHP, /proc reader, & Anti-PHP2Shell flags
│       ├── ipc.rs                     # Komunikasi biner Keep-Alive UDS (cancel-safe & auto-reconnect)
│       ├── anti_oom.rs                # Pembaca /proc/[pid]/status, cgroups v2, & background monitor
│       ├── metrics.rs                 # Circular ring buffer latensi P50/P95/P99 & histogram Prometheus
│       ├── rate_limiter.rs            # Algoritma Token Bucket per-IP dengan pembersihan memori otomatis
│       ├── security.rs                # Injeksi HTTP security response headers
│       ├── logger.rs                  # Pencatat access/error log ke file maupun /dev/stdout & stderr
│       ├── queue.rs                   # Struktur data antrean kerja asinkron berbatas max_jobs
│       ├── middleware/
│       │   ├── mod.rs                 # Deklarasi submodul middleware
│       │   └── admin_auth.rs          # Autentikasi token endpoint admin (X-Admin-Token & Bearer)
│       ├── job_handlers/
│       │   ├── mod.rs                 # Trait JobHandler & Whitelist HandlerRegistry
│       │   ├── email.rs               # Contoh handler pengiriman email asinkron
│       │   └── report.rs              # Contoh handler pembuatan laporan asinkron
│       └── db_proxy/
│           ├── mod.rs                 # Server TCP proxy, SessionState, & Transaction Pinning
│           └── mysql_protocol.rs      # Encoder/decoder paket protokol biner & teks MySQL 4.1
│
├── src-worker/                        # LAYER 2: Bootstrapper Pekerja PHP Persisten
│   └── worker.php                     # Daemon UDS keep-alive, closure sandbox, & GC reclaimer
│
├── lib/                               # Pustaka Pendukung PHP Runtime
│   ├── BakpiaLaravelBridge.php        # Adapter persistent worker untuk Laravel 8 s.d. 12
│   ├── BakpiaPhpInfoFormatter.php     # Perapi output phpinfo() CLI menjadi tabel HTML berlogo
│   ├── BakpiaQueue.php                # Klien SDK PHP untuk mengirim job ke antrean Rust
│   └── assets/
│       └── bakpiarun-logo.png         # Aset resmi logo untuk injeksi halaman internal
│
├── public/                            # Document root default & skrip verifikasi
│   ├── index.php                      # Halaman uji utama
│   ├── heavy-db.php                   # Simulasi beban memori besar (62 MB)
│   ├── thesis-check.php               # Endpoint verifikasi hardening keamanan & header kustom
│   └── bench/                         # Endpoint standar pengujian komparatif (light, heavy, leak)
│
└── benchmarks/                        # Lab Evaluasi Komparatif Bab 4 Tesis (Grafana k6)
    ├── docker-compose.benchmark.yaml  # Orkestrasi kontainer identik (bakpiaRun vs PHP-FPM vs FrankenPHP)
    ├── Dockerfile.phpfpm              # Kontainer pembanding Nginx + PHP-FPM 8.3
    ├── Dockerfile.frankenphp          # Kontainer pembanding FrankenPHP 8.3
    ├── configs/                       # Konfigurasi setara (20 worker, OPcache identik, 384MB RAM)
    ├── k6/                            # 3 skenario uji k6 (Baseline, Mixed Workload, Anti-OOM Stress)
    └── run_benchmarks.sh              # Otomatisasi eksekusi uji & pembuat tabel laporan Markdown
```

---

## 2.2 Diagram Relasi Modul dan Hierarki State Konkurensi

Salah satu kunci tingginya *throughput* dan rendahnya latensi `P99` pada **bakpiaRun** adalah desain kepemilikan memori (*concurrency & lock hierarchy*) di Rust yang menghindari penguncian global (*no global pool bottleneck*):

```mermaid
classDiagram
    class AppState {
        +Arc~Mutex~Config~~ config
        +Arc~Mutex~PoolManager~~ pool_manager
        +Arc~Mutex~Metrics~~ metrics
        +Arc~Logger~ logger
        +Arc~RateLimiter~ rate_limiter
        +Option~Arc~JobQueue~~ queue
    }

    class PoolManager {
        +HashMap~String, Arc~Mutex~WorkerPool~~~ pools
        +Vec~RoutingRule~ routing_table
        +get_pool_name_for_request(path, headers) Option~String~
    }

    class WorkerPool {
        +Vec~Arc~Mutex~Worker~~~ workers
        -Vec~WorkerSlot~ slots
        +Config config
        -AtomicUsize current_index
        +get_next_worker() (usize, Arc~Mutex~Worker~, InFlightGuard)
        +reload(config) Result
    }

    class WorkerSlot {
        +Arc~AtomicUsize~ in_flight
        +Arc~AtomicBool~ draining
    }

    class Worker {
        +usize index
        +Option~Child~ process
        +Option~u32~ pid
        +String socket_path
        +u64 requests_handled
        +u64 rss_bytes
        +u64 recycle_count
        +Arc~AtomicUsize~ in_flight
        +Arc~AtomicBool~ draining
        +Arc~Mutex~Option~UnixStream~~~ ipc_stream
        +graceful_recycle(config) Result
    }

    AppState --> PoolManager
    PoolManager "1" *-- "many" WorkerPool
    WorkerPool "1" *-- "many" WorkerSlot : Lock-Free Dispatch
    WorkerPool "1" *-- "many" Worker : Per-Worker Isolated Lock
    WorkerSlot ..> Worker : Berbagi AtomicUsize & AtomicBool
```

### Mengapa Desain Konkurensi Ini Bebas *Lock Contention*?
1. **Isolasi Kunci Per-Worker (`Vec<Arc<Mutex<Worker>>>`)**: `WorkerPool` tidak membungkus daftar worker dalam satu kunci tunggal saat eksekusi. Setiap `Worker` memiliki `Mutex` miliknya sendiri. Jika Worker #0 di kolam `heavy` sedang menjalani daur ulang proses (*recycling*), Worker #1 hingga #7 sama sekali tidak ikut tertahan.
2. **Pemilihan Pekerja Tanpa Kunci (`WorkerSlot` Atomics)**: `WorkerPool::get_next_worker()` hanya membaca `AtomicBool` (`draining`) dan mengeksekusi `AtomicUsize::compare_exchange(0, 1)` pada `in_flight` tanpa perlu mengunci `Mutex<Worker>` untuk mengetahui worker mana yang sedang kosong.
3. **Pemisahan Kunci Pipa Socket (`ipc_stream: Arc<Mutex<Option<UnixStream>>>`)**: Pipa I/O Unix Domain Socket dipisahkan dari metadata `Worker`, sehingga pembacaan metrik `/health` atau pemeriksaan Anti-OOM tidak mengganggu aliran byte di dalam socket yang sedang aktif.

---

## 2.3 Bedah Modul Sisi Rust (`src-server/src/`)

Berikut rincian tanggung jawab teknis serta struktur data/fungsi utama di setiap berkas Rust:

| Berkas Modul | Struct / Fungsi Utama | Tanggung Jawab Teknis |
| :--- | :--- | :--- |
| **`main.rs`** | `main()`, `Cli` | Membaca argumen CLI, memvalidasi YAML, melakukan *pre-bind* socket HTTP/HTTPS agar bebas *orphan worker* jika port bentrok, menginisialisasi seluruh subsistem (`PoolManager`, `AntiOomEngine`, `DbProxy`, `JobQueue`), mendaftarkan route Axum (`any(php_handler)`), serta menangani sinyal `SIGHUP` (reload) dan `SIGINT`/`SIGTERM` (graceful drain). |
| **`config.rs`** | `Config`, `PoolConfig`, `AntiOomConfig`, `PhpConfig`, `DbProxyConfig` | Memetakan seluruh isi `bakpiarun.yaml` ke tipe data Rust yang ketat menggunakan `serde_yaml`, menerapkan *override* dari *environment variables* (`BAKPIARUN_*`), dan menjalankan validasi aturan bisnis (`Config::validate`). |
| **`types.rs`** | `AppState`, `PhpRequest`, `PhpResponse`, `FileInfo` | Mendefinisikan kontrak struktur JSON yang dipertukarkan antara Rust dan PHP melalui UDS, termasuk deserializer toleran untuk header (`{}` maupun `[]`) dan daftar multi-header `cookies`. |
| **`handlers.rs`** | `php_handler`, `health_handler`, `metrics_handler`, `reload_handler`, `submit_job` | Mengoordinasikan alur HTTP: pemeriksaan rate limit, pelayan aset statis, ekstraksi form/multipart upload (beserta penghapusan otomatis file temporary seusai request), pemanggilan IPC dengan *timeout* per-pool, pemicu daur ulang worker asinkron, serta penyajian JSON `/health` dan teks Prometheus `/metrics`. |
| **`static_file.rs`** | `is_static_file`, `serve_static_file`, `find_php_file` | Mendeteksi lebih dari 30 tipe MIME aset statis, mencegah serangan *path traversal* (`..`), menghitung `ETag` & `Last-Modified`, serta menerapkan logika pencarian skrip PHP termasuk *Front Controller fallback* (`/index.php`). |
| **`pool_manager.rs`** | `PoolManager`, `RoutingRule`, `get_pool_name_for_request` | Membangun konfigurasi spesifik tiap pool (direktori socket terpisah `/tmp/bakpiarun/<pool>`, batas memori, dan timeout masing-masing) serta menjalankan pencocokan klasifikasi trafik 2 tahap (HTTP Header -> URL Pattern). |
| **`worker_pool.rs`** | `WorkerPool`, `WorkerSlot`, `InFlightGuard`, `get_next_worker`, `reload` | Mengimplementasikan algoritma penjadwalan *Lock-Free Idle-First / Least-Loaded*, penjaga penghitung request aktif berbasis RAII (`Drop` otomatis mengurangi `in_flight`), serta prosedur *True Zero-Downtime Rolling Reload*. |
| **`worker.rs`** | `Worker`, `start`, `stop`, `should_restart`, `graceful_recycle` | Mengelola proses anak (`tokio::process::Child`), menyuntikkan argumen keamanan `-d` (`allow_url_include`, `disable_functions`, `open_basedir` pintar yang mengenali root framework), memperbarui `VmRSS`, dan menjalankan prosedur daur ulang bertahap. |
| **`ipc.rs`** | `send_to_php_worker`, `write_frame` | Mengirim dan menerima frame pesan di atas koneksi UDS *keep-alive*. Menggunakan pola *cancel-safe* (`guard.take()`) agar socket tidak pernah tertinggal dalam kondisi korup saat terjadi timeout, ditambah kemampuan *auto-reconnect* transparan 1 kali jika pipa lama terputus. |
| **`anti_oom.rs`** | `AntiOomEngine`, `read_process_proc_status`, `read_cgroup_v2_memory` | Membaca berkas kernel `/proc/[pid]/status` (`VmRSS`, `VmHWM`) dan `cgroups v2` (`memory.current`, `memory.max`), lalu menjalankan loop pemantauan proaktif di background untuk mendaur ulang worker sebelum batas OOM kontainer tersentuh. |
| **`metrics.rs`** | `Metrics`, `PoolMetrics`, `LatencySummary` | Menyimpan sampel durasi eksekusi terbaru (dalam mikrodetik) pada *circular ring buffer* berkapasitas 4.096 slot per pool untuk menghitung `avg`, `P50`, `P95`, `P99`, `max`, dan *bucket* histogram Prometheus secara cepat (*O(1)* saat pencatatan). |
| **`rate_limiter.rs`** | `RateLimiter`, `check_rate_limit`, `update_config` | Membatasi laju request per alamat IP menggunakan algoritma *Token Bucket* yang dapat diperbarui saat *live reload* dan otomatis membersihkan entri IP kedaluwarsa agar pemakaian RAM terbatas (*bounded*). |
| **`security.rs` & `middleware/`** | `apply_security_headers`, `admin_auth_middleware` | Menyisipkan header keamanan HTTP (`X-Frame-Options`, `X-Content-Type-Options`, `X-XSS-Protection`, `CSP`, `HSTS`, `Referrer-Policy`) serta memproteksi endpoint manajemen menggunakan `X-Admin-Token` atau `Authorization: Bearer`. |
| **`queue.rs` & `job_handlers/`** | `JobQueue`, `HandlerRegistry`, `JobHandler` | Mengelola antrean kerja `VecDeque` + `HashMap` dengan batas kapasitas `max_jobs`, auto-eviksi riwayat lama, dan eksekusi tugas latar belakang berbasis daftar putih (*whitelist*). |
| **`db_proxy/mod.rs` & `mysql_protocol.rs`** | `DbProxy`, `SessionState`, `decode_stmt_execute_params`, `build_binary_row_packet` | Mengimplementasikan server wire-protocol MySQL 4.1 lokal: *handshake v10*, *credential masking*, *query/statement execution* via `mysql_async`, pembelahan paket besar (`>= 16 MB`), perpindahan skema `COM_INIT_DB`, reset koneksi persisten (`0x1F`/`0x11`), dan *Transaction-Aware Connection Pinning*. |

---

## 2.4 Bedah Modul Sisi PHP Worker dan Library (`src-worker/` & `lib/`)

1. **`src-worker/worker.php`**
   - Membuka server socket Unix (`stream_socket_server`) dengan *backlog* 1024 dan menangani sinyal `SIGTERM`/`SIGINT` secara bersih.
   - Menggunakan `stream_select()` dengan *tick* 1 detik pada loop koneksi *keep-alive* agar worker tetap responsif terhadap sinyal penghentian saat sedang menganggur tanpa memakan CPU.
   - Menyuntikkan variabel lingkungan HTTP ke superglobal PHP (`$_SERVER`, `$_GET`, `$_POST`, `$_COOKIE`, `$_FILES`) dan menyediakan fungsi kompatibilitas CLI: `bakpiarun_raw_body()`, `bakpiarun_json_body()`, `bakpiarun_header()`, dan `bakpiarun_setcookie()`.
   - Mengeksekusi skrip aplikasi di dalam closure statis terisolasi (`$__bakpiaRunIsolated`), mereset rekor puncak memori per-request (`memory_reset_peak_usage()`), dan memanggil `gc_collect_cycles()` + `gc_mem_caches()` apabila pemakaian chunk memori melampaui 8 MB.

2. **`lib/BakpiaLaravelBridge.php`**
   - Dimuat hanya satu kali saat startup apabila direktori induk `docroot` terdeteksi memiliki `artisan`, `vendor/autoload.php`, dan `bootstrap/app.php`.
   - Mem-*boot* `Illuminate\Contracts\Http\Kernel` satu kali di memori, lalu untuk setiap request membangun `Illuminate\Http\Request::create(...)` lengkap dengan *raw JSON body*, mengeksekusi `$kernel->handle()`, mengekstrak status, seluruh header, dan objek `Set-Cookie`, serta memanggil `$kernel->terminate()` dan `forgetScopedInstances()`.

3. **`lib/BakpiaPhpInfoFormatter.php`**
   - Dimuat secara *lazy* (hanya ketika output skrip diawali `"phpinfo()\nPHP Version => "`).
   - Mengubah keluaran teks datar `phpinfo()` milik SAPI CLI menjadi halaman tabel HTML terstruktur bergaya PHP 8.3 dengan menyematkan logo resmi `lib/assets/bakpiarun-logo.png` dalam bentuk Base64 Data URI tanpa menampilkan PID proses.

4. **`lib/BakpiaQueue.php`**
   - Pustaka klien ringan bagi kode aplikasi PHP untuk mengirim tugas ke antrean latar belakang Rust (`BakpiaQueue::push($task, $payload)`) dan memeriksa statusnya (`BakpiaQueue::status($jobId)`).

---

## 2.5 Spesifikasi Protokol Komunikasi Internal

### A. Protokol IPC Rust <-> PHP Worker (Unix Domain Socket)
Komunikasi menggunakan **Length-Prefixed JSON Framing** di atas aliran byte *keep-alive* dua arah:

```text
+-----------------------------------+------------------------------------------+
| Panjang Payload (4 Byte, u32 BE)  | Payload UTF-8 JSON (N Byte)              |
+-----------------------------------+------------------------------------------+
```

- **Format Payload Request (Rust -> PHP)**:
  ```json
  {
    "method": "POST",
    "uri": "/api/v1/books?notify=1",
    "file_path": "/app/public/index.php",
    "query_string": "notify=1",
    "query_params": { "notify": "1" },
    "post_params": {},
    "cookies": { "session_id": "abc" },
    "headers": { "host": "localhost:8080", "content-type": "application/json" },
    "body": "{\"title\":\"Arsitektur bakpiaRun\"}",
    "content_type": "application/json",
    "content_length": "33",
    "files": {}
  }
  ```

- **Format Payload Response (PHP -> Rust)**:
  ```json
  {
    "status": 201,
    "headers": {
      "Content-Type": "application/json; charset=utf-8"
    },
    "cookies": [
      "XSRF-TOKEN=tok_111; Path=/; SameSite=Lax",
      "laravel_session=sess_222; Path=/; HttpOnly; SameSite=Lax"
    ],
    "body": "{\"ok\":true}",
    "memory": 2097152,
    "peak": 4194304
  }
  ```

### B. Protokol Klien PHP <-> Secure DB Proxy (`127.0.0.1:3307`)
Mengikuti standar **MySQL Client/Server Protocol v10 (4.1+)**:
```text
+-----------------------------------+-------------------+----------------------+
| Panjang Paket (3 Byte, u24 LE)    | Sequence ID (u8)  | Payload Paket MySQL  |
+-----------------------------------+-------------------+----------------------+
```
Mendukung *HandshakeV10*, *Text Resultset* (`COM_QUERY` `0x03`), *Binary Prepared Statement Resultset* (`COM_STMT_PREPARE` `0x16` & `COM_STMT_EXECUTE` `0x17` dengan `NULL` bitmap offset `+2`), penomoran urut melingkar `u8::wrapping_add`, dan pemecahan multi-paket otomatis untuk baris data berukuran `>= 16 MB`.

---

## 2.6 Arsitektur Kontainer dan Lab Evaluasi (`Dockerfile` & `benchmarks/`)

1. **Multi-Stage Alpine `Dockerfile`**:
   - **Stage 0 (`builder`)**: Menggunakan `alpine:3.21` + Rust `stable` dengan *layer caching* pada `Cargo.toml` dan `Cargo.lock` sehingga kompilasi ulang berlangsung cepat, menghasilkan binary rilis yang sudah di-`strip`.
   - **Stage 1 (`runtime`)**: Menggunakan `alpine:3.21` + `php83` beserta ekstensi lengkap dan mengaktifkan **`opcache.enable_cli=1`** agar kode PHP di dalam worker persisten terkompilasi penuh di *bytecode cache*. Dilengkapi pengaturan izin grup `0` (kompatibel dengan Kubernetes/OpenShift non-root) dan `HEALTHCHECK` otomatis ke `/health`.

2. **Lab Komparasi `benchmarks/` (Grafana k6)**:
   - Menguji **bakpiaRun** (`:8081`), **Nginx + PHP-FPM 8.3** (`:8082`), dan **FrankenPHP 8.3** (`:8083`) di bawah batasan sumber daya `cgroups v2` yang 100% setara (`2.0 vCPU`, `384 MB RAM` tanpa *swap*, kapasitas 20 pekerja, dan konfigurasi OPcache identik) menggunakan 3 skenario skrip `k6` untuk menghasilkan data kuantitatif throughput, latensi `P95`/`P99`, efisiensi memori, dan ketahanan terhadap `OOMKilled`.
