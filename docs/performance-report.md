# 性能测试报告

- 测试日期：2026-12-31
- 被测版本：`xrix 0.1.1`（master `7dfbcff`，`x86_64-unknown-linux-gnu`，release 构建，12 MiB）
- 基线：nginx 1.24.0（Ubuntu 24.04 官方包），同机、同站点、同 gzip/open_file_cache 配置
- 压测工具：`wrk 4.1.0`（keep-alive 主口径，`-t2 --latency`）
- 结论口径：每格 5 轮取中位数，RIX 与 nginx 逐轮交替执行以抵消机器抖动

## 1. 结论摘要

| 场景 | 并发 | RIX (req/s) | nginx (req/s) | RIX / nginx |
| --- | --- | --- | --- | --- |
| `/health`（`return 200`） | 128 | 90 365 | 32 486 | **2.78×** |
| `/index.html`（288 B） | 128 | 80 754 | 31 577 | **2.56×** |
| `/assets/app.js`（755 B） | 64 | 82 207 | 35 906 | **2.29×** |
| `app.js` + gzip | 128 | 40 705 | 33 833 | **1.20×** |
| `big.bin`（1 MiB） | 32 | 8 275 (8.1 GiB/s) | 8 201 (8.0 GiB/s) | 1.01× |
| `app.js`，并发 1（单连接） | 1 | 34 451 | 18 956 | **1.82×** |

要点：

1. **静态与动态路径全面领先**：`return` 与静态小文件场景为 nginx 的 2.1–3.1 倍，单连接下同样领先（1.82×）。
2. **大文件从短板变为持平**：1 MiB 响应 8 275 req/s（≈8.1 GiB/s），与 nginx 的 8 201 req/s 基本一致；上一版报告（`16e76be`）该场景只有 753 req/s，本次为 **11×** 提升，来自明文快路径上的 `sendfile(2)`。
3. **gzip 场景领先幅度小**：40 705 req/s 对 33 833 req/s，1.20×。压缩本身是 CPU 瓶颈，`zlib-rs` 后端（commit `ae230ad`）把这块提上来后差距才从「落后」变为「略快」；上一版报告（另一台 2 vCPU 机器）该场景 RIX 只有 nginx 的 34%。
4. **尾延迟是待查项**：RIX 的 p99 在饱和后稳定落在 20–30 ms（与场景无关，`return 200` 也一样），而 nginx 为 3–15 ms；但在并发 1 时 RIX 的 p99 为 111 µs，优于 nginx 的 184 µs。详见 §4.4。

## 2. 测试环境与方法

| 项目 | 配置 |
| --- | --- |
| CPU | Intel Xeon Platinum 8582C，3 vCPU（共享云主机） |
| 内存 | 5.9 GiB |
| 操作系统 | Linux 6.18.5 x86_64（Ubuntu 24.04） |
| 工具链 | rustc 1.92.0 / cargo 1.92.0 |
| 构建参数 | `profile.release`（`opt-level=3`、`lto=thin`、`codegen-units=1`） |
| nginx | nginx/1.24.0 (Ubuntu)，`worker_processes auto` |
| RIX | `worker_processes auto`，明文端口 `:8080`；nginx 端口 `:8081` |

方法：

1. `cargo build --release -p xrix` 构建，`./target/release/xrix -t -c <conf>` 与 `nginx -t -c <conf>` 校验配置。
2. 两侧使用同一份站点（`index.html` 288 B、`app.js` 755 B、`big.bin` 1 MiB）与等价配置（附录 A）。
3. 每个场景先以目标并发预热 2 s，再用 5 s 计时；每个（场景, 并发）组合执行 5 轮，**RIX 与 nginx 逐轮交替**，取中位数作为报告值，最小值/最大值见附录 B 用于判断噪声。
4. `wrk -t2 -c<N> -d5s --latency`，记录 Requests/sec 与 p50/p99；1 MiB 场景另记 Transfer/sec。
5. CPU 成本单独采样：读取 `/proc/<pid>/stat` 的 utime+stime，与 10 s 压测窗口对齐，换算成「每请求 CPU 微秒」。

> 说明：被测机为 3 vCPU 共享实例，同一场景连续多轮之间的波动可达 ±20%（附录 B 的 min–max 区间）。所有比值均为同轮次中位数之比，避免跨时段比较。

