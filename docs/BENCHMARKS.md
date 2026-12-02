# Performance Benchmarks: Rust (`rhm-node`) vs Python (`remote-harness-mcp`)

All measurements below were collected head-to-head on the same physical machine (**AMD Ryzen 7 5800H**, 16 logical / 8 physical cores) against the same workspace (`remote-harness-mcp-rs`) over loopback `127.0.0.1` (without external tunnel latency) with **0 errors** across all scenarios.

- **Rust build:** `rhm-node` v0.1.0 (`release` profile, `opt-level = "z"`, `lto = true`, `strip = true`), commit `0e9aca5`
- **Python build:** `core.server` (`Antigravity-mash`), Python `3.13.3` on Windows / `3.13.18` on NixOS WSL
- **Methodology:**
  - **Cold start:** median of 3 fresh process launches measured until `GET /health` returns HTTP `200 OK`.
  - **Sequential ops:** 1 warmup call followed by 3–30 timed JSON-RPC `POST /mcp` calls (`p50`, `p95`, `mean`).
  - **Concurrency:** 50 parallel requests across 10 worker threads (`wall`, `RPS`, `p50`, `p95`).
  - **Memory & CPU:** `Get-Process` (`WorkingSet64`, `PrivateMemorySize64`, `PeakWorkingSet64`, `TotalProcessorTime`) on Windows; `/proc/<pid>/status` (`VmRSS`, `VmHWM`) and `/proc/<pid>/stat` (`utime + stime`) on Linux/WSL.

---

## 1. Windows 11 (Native)

### Startup, Memory & CPU

| Metric | Python `rhm` | Rust `rhm-node` | Speedup / Savings |
| --- | ---: | ---: | --- |
| Distribution size | Python 3.13 + deps | **10.46 MB** single exe | Zero runtime deps |
| Cold start to `/health 200` (median, 3 runs) | 527.8 ms | **518.5 ms** | Parity (~1.0×) |
| Idle RAM (Working Set) | 36.13 MB | **10.62 MB** | **3.4× lower** |
| Idle RAM (Private Bytes) | 21.76 MB | **2.80 MB** | **7.8× lower** |
| Post-load RAM (Working Set) | 58.88 MB | **20.92 MB** | **2.8× lower** |
| Post-load RAM (Private Bytes) | 25.32 MB | **10.78 MB** | **2.3× lower** |
| Peak RAM (Peak Working Set) | 116.21 MB | **64.42 MB** | **1.8× lower** |
| Total process CPU time (full suite) | 9,281.2 ms | **1,984.4 ms** | **4.7× less CPU** |

### Sequential MCP Tool Latency (Windows)

| Operation (runs) | Python p50 / p95 (ms) | Rust p50 / p95 (ms) | Speedup (p50) |
| --- | ---: | ---: | --- |
| `GET /health` (30) | 1.33 / 15.51 | **1.04** / 16.07 | **1.3×** |
| `tools/list` (20) | 1.65 / 22.74 | **1.55** / 26.74 | **1.1×** (cached `OnceLock`) |
| `list_dir` (20) | 13.94 / 27.81 | 14.79 / **16.11** | Parity (1.7× better p95) |
| `read_file` small `Cargo.toml` (20) | 2.86 / 27.43 | **0.95** / 24.77 | **3.0×** |
| `read_file` 400 lines `shares.rs` (20) | 3.44 / 28.45 | **2.12** / 21.87 | **1.6×** (2.0× mean) |
| `glob_find` `*.rs` in `crates/` (10) | 211.72 / 3,346.09 | **18.23** / 34.91 | **11.6×** |
| `grep_search` in `crates/` (10) | 30.09 / 32.86 | **10.02** / 31.61 | **3.0×** (`WalkParallel`) |
| `git_status` (10) | **68.08** / 76.52 | 76.44 / 98.93 | Parity (`git.exe`-bound) |
| `bash_exec` PowerShell (5) | 278.40 / 289.23 | **260.26** / 266.51 | Parity (`powershell.exe`-bound) |
| `write + edit + read` cycle (10) | 44.01 / 63.47 | **24.37** / 41.30 | **1.8×** |
| `screen_capture` 800px JPEG (3) | 1,222.47 / 1,245.79 | **184.18** / 206.12 | **6.6×** |
| `system_vitals` burst (10) | 110.39 / 111.23 | **100.51** / 101.22 | **1.1×** |
| `system_vitals` periodic ≥120 ms (5) | 110.39 / 111.23 | **51.63** / 69.11 | **2.1×** |

### Concurrent Throughput (Windows, 50 requests × 10 workers)

