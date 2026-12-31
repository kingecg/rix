# 性能测试报告

- 测试日期：2026-12-30
- 被测版本：RIX 0.1.0（`x86_64-unknown-linux-gnu`，release 构建）
- 基线：nginx 1.24.0（Ubuntu 24.04 软件包），同机同配置静态站点
- 测试场景：静态文件服务（`examples/nginx.conf` / 等价 nginx 配置，监听 `:8080` / `:8081`）
- 压测工具：`wrk 4.1.0`（keep-alive，主口径）、Python asyncio 短连接客户端（辅助口径）

## 1. 测试环境

| 项目 | 配置 |
| --- | --- |
| CPU | Intel Xeon 6986P-C，2 vCPU |
| 内存 | 3.8 GiB |
| 操作系统 | Linux 5.15.120 x86_64 |
| 工具链 | rustc 1.92.0 / cargo 1.92.0 |
| 构建参数 | `profile.release`：`opt-level=3`、`lto=thin`、`codegen-units=1` |
| RIX 可执行文件 | `target/release/xrix`，12 MiB |
| 服务端配置 | `worker_processes auto`（2 线程/进程）、`keepalive_timeout 65s`、`keepalive_requests 1000`、`gzip on`（`gzip_min_length 256`、`comp_level 5`） |
| nginx 配置 | `worker_processes auto`（2 worker）、`keepalive_timeout 65s`、`sendfile on`、gzip 参数同上，见附录 |

## 2. 测试方法

1. `cargo build --release -p xrix` 构建；`xrix -t -c examples/nginx.conf` 校验配置。
2. 两个服务分别启动、顺序压测，避免互相争抢 CPU；每轮 `wrk -t2 -c<N> -d10s --latency`（keep-alive），记录 Requests/sec 与 p50/p99。
3. 辅助口径：Python asyncio 客户端每请求新建连接（`Connection: close`），5 s 一轮，用于和上一版报告的数据衔接。
4. 场景：`/assets/app.js`（755 B，并发 32/64/128）、`/index.html`（309 B）、`/health`（`return 200 "ok\n"`）、gzip 响应（`app.js` + `Accept-Encoding: gzip`）、1 MiB 大文件（`big.bin`，并发 32）。
5. 归因实验：RIX 关闭 `access_log`、关闭 `gzip` 各测一轮；同时采样服务端 CPU 时间与 RSS。

## 3. 测试结果

### 3.1 keep-alive（wrk，主口径）

| 场景 | 并发 | RIX RPS | nginx RPS | RIX / nginx |
| --- | --- | --- | --- | --- |
| `/assets/app.js` 755 B | 32 | 31 866 | 78 693 | 40.5% |
| `/assets/app.js` 755 B | 64 | 30 223 | 77 959 | 38.8% |
| `/assets/app.js` 755 B | 128 | 28 829 | 76 579 | 37.6% |
| `/index.html` 309 B | 64 | 26 835 | 74 851 | 35.9% |
| `/health`（直接 return） | 64 | 65 965 | 150 260 | 43.9% |
| `app.js` + gzip | 64 | 16 429 | 47 957 | 34.3% |
| `big.bin` 1 MiB | 32 | 753（≈753 MiB/s） | 9 157（≈8.9 GiB/s） | 8.2% |

延迟（p50 / p99）：

| 场景 | RIX | nginx |
| --- | --- | --- |
| `app.js` c32 | 0.91 ms / 3.17 ms | 0.37 ms / 4.14 ms |
| `app.js` c64 | 1.94 ms / 5.80 ms | 0.71 ms / 6.48 ms |
| `app.js` c128 | 4.11 ms / 11.39 ms | 1.55 ms / 6.64 ms |
| `/health` c64 | 0.91 ms / 2.45 ms | 0.41 ms / 7.40 ms |
| `app.js` gzip c64 | 3.82 ms / 9.02 ms | 1.29 ms / 3.17 ms |
| `big.bin` c32 | 40.55 ms / 75.48 ms | 1.81 ms / 5.00 ms |

所有轮次均为 0 socket error、无非 2xx 响应。

### 3.2 短连接（Python 客户端，辅助口径）

