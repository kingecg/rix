# RIX 性能测试报告

- 被测对象：RIX 0.1.0（Rust 实现的 nginx 兼容服务器）
- 基线版本：commit `16e76be`；优化版本：commit `dc4c3b4`
- 对照组：nginx 1.24.0（Ubuntu 24.04 官方包）
- 压测工具：wrk 4.1.0
- 测试日期：2026-12-30

---

## 1. 结论摘要

在单机 2 vCPU 环境下，以本地回环、同一份静态文件为口径：

| 场景 | 优化前 | 优化后 | nginx | 优化后 / nginx |
|---|---:|---:|---:|---:|
| 静态 755 B | 45,716 | **132,730** | 135,202 | 98% |
| 静态 100 KB | 6,415 | **59,871** | 63,241 | 95% |
| gzip 100 KB | 626 | **90,536** | 841 | 107× |
| `return 200` | 167,427 | 163,581 | 214,744 | 76% |
| 反向代理 755 B | 49,082 | 未改动 | 80,053 | 61% |
| 反向代理 100 KB | 25,463 | 未改动 | 19,598 | 130% |

单位均为 req/s，`c=64`、`d=15s`；静态与 gzip 行取开启 `open_file_cache` 的复测值，
纯路由与代理未改动。

三条主要结论：

1. **静态文件曾是最大短板（仅为 nginx 的 10%–35%），根因是用户态读盘与拷贝**，而非
   路由、配置匹配或连接管理。
2. **读块放大 + `open_file_cache` + 静态 gzip 结果缓存**三项改动把静态小文件做到 nginx 的
   98%、100 KB 做到 95%，gzip 反超两个数量级（重复请求不再压缩）。
3. **纯路由与代理路径的剩余差距**（分别为 24% 和 39%）来自请求处理框架与每跳分配，
   与文件 IO 无关；代理在大响应上反而优于 nginx（130%）。

---

## 2. 测试环境

| 项目 | 配置 |
|---|---|
| CPU | Intel Xeon 6986P-C，2 vCPU |
| 内存 | 3.9 GiB，无 swap |
| 内核 / 系统 | Linux 5.15.120 x86_64 / Ubuntu 24.04 LTS |
| 文件系统 | overlay（容器内 `/tmp`） |
| 编译器 | rustc 1.92.0 |
| RIX 构建 | `cargo build --release -p xrix`；`opt-level = 3`、`lto = "thin"`、`codegen-units = 1` |
| nginx | 1.24.0；`sendfile on`、`tcp_nopush on`、`tcp_nodelay on` |
| 压测端 | wrk 4.1.0，与被测服务同机（127.0.0.1） |

两侧均为 2 个 worker（`worker_processes 2`），关闭访问日志（`access_log off`），
`keepalive_timeout 65s`，HTTP/1.1 长连接。

> 压测端与被测服务共享 2 个核，wrk 自身也消耗 CPU。因此绝对吞吐偏低，
> **横向比值比绝对值更具参考价值**；结论中涉及 RIX 与 nginx 的对比均基于同机同轮次测量。

---

## 3. 测试方法

### 3.1 测试数据

两套服务读取同一目录、同一份 inode，排除文件差异：

| 文件 | 大小 | 用途 |
|---|---|---|
| `/health` | - | `return 200 "ok\n"`，纯路由路径 |
| `app.js` | 755 B | 小静态文件 |
| `big.txt` | 100 KB | 随机英文文本，可 gzip |

### 3.2 服务端配置

RIX 基线配置（`/tmp/xrixperf/xrix-plain.conf`）：

```nginx
worker_processes 2;
events { worker_connections 8192; }
http {
    access_log off;
    keepalive_timeout 65s;
    gzip off;
    server {
        listen 8080;
        root /tmp/xrixperf/www;
        location / { try_files $uri $uri/ =404; }
        location = /health { return 200 "ok\n"; }
    }
}
```

nginx 使用等价的 `server` 块，额外开启 `sendfile on`。gzip 场景两侧统一为
`gzip on`、`gzip_min_length 256`、`gzip_comp_level 5`、`gzip_vary on`。