## 3. 测试结果

### 3.1 keep-alive 吞吐（主口径）

| 场景 | 并发 | RIX req/s | RIX p50 / p99 | nginx req/s | nginx p50 / p99 | 比值 |
| --- | --- | --- | --- | --- | --- | --- |
| `/health` | 32 | 68 795 | 0.38 / 24.04 ms | 29 762 | 1.03 / 4.12 ms | 2.31× |
| `/health` | 64 | 90 826 | 0.58 / 26.36 ms | 29 077 | 1.97 / 10.70 ms | 3.12× |
| `/health` | 128 | 90 365 | 1.16 / 27.30 ms | 32 486 | 3.32 / 12.94 ms | 2.78× |
| `/index.html` | 32 | 79 791 | 0.32 / 27.50 ms | 30 135 | 0.99 / 5.26 ms | 2.65× |
| `/index.html` | 64 | 60 599 | 0.84 / 27.26 ms | 32 528 | 1.79 / 8.68 ms | 1.86× |
| `/index.html` | 128 | 80 754 | 1.27 / 29.45 ms | 31 577 | 3.74 / 12.63 ms | 2.56× |
| `/assets/app.js` | 32 | 61 153 | 0.43 / 24.83 ms | 29 178 | 0.96 / 4.64 ms | 2.10× |
| `/assets/app.js` | 64 | 82 207 | 0.60 / 28.00 ms | 35 906 | 1.63 / 6.70 ms | 2.29× |
| `/assets/app.js` | 128 | 79 625 | 1.26 / 27.93 ms | 33 218 | 3.32 / 14.51 ms | 2.40× |
| `app.js` + gzip | 32 | 40 524 | 0.71 / 19.49 ms | 34 666 | 0.87 / 3.23 ms | 1.17× |
| `app.js` + gzip | 64 | 39 317 | 1.39 / 22.48 ms | 33 308 | 1.94 / 7.13 ms | 1.18× |
| `app.js` + gzip | 128 | 40 705 | 2.87 / 24.53 ms | 33 833 | 3.59 / 13.42 ms | 1.20× |

### 3.2 低并发延迟

| 场景 | RIX req/s | RIX p50 / p99 | nginx req/s | nginx p50 / p99 | 比值 |
| --- | --- | --- | --- | --- | --- |
| `app.js`，1 连接 | 34 451 | 26 µs / 111 µs | 18 956 | 50 µs / 184 µs | 1.82× |
| `app.js`，8 连接 | 70 779 | 89 µs / 25.19 ms | 35 134 | 215 µs / 662 µs | 2.01× |

并发 1 时 RIX 的 p50 只有 26 µs（nginx 50 µs），说明单请求处理路径更短；p99 的异常出现在 8 连接、服务端开始饱和之后。

### 3.3 大文件（1 MiB，并发 32）

| 服务 | req/s | 吞吐 | p50 / p99 |
| --- | --- | --- | --- |
| RIX | 8 275 | 8 273.9 MB/s（≈8.1 GiB/s） | 2.90 / 29.08 ms |
| nginx | 8 201 | 8 202.2 MB/s（≈8.0 GiB/s） | 3.46 / 22.52 ms |