| 场景 | RIX RPS | nginx RPS |
| --- | --- | --- |
| `app.js` c32 | 7 055 | 8 913 |
| `app.js` c128 | 7 816 | 9 832 |
| `/health` c32 | 8 000 | 11 156 |

该口径下客户端自身是瓶颈（单进程 + GIL，上限约 1 万 RPS），两台服务器的差距被压缩到 25%–40%，不能用来判断服务端上限；上一版报告据此得出的“服务端未饱和”结论只对短连接客户端成立。

### 3.3 资源占用

| 指标 | RIX | nginx |
| --- | --- | --- |
| 压测峰值 RSS | 13.8 MiB | 15.1 MiB（master + 2 worker） |
| 进程/线程数（压测中） | 1 进程 / 107 线程 | 3 进程 / 各 1 线程 |
| `app.js` c64 吞吐 / CPU | 30 525 RPS / 1.29 core（≈42 µs/请求） | 76 547 RPS / 0.90 core（≈11.8 µs/请求） |
| `/health` c64 吞吐 / CPU | 78 807 RPS / 1.02 core（≈12.9 µs/请求） | 153 128 RPS / 0.87 core（≈5.7 µs/请求） |
| `/health` 关闭访问日志 | 100 080 RPS / 1.11 core | — |

CPU 为压测窗口内 `/proc/<pid>/stat` 的 utime+stime 增量除以墙钟；压测端与服务端共享 2 核，采样存在 ±10% 量级噪声。

### 3.4 归因实验（RIX，keep-alive，c64）

| 变体 | `app.js` RPS | `/health` RPS |
| --- | --- | --- |
| 默认（access_log + gzip） | 30 223 | 65 965 |
| 关闭 `access_log` | 30 209 | 104 354 |
| 关闭 `gzip`（请求不带 `Accept-Encoding`） | 33 573 | — |
| 关闭 `gzip`，但请求带 `Accept-Encoding` | 31 272 | — |
| 默认配置，请求带 `Accept-Encoding`（压缩） | 16 429 | — |

## 4. 结果分析