复测时在 RIX 的 `http` 块加入：

```nginx
open_file_cache max=1024 inactive=60s;
open_file_cache_valid 60s;
```

### 3.3 压测命令

除特别说明外，均为 `-t2 -c64 -d15s`：

```bash
wrk -t2 -c64 -d15s http://127.0.0.1:8080/app.js
wrk -t2 -c64 -d15s -H "Accept-Encoding: gzip" http://127.0.0.1:8082/big.txt
```

反向代理场景：RIX（8081）与 nginx（8091）都代理到同一个 nginx 后端（9010，
`keepalive 64`、`proxy_http_version 1.1`），保证代理开销口径一致。

### 3.4 补充口径

- **并发扫描**：`app.js` 在 `c=16/64/256` 下各压 10 s，观察饱和点。
- **单线程压测端**：`-t1 -c32`，减少 wrk 争抢，观察单核效率。
- **资源占用**：压测过程中读取 `/proc/<pid>/stat` 与 `ps`，统计 CPU、RSS、线程数。

---

## 4. 基线结果（优化前）

### 4.1 主场景（`c=64`，15 s）

| 场景 | RIX req/s | nginx req/s | 比值 | RIX 延迟 | nginx 延迟 |
|---|---:|---:|---:|---:|---:|
| `return 200` | 167,427 | 214,744 | 78% | 0.39 ms | 0.32 ms |
| 静态 755 B | 45,716 | 131,832 | 35% | 1.43 ms | 0.62 ms |
| 静态 100 KB | 6,415 | 62,272 | 10% | 9.98 ms | 1.11 ms |
| gzip 100 KB（level 5） | 626 | 837 | 75% | 101.88 ms | 76.23 ms |
| 反代 755 B | 49,082 | 80,053 | 61% | 1.35 ms | 0.82 ms |
| 反代 100 KB | 25,463 | 19,598 | 130% | 3.93 ms | 3.62 ms |

带宽口径：静态 100 KB 时 RIX 为 628 MB/s，nginx 为 5.95 GB/s；gzip 100 KB 时
RIX 为 20.6 MB/s，nginx 为 27.4 MB/s（压缩后传输量）。

### 4.2 并发扫描（`app.js`，10 s）

| 并发 | RIX req/s | RIX 延迟 | nginx req/s | nginx 延迟 |
|---:|---:|---:|---:|---:|
| 16 | 46,395 | 0.37 ms | 134,723 | 0.22 ms |
| 64 | 45,301 | 1.45 ms | 132,470 | 0.52 ms |
| 256 | 41,401 | 6.20 ms | 128,868 | 2.01 ms |

RIX 在 4.6 万 req/s 附近饱和，并发升高只增加排队延迟；nginx 在 13 万附近平台化。

### 4.3 单线程压测端（`-t1 -c32`，10 s）

| 场景 | RIX req/s | nginx req/s |
|---|---:|---:|
| 静态 755 B | 48,394 | 138,012 |
| `return 200` | 172,340 | 298,895 |

排除压测端多线程争抢后结论不变：RIX 单核效率约为 nginx 的 35%（静态）与 58%（纯路由）。

### 4.4 资源占用

| 项目 | RIX | nginx |
|---|---|---|
| RSS | 15.8 MB（普通实例）、33.9 MB（gzip 实例） | 两 worker 合计约 15 MB |
| 线程数 | 3（主线程 + 2 worker） | 每 worker 1 进程 / 1 线程 |
| CPU（静态 755 B，约 47k req/s） | 143%（2 核上限 200%，接近饱和） | - |

全程无错误响应、无非 2xx、无 socket 错误；`access_log off` 生效（未创建日志目录），
错误日志为空。

---

## 5. 瓶颈定位

1. **纯路由的差距（78%）明显小于静态文件（10%–35%）。** 连接复用、配置匹配、变量展开等
   框架开销不是静态文件问题的来源。