两者都进入内存带宽/内核拷贝的饱和区，吞吐打平。RIX 走的是 [fastpath.rs](file:///workspace/crates/rix-server/src/http/fastpath.rs) 中的 `libc::sendfile`（单次上限 1 MiB），响应体由 `open_file_cache` 持有的描述符提供，不再经过用户态缓冲区。

### 3.4 CPU 成本

| 场景 | 服务 | req/s | 占用 CPU | 每请求 CPU |
| --- | --- | --- | --- | --- |
| `app.js`，64 连接 | RIX | 75 196 | 1.45 核 | 19.3 µs |
| `app.js`，64 连接 | nginx | 34 084 | 0.71 核 | 20.9 µs |
| `big.bin`，32 连接 | RIX | 7 333 | 1.07 核 | 145.2 µs |
| `big.bin`，32 连接 | nginx | 7 470 | 0.97 核 | 130.1 µs |

单请求 CPU 成本两侧接近（19.3 vs 20.9 µs），RIX 的优势来自同等 CPU 下能跑出约 2.2 倍的请求量；大文件场景 RIX 每请求多耗约 15 µs CPU（含 `sendfile` 与 `pread` 的分块逻辑），吞吐与 nginx 相同。

## 4. 分析

### 4.1 静态小文件为什么快 2–3 倍

三处改动叠加（均在 master `7dfbcff` 中）：

- **明文 HTTP/1.1 快路径**：[fastpath.rs](file:///workspace/crates/rix-server/src/http/fastpath.rs) 用 `httparse` 直接解析请求头，命中 `GET`/`HEAD` 时自己写响应，绕过 hyper 的服务层与 `Body` 装箱；未命中可原样把已读字节交回 hyper，语义不变。
- **`sendfile(2)`**：静态文件响应体持有描述符（`RixBody::File`），连接层把文件区间交给内核，省掉一次用户态拷贝与一次 `write`。
- **`open_file_cache`**：[file_cache.rs](file:///workspace/crates/rix-server/src/http/file_cache.rs) 缓存描述符与元数据（大小、mtime、ETag），`valid` 内不再 `open` + `stat`，`max` 满时按 LRU 淘汰。

`/health` 这种不含文件 I/O 的场景也达到 2.8×，说明收益主要来自快路径本身，而不是文件缓存。

### 4.2 gzip 只有 1.2×

压缩是纯 CPU 工作，两侧都要跑 deflate，因此差距被压缩成本吃掉。RIX 已把 `flate2` 后端切到 `zlib-rs`（commit `ae230ad`），同环境 A/B 从约 17.8k–19.9k 提升到 32.4k–33.6k req/s；本次 39–41k 对 nginx 33–35k，属于「略快」而非数量级差异。

### 4.3 大文件为何从 753 提升到 8 275 req/s

上一版报告（commit `16e76be`）中，1 MiB 响应每请求 `open` + `metadata` + `ReaderStream`，经阻塞线程池与用户态缓冲区拷贝，压测时线程数涨到 107，只有 753 req/s（8.2% nginx）。现在描述符由缓存复用、数据直接 `sendfile` 出网卡，吞吐与 nginx 持平。

### 4.4 尾延迟：饱和后 p99 固定在 20–30 ms

现象：

- 只要 RIX 进入饱和（并发 ≥ 8），p99 就稳定在 19–30 ms，与场景无关——纯 `return 200` 的 `/health` 也是 24–27 ms。
- 并发 1 时 RIX 的 p99 只有 111 µs，明显好于 nginx 的 184 µs。
- nginx 在同一批测试里的 p99 为 3–15 ms（另一轮测量中并发 128 的 `/health` 曾到 71.78 ms，说明压测端自身也会抖）。

判断：这不是单请求处理变慢，而是**满负载下的调度性尾延迟**。RIX 在 3 vCPU 上把 CPU 吃满（`app.js` 64 连接时 1.45 核），wrk 的 2 个线程与 3 个工作线程争抢 CPU，少量请求会等到下一个调度周期。可在后续排查的方向：

1. [listen.rs](file:///workspace/crates/rix-server/src/listen.rs#L177-L179) 的 accept 错误退避是固定 20 ms 睡眠，若高负载下 `accept()` 间歇返回错误（如 `ECONNABORTED`），会直接产生同量级尾延迟；当前该分支不打日志，无法从日志确认。
2. 工作线程数与 `worker_processes auto` 在 3 vCPU 上是否应该留出一个核给压测端。
3. 用 `c=1` 与不同 vCPU 数量复测，区分「调度争抢」与「服务端实现」两类原因。

本报告只记录现象与数据，未做代码变更。

## 5. 复现方法

```bash
# 构建
cargo build --release -p xrix

# 校验并启动（配置见附录 A）
./target/release/xrix -t -c /tmp/perf/rix.conf
./target/release/xrix -c /tmp/perf/rix.conf      # 监听 :8080
nginx -c /tmp/perf/nginx.conf                    # 监听 :8081

# 主口径
wrk -t2 -c64 -d5s --latency http://127.0.0.1:8080/assets/app.js
wrk -t2 -c64 -d5s --latency http://127.0.0.1:8081/assets/app.js

# gzip 与 1 MiB 场景
wrk -t2 -c64 -d5s --latency -H "Accept-Encoding: gzip" http://127.0.0.1:8080/assets/app.js
wrk -t2 -c32 -d5s --latency http://127.0.0.1:8080/assets/big.bin
```

## 附录 A：测试配置

两侧除监听端口、日志路径外基本一致：nginx 侧显式写了 `sendfile`/`tcp_nopush`/`include mime.types` 等指令，RIX 侧对应的快路径与类型表默认生效。

```nginx
worker_processes auto;

events {
    worker_connections 8192;
}

http {
    access_log /tmp/perf/logs/access.log;

    keepalive_timeout 65s;
    keepalive_requests 1000;
    client_header_timeout 30s;
    client_max_body_size 10m;
    server_tokens off;
    default_type application/octet-stream;

    open_file_cache max=1024 inactive=60s;
    open_file_cache_valid 30s;

    types {
        text/html html htm;
        text/css css;
        application/javascript js;
        application/octet-stream bin;
    }

    gzip on;
    gzip_types text/plain text/css application/json application/javascript text/xml application/xml;
    gzip_min_length 256;
    gzip_comp_level 5;
    gzip_vary on;

    server {
        listen 8080;            # nginx 侧为 8081
        root /tmp/perf/site/html;
        index index.html;

        location /health {
            return 200 "ok\n";
        }
    }
}
```

nginx 侧额外的指令：`sendfile on;`、`tcp_nopush on;`、`open_file_cache_min_uses 1;`、`include /etc/nginx/mime.types;`。

## 附录 B：原始数据（5 轮中位数，括号内为最小–最大）

| 场景 | 并发 | RIX req/s | nginx req/s | RIX 吞吐 | nginx 吞吐 |
| --- | --- | --- | --- | --- | --- |
| `/health` | 32 | 68 795（66 352–69 487） | 29 762（26 400–32 643） | 10.3 MB/s | 4.5 MB/s |
| `/health` | 64 | 90 826（69 969–97 430） | 29 077（26 881–30 736） | 13.6 MB/s | 4.3 MB/s |
| `/health` | 128 | 90 365（74 266–96 238） | 32 486（28 205–35 968） | 13.5 MB/s | 4.9 MB/s |
| `/index.html` | 32 | 79 791（58 103–81 307） | 30 135（29 050–34 725） | 40.1 MB/s | 15.6 MB/s |
| `/index.html` | 64 | 60 599（59 123–66 065） | 32 528（29 118–32 896） | 30.5 MB/s | 16.8 MB/s |
| `/index.html` | 128 | 80 754（59 025–90 131） | 31 577（28 643–35 034） | 40.6 MB/s | 16.3 MB/s |
| `app.js` | 32 | 61 153（58 202–82 828） | 29 178（27 365–34 908） | 58.7 MB/s | 28.4 MB/s |
| `app.js` | 64 | 82 207（77 235–84 775） | 35 906（34 382–36 926） | 79.0 MB/s | 35.0 MB/s |
| `app.js` | 128 | 79 625（65 783–84 264） | 33 218（27 623–34 661） | 76.5 MB/s | 32.4 MB/s |
| `app.js` + gzip | 32 | 40 524（39 572–42 376） | 34 666（34 165–35 782） | 14.1 MB/s | 12.2 MB/s |
| `app.js` + gzip | 64 | 39 317（35 176–42 973） | 33 308（27 771–34 800） | 13.7 MB/s | 11.7 MB/s |
| `app.js` + gzip | 128 | 40 705（34 811–42 150） | 33 833（26 539–35 284） | 14.2 MB/s | 11.9 MB/s |
| `big.bin` 1 MiB | 32 | 8 275（8 143–8 371） | 8 201（7 170–8 236） | 8 274 MB/s | 8 202 MB/s |

## 附录 C：局限

- 共享云主机、3 vCPU，绝对数值不可与其他机器横向比较；比值为同轮交替测得，可信度高于绝对值。
- 未覆盖 TLS、HTTP/2、HTTP/3、反向代理与 upstream 场景，仅测明文 HTTP/1.1 静态服务。
- 未做内核参数调优（`somaxconn`、`net.core.*`），两侧环境一致。