1. **小文件吞吐约为 nginx 的 36%–44%，差距稳定在 2.3×–2.8×**。按每请求 CPU 折算，RIX 静态文件约 42 µs/请求，nginx 约 12 µs/请求，相差 3.5 倍；RIX 在 30.5k RPS 时已占用 1.29 核（共 2 核），属于 CPU 受限。
2. **并发越高，RIX 越吃亏**：32 → 128 并发时吞吐从 31.9k 降到 28.8k，p99 从 3.17 ms 涨到 11.39 ms；nginx 在三档并发下基本持平。说明 RIX 缺少 CPU 余量，排队随并发放大（压测端与服务端同机也放大了这一效应）。
3. **大文件是最大短板**：1 MiB 场景只有 753 RPS（≈753 MiB/s），nginx 为 9 157 RPS（≈8.9 GiB/s），相差 12 倍。nginx 走 `sendfile` 零拷贝；RIX 的 [static_file.rs](file:///workspace/crates/rix-server/src/http/static_file.rs#L142-L158) 每请求 `tokio::fs::File::open` + `metadata` + `ReaderStream`，经由阻塞线程池并做用户态缓冲区拷贝，压测期间线程数涨到 107 个也与 `tokio::fs` 的 `spawn_blocking` 行为一致。
4. **访问日志是固定成本，但不是静态文件的主因**：关闭 `access_log` 后 `/health` 从 66.0k 涨到 104.4k（+58%），而 `app.js` 几乎不变（30.2k）；说明日志格式化/入队在轻量响应上占比很高，被文件 IO 成本掩盖。
5. **gzip 路径偏慢**：压缩响应 16.4k，未压缩同场景约 31.3k，压缩成本约 2×；nginx 压缩 48.0k、未压缩 78.0k，成本约 1.6×。RIX 每请求重新压缩，无压缩结果缓存。
6. **内存不是瓶颈**：双方 RSS 都在 14–15 MiB，RIX 的差异主要在 CPU 与系统调用次数，而非内存。

## 5. 性能改进路线

按“预期收益 / 改动代价”排序，所有预期收益均以本机 keep-alive 数据为参照，落地后需用第 7 节命令复测。

| 优先级 | 改进项 | 现状依据 | 预期收益 | 验证方式 |
| --- | --- | --- | --- | --- |
| P0 | 静态文件零拷贝（`sendfile`/`splice`，Linux 下直接 fd→socket） | 1 MiB 场景 753 MiB/s vs nginx 8.9 GiB/s；每请求 4 KiB 分块拷贝 | 大文件吞吐量提升一个数量级，小文件减少一次拷贝与上下文切换 | `big.bin` c32 ≥ 3 GiB/s |
| P0 | 文件缓存（`open_file_cache` 等价物：缓存 fd、size/mtime、ETag、Content-Type） | 每请求至少 3 次文件 syscall，且 `open` 走阻塞线程池（压测 107 线程） | 静态文件每请求 CPU 从 42 µs 向 20 µs 收敛 | `app.js` c64 ≥ 50k RPS |
| P0 | 去掉热路径上的 `spawn_blocking`（改用 async fd + `pread`/`io_uring`） | 同上；线程数随负载膨胀 | 降低调度与上下文切换成本，抑制高并发下 p99 恶化 | c128 p99 ≤ 6 ms |
| P1 | 降每请求固定开销：`accept` 前避免逐连接 `local_addr()` syscall、减少 `ArcSwap::load_full` 与头部格式化分配 | `/health` 12.9 µs/请求 vs nginx 5.7 µs | 轻量响应吞吐提升 30%+，为静态文件释放 CPU | `/health` c64 ≥ 110k RPS |
| P1 | 访问日志惰性化：按需渲染、批量格式化、避免每请求字符串拼接 | 关日志后 `/health` +58% | 至少回收轻量场景 20% 的 CPU | 同 3.4 节实验对比 |
| P1 | gzip 结果缓存（按 ETag/mtime 缓存压缩体）与更快压缩后端（zlib-ng 等） | 压缩成本约 2×，nginx 约 1.6×，且 RIX 无缓存 | gzip 场景向 30k RPS 靠拢 | `app.js` gzip c64 ≥ 25k RPS |
| P1 | 并发伸缩性排查：确认吞吐随并发下降的根因（日志通道、单 accept 任务、锁竞争），必要时采用 `SO_REUSEPORT` 多 worker 进程 | 32→128 并发吞吐 -9%，nginx 持平 | 让 c128 吞吐不低于 c32 | 三档并发吞吐差 ≤ 5% |
| P2 | TLS/HTTP2/HTTP3 基线：会话复用、ALPN、h2 多路复用、0-RTT | 本次未覆盖 | 补齐后才知道加密路径差距 | 新增 `wrk --tls` / `h2load` 场景 |
| P2 | 建立回归基准：把 3.1 节关键场景纳入 CI 或定期任务并设阈值 | 目前无性能回归门禁 | 防止后续优化回退 | CI 任务阈值 ≥ 基线 80% |

建议顺序：先做 P0 的三项（零拷贝、文件缓存、去掉阻塞池），它们直接针对 12× 大文件差距和 42 µs/请求的主要构成；随后用 P1 压缩固定开销，再补 P2 的加密路径基线与回归门禁。

## 6. 局限

- 2 vCPU 共享虚机，压测端与服务端同机竞争 CPU；绝对值与倍率都会受调度噪声影响，结论应看相对关系而非精确数值。
- nginx 基线配置为手工对齐（keepalive、gzip 参数、日志、`sendfile`），未逐条验证所有指令语义等价。
- 大文件场景为 1 MiB 且完全命中 page cache，代表热缓存下的拷贝开销，不代表冷启动/磁盘受限场景。
- 未覆盖 TLS、HTTP/2、HTTP/3、反向代理、WebSocket、stream 代理等路径。
- 短连接口径受 Python 客户端限制，仅作衔接参考。

## 7. 复现步骤

```bash
cargo build --release -p xrix
./target/release/xrix -c examples/nginx.conf            # RIX :8080

# 基线（配置文件见附录）
nginx -c /tmp/nginx-bench/nginx.conf -p /tmp/nginx-bench   # nginx :8081

# keep-alive
wrk -t2 -c64 -d10s --latency http://127.0.0.1:8080/assets/app.js
wrk -t2 -c64 -d10s --latency http://127.0.0.1:8081/assets/app.js

# 大文件场景：另起一个 server（root 指向 /tmp/bench-html），端口 8080/8081 之外的 8084
mkdir -p /tmp/bench-html/assets
head -c 1048576 /dev/urandom > /tmp/bench-html/assets/big.bin
wrk -t2 -c32 -d10s --latency http://127.0.0.1:8084/assets/big.bin

# 短连接（Python 客户端，来自 scripts/bench.sh 的回退实现）
python3 bench_py.py http://127.0.0.1:8080/assets/app.js 5 32
```

## 附录：nginx 基线配置（节选）

```nginx
worker_processes auto;
events { worker_connections 4096; }
http {
    keepalive_timeout 65s;
    keepalive_requests 1000;
    server_tokens off;
    default_type application/octet-stream;
    sendfile on;

    types {
        text/html html htm;
        text/css css;
        application/javascript js;
        application/json json;
        image/png png;
        image/svg+xml svg;
        text/plain txt;
    }

    gzip on;
    gzip_types text/plain text/css application/json application/javascript text/xml application/xml;
    gzip_min_length 256;
    gzip_comp_level 5;
    gzip_vary on;

    server {
        listen 8081;
        root /workspace/examples/html;
        index index.html index.htm;

        location / { try_files $uri $uri/ =404; }
        location /assets/ {
            expires 1h;
            add_header Cache-Control "public, max-age=3600";
        }
        location = /health { return 200 "ok\n"; }
    }
}
```

大文件对比另起一个 `server` 块：`listen 8082; root /tmp/bench-html;`，其余参数相同。

## 附录 B：P0 优化落地记录（2026-12-30）

已实现两项：

1. **`open_file_cache`**：缓存打开的文件描述符与已校验元数据（size / mtime / ETag）。命中时不再执行 `stat` + `open`；`open_file_cache_valid` 到期后重新校验，文件变化自动重开，`max` 满时按最近最少使用淘汰。实现见 [file_cache.rs](file:///workspace/crates/rix-server/src/http/file_cache.rs)。
2. **静态文件读取路径重写**：不再使用 `tokio::fs::File` + `ReaderStream`（每 8 KiB 一次阻塞池读）；≤64 KiB 的文件单次内联 `pread`，大文件按 256 KiB 分块读取。压测期间线程数从 107 降到 4。

复测（同机 2 vCPU、`wrk -t2 -d10s`，RIX 使用与 nginx 对齐的静态配置）：

| 场景 | 优化前 RIX | 优化后 RIX | nginx 基线 |
| --- | --- | --- | --- |
| `app.js` 755 B c32 | 31 866 | 76 342 | 80 973 |
| `app.js` 755 B c64 | 30 223 | 72 117 | 77 447 |
| `app.js` 755 B c128 | 28 829 | 70 458 | 75 390 |
| `index.html` 309 B c64 | 26 835 | 78 220 | 77 610 |
| `/health` c64 | 65 965 | 102 067 | 146 265 |
| `app.js` gzip c64 | 16 429 | 29 788 | 48 900 |
| `big.bin` 1 MiB c32 | 753（≈753 MiB/s） | 3 256（≈3.2 GiB/s） | 9 002（≈8.8 GiB/s） |

- 仅关闭 `open_file_cache`（其余仍是新读取路径）时 c64 为 44 338 RPS，说明两项改动各贡献约 1.5× 与 1.6×。
- 小文件静态吞吐从 nginx 的约 39% 提升到 93%–100%，gzip 场景提升到 61%。
- 1 MiB 场景提升 4.3×，但与 nginx 仍有约 2.8× 差距，原因见下。

**关于真正的 `sendfile` 零拷贝**：hyper 1.x 的响应体只能产出 `Bytes` 帧，连接写入由 hyper 的 HTTP/1 编码器持有，无法把 socket fd 交给 `sendfile(2)`。阶段 1 通过自研的明文 HTTP/1.1 快路径绕开了这一限制，结果见附录 C。

## 附录 C：阶段 1 落地——明文 HTTP/1.1 快路径（2026-12-30）

**实现**

- 新增 [fastpath.rs](file:///workspace/crates/rix-server/src/http/fastpath.rs)：仅接管明文 HTTP/1.1 的 `GET`/`HEAD`。用 `httparse` 解析请求头，通过 `ConnIo`（实现 `hyper::rt::Read/Write`）在未提交前可随时把缓冲字节原样交回 hyper。
- 流水线只执行一次：handler 新增 `handle_finished`，把访问日志推迟到响应真正写出之后（`PendingLog`），避免“先跑一遍再回退”造成限流计数或日志重复。
- 响应写出：静态文件范围在 Linux 上用 `sendfile(2)`（每次最多 1 MiB，处理 `EAGAIN`/`EINTR`）；≤64 KiB 的响应（文件或内存体）合并进头部缓冲一次写出；`TCP_CORK` 包裹整个响应减少报文段；`Date` 按秒缓存。
- 其它情况全部回退 hyper：非 GET/HEAD、带请求体、`Upgrade`、`Expect`、h2c、TLS、HTTP/1.0；`304`/`204`/`HEAD` 不写实体；非文件响应按 `Content-Length` 或 chunked 流式写出。

**复测**（同机 2 vCPU、`wrk -t2 -d10s`，`open_file_cache` 开启）

| 场景 | 快路径前 | 快路径后 | nginx 基线 |
| --- | --- | --- | --- |
| `app.js` 755 B c64 | 72 117 | 81 735 | 80 072 |
| `index.html` 309 B c64 | 78 220 | 90 102 | 76 658 |
| `/health` c64 | 102 067 | 103 246 | 161 359 |
| `app.js` gzip c64 | 29 788 | 30 368 | 48 399 |
| `big.bin` 1 MiB c32 | 3 256（3.2 GiB/s） | 8 703（≈8.5 GiB/s） | 9 055（≈8.8 GiB/s） |

- 1 MiB 场景提升 2.7×，达到 nginx 的 96%，`sendfile` 已生效（响应体不再经过用户态拷贝）。
- 小文件吞吐与 nginx 持平或略高；`/health` 与快路径前持平，说明合并写入抵消了自研写出的固定开销。
- 机器噪声较大：同一配置多次测量，`app.js` c64 在 69k–82k 之间波动，nginx 在 77k–80k 之间。

**限制**

- 仅明文 HTTP/1.1 受益；TLS（`sendfile` 无法穿透加密）、HTTP/2、HTTP/3 仍走 hyper/各自编码器。
- gzip 响应体不是文件，走普通流式写出，因此该场景仍落后 nginx（30.4k vs 48.4k），属于压缩实现而非编码器问题。
- 快路径不支持请求体、`Upgrade`、HTTP/1.0、超长请求头；这些请求会在消费任何字节前回退 hyper。
- Pipelining 已支持（缓冲复用），但一条连接上出现不支持的方法时会永久回退到 hyper。

## 附录 D：阶段 2——双模式回归与边界用例

**开关**：`RIX_FASTPATH=off`（或 `0`/`no`）强制走 hyper 编码器，默认开启。e2e 用它把同一批请求同时打到两种实现上做逐项比对。

**新增 [e2e_fastpath.rs](file:///workspace/crates/xrix/tests/e2e_fastpath.rs)**（同配置起两个实例，快路径 on / off）：

- 请求矩阵逐字段比对（状态码、`content-type`、`content-length`、`content-range`、`cache-control`、`expires`、`accept-ranges`、响应体）：`GET`/`HEAD` 文件、目录索引、404、`return` 响应、Range 206、`If-None-Match` 304、1 MiB 文件。
- gzip：两种实现都校验 `content-encoding: gzip`、gzip 魔数与 chunked 解码，帧大小不作比较（各编码器可自由分块）。
- 连接行为：同一连接 3 次 keep-alive 请求、一次写入两个请求（pipelining，响应按序）、`Connection: close` 后服务端确实关闭、空闲连接按 `client_header_timeout` 关闭。
- 异常输入：畸形请求行（400）、70 KiB 请求头（快路径缓冲上限 32 KiB，回退 hyper 后两者结果一致）、`POST` 回退。
- ETag/`last-modified` 不参与比对：两者都含 inode，两个实例使用各自的临时目录，天然不同；条件请求改为按各实例自己的 ETag 验证。

**边界结论**

- 两种实现的对外行为一致：`Date` 由快路径按秒缓存生成、`Connection` 由快路径统一写入、`304`/`204`/`HEAD` 不写实体、非文件响应按 `Content-Length` 或 chunked 输出。
- 超过 32 KiB 的请求头走回退，语义与纯 hyper 完全一致（不再自行拼 431）。
- 尝试把 chunked 帧合并成 16 KiB 批量写以改善 gzip：实测 27.2k（未合并 30.4k），多一次拷贝抵消收益，已回退。gzip 与 nginx 的差距来自压缩后端本身，不是编码器帧开销，需换更快实现（如 zlib-ng）才有明显改善。
- TLS/HTTP/2/HTTP/3 依旧不适用：`sendfile` 无法穿透 TLS 加密，h2/h3 各自编码器也不暴露 socket fd；这些路径保持原实现。

**回归**：`cargo test --workspace` 连跑两轮，18 个测试目标全部通过；`cargo clippy --all-targets -D warnings` 干净。一次全量并行运行中 `auth_basic_deny_and_rate_limit` 曾偶发失败一次（空响应，疑似端口/时序竞争），单测与全量重复 5 次均未复现。

## 附录 E：gzip 压缩后端替换（zlib-rs）

附录 C/D 把 gzip 差距归因到压缩后端而非编码器。本附录做同环境 A/B 验证：`async-compression` 经 `flate2` 选择 deflate 实现，在 `crates/rix-server` 中显式启用 `flate2` 的 `zlib-rs` 后端即可完成替换，无需改动调用代码。

**同环境 A/B（`wrk -t2 -c64 -d8s`，`Accept-Encoding: gzip`，同机 nginx 对照）**

| 后端 | gzip RPS（两次） | 未压缩 `app.js` |
| --- | --- | --- |
| miniz_oxide（默认） | 19 872 / 17 762 | 82 315 |
| zlib-rs | 32 433 / 32 633（复测 33 640） | 83 596 |
| nginx（zlib） | 50 038 | — |

- gzip 吞吐提升约 1.7×，未压缩路径无变化，说明收益来自压缩实现本身。
- 与 nginx 仍有约 1.5× 差距：nginx 使用 C 实现的 zlib，且分配/初始化路径更精简；继续逼近需要换成 zlib-ng（需 C 工具链）或复用压缩上下文，属可选优化。
- 回归：`cargo test --workspace` 18 个目标全过（gzip 用例仍校验 `content-encoding`、gzip 魔数与解压后内容），`clippy -D warnings` 干净。

## 附录 F：终态复测对照（RIX 快路径 / RIX 回退 / nginx）

同机（2 vCPU）、同一份文件（`/tmp/bench-root`）、`wrk -t2 -d10s`，每档跑两轮取两次实测值；gzip 档 `gzip_min_length 256`、`gzip_types` 含 `text/javascript`（`.js` 的 MIME 为 `text/javascript`，若只写 `application/javascript` 则不会压缩）。

| 场景 | RIX 快路径 | RIX 回退（hyper） | nginx | 快路径/nginx |
| --- | --- | --- | --- | --- |
| app.js 755B c64 | 82.99k / 82.47k | 83.68k / 79.94k | 89.73k / 90.27k | 92% |
| index.html 309B c64 | 88.17k / 86.82k | 89.75k / 90.23k | 88.26k / 89.13k | 99% |
| /health c64 | 106.72k / 105.98k | 105.10k / 104.93k | 127.57k / 127.67k | 83% |
| app.js + gzip c64 | 32.59k / 33.53k | 32.52k / 32.83k | 53.13k / 52.90k | 62% |
| 1 MiB c32 | 7.48 / 7.39 GB/s | 2.70 / 2.73 GB/s | 8.78 / 8.72 GB/s | 85% |
| 线程数（大文件后） | 4 | 54 | — | — |
| RSS | 11 MiB | 10 MiB | — | — |

结论：

- 快路径的收益集中在零拷贝大文件：1 MiB 从 2.7 GB/s 提到 7.4 GB/s（2.7×），线程数从 54 降到 4（不再走阻塞池分块读）。
- 小文件三档（app.js / index.html / health）与 hyper 路径基本持平，此前 72k→82k 的差异在本机未复现，应视为噪声；报告相应口径以本表为准。
- 与 nginx 的剩余差距有三处：`/health` 83%（每请求固定开销，两条 RIX 路径一致，瓶颈不在文件 I/O）、gzip 62%（压缩后端，见附录 E）、1 MiB 85%（`sendfile` 已生效，差距来自连接与策略开销）。