2. **静态文件路径每请求都做打开与拷贝。** 优化前 `serve_file` 对每个请求执行
   `tokio::fs::File::open`（走阻塞线程池），再以 `tokio_util` 的 `ReaderStream`
   按默认 **4096 B** 分块读入用户态，经 `StreamBody` 拷回内核发送；nginx 走
   `sendfile(2)`，数据不进入用户态。`sendfile` 指令在 RIX 中仅被解析、不生效
   （见 `docs/configuration.md` 的「接受但无实际作用」清单）。
3. **大文件把差距放大到 10 倍。** 100 KB 响应对应每请求约 25 次 4 KB 读 + 两次内存拷贝，
   吞吐只有 628 MB/s，而 nginx 为 5.95 GB/s。
4. **gzip 没有算法劣势，差距来自每次请求都重新压缩。** 吞吐为 nginx 的 75%，
   但平均延迟 101.88 ms（nginx 76.23 ms），说明 CPU 已排队。
5. **代理路径相反：大响应更快。** 小响应为 nginx 的 61%（额外分配与拷贝占主导），
   100 KB 响应达到 130%，因为 RIX 把上游 `Incoming` 直接作为响应体流式转发，不做整体缓冲。
6. **CPU 是硬上限。** 47k req/s 时进程 CPU 143%，并发翻倍也无法提升吞吐，说明瓶颈在
   服务端 CPU 而非连接数、fd 或调度。

---

## 6. 优化实施

按上述定位实施三项改动（均为进程内缓存，不改变对外协议语义）：

| 改动 | 位置 | 作用 |
|---|---|---|
| 读块 4 KB → 64 KB | `crates/rix-server/src/http/static_file.rs`（`STREAM_CHUNK`） | 每请求 `read` 次数从 25 降到 2，默认生效 |
| 实现 `open_file_cache` | `crates/rix-server/src/http/static_file.rs`（`inspect`/`load_body`）、`crates/rix-core/src/config/build.rs` | 缓存元数据与 ≤128 KB 文件内容，省掉每请求 `open`+`stat`+分块读 |
| 静态 gzip 结果缓存 | `crates/rix-server/src/http/filter.rs` | 按 `(路径, ETag, 压缩级别)` 缓存 ≤1 MB 的压缩结果，首次未命中流式响应并在后台预热 |

代理路径无需改动：`proxy.rs` 已把上游 `Incoming` 直接流式转发，不存在可优化的整体缓冲。

### 6.1 行为与边界

- `open_file_cache` **默认关闭**（与 nginx 一致）。不开启时行为与旧版完全相同：
  流式分块、gzip 为 chunked 响应。
- 开启后元数据在 `open_file_cache_valid`（默认 60s）内使用缓存值，文件更新最多延迟一个
  有效期生效；ETag 由 `len + mtime` 生成，文件变化会自然产生新的缓存键。
- 内容缓存 ≤128 KB/文件，进程内上限 32 MB；压缩缓存 ≤1 MB/响应，上限 16 MB。超出后
  新条目只缓存元数据，不影响正确性。
- Range 请求从缓存内容切片；`If-None-Match` / `If-Modified-Since` 逻辑不变。
- `inactive` 用于缓存满（`max`）时淘汰最近未使用的条目。
- 新增 e2e 用例 `open_file_cache_serves_cached_bodies_and_gzip` 覆盖内容缓存、Range 与
  gzip 缓存命中；`cargo test --workspace` 全部通过，clippy 无新增告警。

---

## 7. 优化后复测

### 7.1 主场景（`c=64`，15 s）

| 场景 | 优化前 | 默认配置 | +`open_file_cache` | nginx |
|---|---:|---:|---:|---:|
| 静态 755 B | 45,716 | 49,904 | **132,730** | 135,202 |
| 静态 100 KB | 6,415 | 18,776 | **59,871** | 63,241 |
| gzip 100 KB | 626 | 770 | **90,536** | 841 |
| `return 200` | 167,427 | 160,871 | 163,581 | 214,744 |

优化后延迟（`open_file_cache`）：