| Scenario | Python RPS (wall / p50 / p95) | Rust RPS (wall / p50 / p95) | Speedup |
| --- | --- | --- | --- |
| `GET /health` (50×10) | 1,357.0 RPS (36.8 / 4.45 / 4.96 ms) | **2,559.5 RPS** (19.5 / 3.18 / 4.45 ms) | **1.9× RPS** |
| `MCP read_file` (50×10) | 617.8 RPS (80.9 / 13.59 / 28.18 ms) | **2,342.0 RPS** (21.3 / 3.53 / 4.76 ms) | **3.8× RPS** (**5.9×** lower p95) |
| `MCP tools/list` (50×10) | — | **1,426.5 RPS** (35.1 / 4.38 / 5.65 ms) | — |

---

## 2. NixOS WSL2 (Native Linux ext4)

Both Python (`core/` copied to ext4) and Rust (`rhm-node`) ran on native Linux ext4 (`/tmp/`) to eliminate Windows 9p `/mnt/d` filesystem overhead.

### Startup, Memory & CPU (WSL2)

| Metric | Python `rhm` | Rust `rhm-node` | Speedup / Savings |
| --- | ---: | ---: | --- |
| Cold start to `/health 200` (median, 3 runs) | 138.8 ms | **12.1 ms** (min 7.0 ms) | **11.5× faster** |
| Idle RAM (RSS) | 33.35 MB | **27.50 MB** | **18% lower** |
| Peak RAM (VmHWM) | 36.85 MB | **30.84 MB** | **16% lower** |
| Total process CPU time (full suite) | 540.0 ms | **150.0 ms** | **3.6× less CPU** |

### Sequential MCP Tool Latency (WSL2)

| Operation (runs) | Python p50 / p95 (ms) | Rust p50 / p95 (ms) | Speedup (p50) |
| --- | ---: | ---: | --- |
| `GET /health` (30) | 0.69 / 0.79 | **0.33** / 0.40 | **2.1×** |
| `tools/list` (20) | 1.13 / 1.35 | **0.74** / 0.92 | **1.5×** |
| `list_dir` (20) | 1.21 / 1.72 | **0.43** / 0.61 | **2.8×** |
| `read_file` small `Cargo.toml` (20) | 1.26 / 1.47 | **0.46** / 0.57 | **2.7×** |
| `read_file` 400 lines `shares.rs` (20) | 1.73 / 2.26 | **1.11** / 1.53 | **1.6×** |
| `glob_find` `*.rs` (10) | 2.80 / 19.78 | **1.61** / 1.86 | **1.7×** (**10.6×** p95) |
| `grep_search` in `crates/` (10) | 4.34 / 4.90 | **2.61** / 3.52 | **1.7×** |
| `git_status` (15) | 6.17 / 6.48 | **5.59** / 5.95 | **1.1×** (adaptive backoff) |
| `bash_exec` `echo bench_ok` (15) | **4.96** / 5.25 | 9.23 / 9.49 | Python uses `/bin/sh`, Rust uses `bash` |
| `write + edit + read` cycle (10) | 7.96 / 8.65 | **4.42** / 5.94 | **1.8×** |
| `system_vitals` periodic ≥120 ms (5) | 2.62 / 2.84 | **2.61** / 3.26 | Parity |

### Concurrent Throughput (WSL2, 50 requests × 10 workers)

| Scenario | Python RPS (wall / p50 / p95) | Rust RPS (wall / p50 / p95) | Speedup |
| --- | --- | --- | --- |
| `GET /health` (50×10) | 1,573.5 RPS (31.8 / 4.97 / 5.86 ms) | **2,272.3 RPS** (22.0 / 3.36 / 5.82 ms) | **1.4× RPS** |
| `MCP read_file` (50×10) | 511.0 RPS (97.9 / 18.99 / 23.10 ms) | **1,974.5 RPS** (25.3 / 4.14 / 7.42 ms) | **3.9× RPS** (**4.6×** lower p50) |

---

## 3. Impact of Recent Rust Optimizations

| Optimization | Commit | Before (p50) | After (p50) | Gain |
| --- | --- | ---: | ---: | --- |
| Cached `sysinfo::System` + 100 ms CPU window (`system_vitals`) | `c6e105b` | 252.24 ms (Win) | **51.63 ms** periodic / **100.51 ms** burst | **2.5× – 4.9×** |
| Parallel `grep_search` (`WalkParallel`, zero extra `stat`/`open`) | `fe56570` | 31.16 ms (Win) | **10.02 ms** (Win) | **3.1×** |
| Cached `tools/list` JSON schema in `OnceLock` | `fe56570` | 1.96 ms (Win) | **1.55 ms** (`1,426.5 RPS`) | **1.3×** |
| Adaptive backoff polling in `git_tools` & `shell_tools` | `0e9aca5` | 12.18 ms `git_status` (WSL) | **5.59 ms** (WSL) | **2.2×** |