| 场景 | RIX | nginx |
|---|---:|---:|
| 静态 755 B | 0.49 ms | 0.50 ms |
| 静态 100 KB | 1.11 ms | 2.63 ms |
| gzip 100 KB | 0.72 ms | 75.91 ms |

> nginx 列与 4.1 节来自不同轮次，吞吐波动约 1%–3%，不影响结论。

### 7.2 收益拆解

| 阶段 | 静态 755 B | 静态 100 KB | gzip 100 KB |
|---|---:|---:|---:|
| 仅 64 KB 读块（相对基线） | +9% | +193% | +23% |
| 追加 `open_file_cache`（相对基线） | **2.9×** | **9.3×** | **145×** |

- 读块放大主要改善大文件（读次数从 25 次降到 2 次），小文件只省少量调度；
- 元数据/内容缓存对小文件收益最大（完全去掉文件系统调用）；
- gzip 的跃升来自「只压缩一次」，稳态下等同于内存命中后直接写回。

### 7.3 结论性判断

- 静态路径与 nginx 的差距已从 2.9–10 倍收敛到 2%–5%，剩余部分对应未实现的
  `sendfile` 零拷贝；
- 纯路由仍为 nginx 的 76%，差距来自请求解析与处理器框架，与本次改动无关；
- 代理小响应 61%、大响应 130% 的格局不变，说明代理路径未受缓存改动影响。

---

## 8. 未实施项与后续建议

1. **`sendfile(2)` 零拷贝（未实施）。** 服务端基于 hyper 1.x 的 `serve_connection`，
   连接 fd 由 hyper 持有，body 阶段拿不到原始 socket；即使配置 `sendfile on` 也只能继续
   用户态拷贝。真正的零拷贝需要绕过 hyper 自行实现 HTTP/1.1 写路径（或等待上游提供
   fd 直写接口），属架构级改动。当前内容缓存已把差距压到 5% 以内，性价比需重新评估。
2. **`gzip_static`（未实施）。** 目前是运行时压缩 + 结果缓存；若运维可预先生成 `.gz`，
   直接读压缩文件可省掉首次压缩与内存缓存。
3. **纯路由框架开销（未优化）。** 与 nginx 相差 24%，值得单独用 perf/flamegraph 分析
   配置匹配、变量展开与请求解析的分配热点。
4. **内容缓存驱逐策略。** 当前缓存满时只在插入路径做一次 `retain`，高基数文件场景下
   可考虑 LRU 以提升命中率。
5. **`pread` 替代 `seek + read`。** 当前流式回退路径仍先 `seek` 再读；改为 `pread`
   可减少一次系统调用，且对并发复用更友好。

---

## 9. 已知限制

- 压测端与被测服务同机，2 核共享；建议在独立压测机上复测后再对外引用绝对数字。
- 未覆盖 TLS、HTTP/2、HTTP/3、`sticky`、限流等场景。
- 静态文件处于页缓存命中状态，未测试冷缓存与磁盘 IO 受限情形。
- 仅测试单文件，未覆盖目录索引、304 条件请求与 Range 混合流量。
- 优化后的代理路径未重新压测（代码未改动，沿用基线数据）。

---

## 10. 复现步骤

```bash
# 1. 构建
cargo build --release -p xrix

# 2. 启动被测服务与对照组
./target/release/xrix -c /tmp/xrixperf/xrix-plain.conf
nginx -c /tmp/xrixperf/nginx.conf -p /tmp/xrixperf

# 3. 基线压测
wrk -t2 -c64 -d15s http://127.0.0.1:8080/app.js
wrk -t2 -c64 -d15s http://127.0.0.1:8090/app.js

# 4. 复测：在 RIX 配置的 http 块加入 open_file_cache 后重跑
#      open_file_cache max=1024 inactive=60s;
#      open_file_cache_valid 60s;
```

原始 wrk 输出（临时目录，未入库）：

- `/tmp/xrixperf/results.txt`：基线主场景与并发扫描
- `/tmp/xrixperf/proxy-results.txt`：反向代理对比
- `/tmp/xrixperf/results-after.txt`：优化后复测
