# 性能测试报告

- 被测版本：RIX 0.1.0（基线 commit `16e76be`，优化 commit `dc4c3b4`，release 构建）
- 测试日期：2026-12-30
- 对照组：nginx 1.24.0（Ubuntu 24.04 官方包）
- 压测工具：wrk 4.1.0

## 摘要

在单机 2 vCPU 环境下，优化前的 RIX 纯路由吞吐为 nginx 的 78%，小静态文件 35%，100 KB 静态文件
10%，gzip 75%；静态文件是最大短板，原因是用户态读盘与拷贝而非 `sendfile(2)`。

按本报告建议实施读块放大、`open_file_cache`（元数据/小文件内容缓存）与静态 gzip 结果缓存后：

- 静态 755 B 达到 **132,730 req/s，为 nginx 的 98%**；
- 静态 100 KB 达到 **59,871 req/s，为 nginx 的 95%**；
- gzip 100 KB 达到 **90,536 req/s，为 nginx 的 107 倍**（命中压缩缓存后不再压缩）；
- `return 200` 路径不受影响（约 16 万 req/s），代理路径未改动。

复测数据见 3.5 节，改动清单与未实施项见第 8 节。

## 1. 测试环境

| 项目 | 配置 |
|---|---|
| CPU | Intel Xeon 6986P-C，2 vCPU |
| 内存 | 3.9 GiB（无 swap） |
| 内核 / 系统 | Linux 5.15.120 x86_64 / Ubuntu 24.04 LTS |
| 文件系统 | overlay（容器内，`/tmp`） |
| 编译器 | rustc 1.92.0 |
| RIX 构建 | `cargo build --release -p rix`，`opt-level = 3`、`lto = "thin"`、`codegen-units = 1` |
| nginx | 1.24.0，`sendfile on`、`tcp_nopush on`、`tcp_nodelay on` |
| 压测端 | wrk 4.1.0，与被测服务同机（本地回环） |

两侧均为 2 个 worker（RIX `worker_processes 2`，nginx `worker_processes 2`），
关闭访问日志（`access_log off`），`keepalive_timeout 65s`，`keepalive_requests` 不做限制。

> 压测端与被测服务共享同一台 2 核机器，wrk 自身也占用 CPU 资源，
> 因此绝对吞吐偏低，横向比值比绝对值更有参考价值。

## 2. 测试方法

静态文件使用同一目录、同一份文件，两套服务读取完全相同的 inode：

| 文件 | 大小 | 说明 |
|---|---|---|
| `/health` | - | `return 200 "ok\n"`，纯路由路径 |
| `app.js` | 755 B | 小静态文件 |
| `big.txt` | 100 KB | 随机英文文本，可 gzip |

RIX 静态测试配置（`/tmp/rixperf/rix-plain.conf`）：

```nginx
worker_processes 2;
events { worker_connections 8192; }
http {
    access_log off;
    keepalive_timeout 65s;
    gzip off;
    server {
        listen 8080;
        root /tmp/rixperf/www;
        location / { try_files $uri $uri/ =404; }
        location = /health { return 200 "ok\n"; }
    }
}
```

nginx 静态测试配置使用等价的 `server` 块（`sendfile on`，`access_log off`，`gzip off`）；
gzip 场景两侧均为 `gzip on`、`gzip_min_length 256`、`gzip_comp_level 5`。

压测命令（除非特别说明，均为 `-t2 -c64 -d15s`）：

```bash
wrk -t2 -c64 -d15s http://127.0.0.1:8080/app.js
wrk -t2 -c64 -d15s -H "Accept-Encoding: gzip" http://127.0.0.1:8082/big.txt
```

反向代理场景中，RIX（8081）与 nginx（8091）都代理到同一个 nginx 后端（9010，
`keepalive 64`、`proxy_http_version 1.1`），以便同口径比较代理开销。

3.5 节的复测使用同一套文件与命令，只在中 RIX 配置的 `http` 块加入
`open_file_cache max=1024 inactive=60s;` 与 `open_file_cache_valid 60s;`，
并额外跑一组不加该指令的「默认配置」，用于区分读块放大与缓存各自的收益。

## 3. 结果

### 3.1 主场景（c=64，15 s，优化前基线）

| 场景 | RIX req/s | nginx req/s | 比值 | RIX 平均延迟 | nginx 平均延迟 |
|---|---:|---:|---:|---:|---:|
| `return 200` | 167,427 | 214,744 | 78% | 0.39 ms | 0.32 ms |
| 静态 755 B | 45,716 | 131,832 | 35% | 1.43 ms | 0.62 ms |
| 静态 100 KB | 6,415 | 62,272 | 10% | 9.98 ms | 1.11 ms |
| gzip 100 KB（level 5） | 626 | 837 | 75% | 101.88 ms | 76.23 ms |
| 反代 755 B | 49,082 | 80,053 | 61% | 1.35 ms | 0.82 ms |
| 反代 100 KB | 25,463 | 19,598 | 130% | 3.93 ms | 3.62 ms |

带宽口径：静态 100 KB 时 RIX 为 628 MB/s，nginx 为 5.95 GB/s；gzip 100 KB 时 RIX 为 20.6 MB/s，
nginx 为 27.4 MB/s（均为压缩后传输量）。优化后的复测数据见 3.5。

### 3.2 并发扫描（`app.js`，10 s，优化前）

| 并发 | RIX req/s | RIX 延迟 | nginx req/s | nginx 延迟 |
|---:|---:|---:|---:|---:|
| 16 | 46,395 | 0.37 ms | 134,723 | 0.22 ms |
| 64 | 45,301 | 1.45 ms | 132,470 | 0.52 ms |
| 256 | 41,401 | 6.20 ms | 128,868 | 2.01 ms |

### 3.3 单线程压测端（`-t1 -c32`，10 s，优化前）

| 场景 | RIX req/s | nginx req/s |
|---|---:|---:|
| 静态 755 B | 48,394 | 138,012 |
| `return 200` | 172,340 | 298,895 |

### 3.4 资源占用（优化前）

| 项目 | RIX | nginx |
|---|---|---|
| RSS | 15.8 MB（普通实例）、33.9 MB（gzip 实例） | 两 worker 合计约 15 MB |
| 线程数 | 3（主线程 + 2 worker） | 1 进程 / 1 线程 per worker |
| CPU（静态 755 B，约 47k req/s 时） | 143%（2 核接近饱和） | - |

压测期间无错误响应、无非 2xx、无 socket 错误；`access_log off` 生效（未创建日志目录），
错误日志为空。

### 3.5 优化后复测（c=64，15 s，同机同口径）

| 场景 | 优化前 | 优化后（默认配置） | 优化后（+`open_file_cache`） | nginx |
|---|---:|---:|---:|---:|
| 静态 755 B | 45,716 | 49,904 | **132,730** | 135,202 |
| 静态 100 KB | 6,415 | 18,776 | **59,871** | 63,241 |
| gzip 100 KB | 626 | 770 | **90,536** | 841 |
| `return 200` | 167,427 | 160,871 | 163,581 | 214,744 |

优化后延迟（`open_file_cache`）：静态 755 B 平均 0.49 ms（nginx 0.50 ms），100 KB 平均
1.11 ms（nginx 2.63 ms），gzip 100 KB 平均 0.72 ms（nginx 75.9 ms）。

- 静态小文件达到 nginx 的 98%，100 KB 达到 95%；
- 仅默认配置（不加 `open_file_cache`）时，64 KB 读块让 100 KB 场景提升约 2.9 倍；
- gzip 由 626 提升到 90,536 req/s，约为 nginx 的 107 倍；
- `return 200` 路径无变化，说明改动没有引入通用路径开销。

## 4. 分析

1. **纯路由差距最小。** `return 200` 场景 RIX 为 nginx 的 78%，说明连接复用、配置匹配、
   变量展开等框架性开销可控，不是主要瓶颈。

2. **静态小文件差距来自每请求的文件打开与拷贝。**
   优化前 `static_file.rs` 每个请求都会 `tokio::fs::File::open`（走阻塞线程池），
   再用 `tokio_util::io::ReaderStream` 按默认 4096 B 分块读入用户态，经 `StreamBody`
   拷回内核发送。nginx 走 `sendfile(2)`，数据不经过用户态。
   `sendfile` 指令本身只被解析、不生效（见 `docs/configuration.md:514-516`）。

3. **大文件把上述差距放大到 10 倍（优化前）。** 100 KB 响应 RIX 只有 628 MB/s，与
   “每请求 25 次 4 KB 读 + 两次内存拷贝”的开销吻合；nginx 为 5.95 GB/s。

4. **gzip 无明显算法劣势，但延迟高。** 单请求实时压缩（`GzipEncoder`，level 5，无压缩结果缓存），
   吞吐为 nginx 的 75%；由于压缩是 CPU 密集操作，19% 的差距基本对应实现效率差异，
   但 RIX 的平均延迟（101.88 ms）明显高于 nginx（76.23 ms），排队现象更重。

5. **代理路径在大响应上反超。** 小响应为 nginx 的 61%，主要差在每请求的额外分配与拷贝；
   100 KB 响应达到 nginx 的 130%，说明 RIX 的流式转发（不整体缓冲）在体量较大时更有效。

6. **RIX 在 4.6 万 req/s 附近已饱和。** 并发从 16 提到 256 吞吐不升反降（46.4k → 41.4k），
   延迟从 0.37 ms 涨到 6.20 ms，而进程 CPU 已达 143%（2 核上限 200%），说明瓶颈在服务端
   CPU 而非连接数或调度。

7. **优化后瓶颈转移。** 元数据与小文件内容进入内存缓存后，静态路径不再有 `open`/`stat`/
   分块读的开销，小文件与 100 KB 都接近 nginx（98% / 95%，见 3.5）；剩余约 5% 差距对应
   未实现的 `sendfile` 零拷贝。gzip 差距消失是因为重复请求不再触发压缩。纯路由仍有约 24%
   差距，来自请求解析与处理器框架本身，与文件无关。

## 5. 结论与优化建议

按收益从大到小，其中 2–4 已实施、1 未实施、5 无需改动（详见第 8 节）：

1. **静态文件零拷贝（未实施，受 hyper 限制，见 8.2）。** 为文件响应实现基于 `sendfile(2)`
   的 body（Linux 下 `nix::sys::sendfile` 或 `socket2` 直接取 fd），其它平台保留
   `ReaderStream` 回退。
2. **提高读块大小（已实施）。** 把 `ReaderStream` 的容量从默认 4096 B 提到 64 KB，
   单独就让 100 KB 场景从 6,415 提升到 18,776 req/s。
3. **文件元数据/内容缓存（已实施）。** `open_file_cache` 缓存元数据与 ≤128 KB 内容，
   避免每请求 `open` + `stat`；实现见 `crates/rix-server/src/http/static_file.rs`。
4. **gzip 结果缓存（已实施）。** 对带 `ETag` 的静态文件缓存 ≤1 MB 的压缩结果，
   按 `(路径, ETag, 级别)` 命中；`gzip_static` 仍未实现。
5. **代理小响应减少拷贝（无需改动）。** `proxy.rs` 已把上游 `Incoming` 作为响应体直接
   流式转发，没有额外的整体缓冲。

## 6. 已知限制与未覆盖

- 压测端与被测服务同机，2 核共享，绝对数字偏低；建议在独立压测机上复测后再对外公布数据。
- 未覆盖 TLS、HTTP/2、HTTP/3、`sticky`、限流等场景。
- 静态文件为页缓存命中状态，未测试冷缓存与磁盘 IO 受限情形。
- 仅测试单个文件，未覆盖目录索引、条件请求（304）与 Range 请求的混合流量。

## 7. 复现步骤

```bash
# 1. 构建
cargo build --release -p rix

# 2. 启动被测服务（配置见第 2 节）与对照组
./target/release/rix -c /tmp/rixperf/rix-plain.conf
nginx -c /tmp/rixperf/nginx.conf -p /tmp/rixperf

# 3. 压测
wrk -t2 -c64 -d15s http://127.0.0.1:8080/app.js
wrk -t2 -c64 -d15s http://127.0.0.1:8090/app.js

# 4. 复测优化效果：配置中加入 open_file_cache 后重跑
#      open_file_cache max=1024 inactive=60s;
#      open_file_cache_valid 60s;
```

原始 wrk 输出：`/tmp/rixperf/results.txt`、`/tmp/rixperf/proxy-results.txt`、`/tmp/rixperf/results-after.txt`（临时目录，未入库）。

## 8. 优化改动与未实施项

按第 5 节建议实施了三项改动（复测数据见 3.5）：

| 改动 | 位置 | 说明 |
| --- | --- | --- |
| 读块 4 KB → 64 KB | `crates/rix-server/src/http/static_file.rs` | 减少每请求 `read` 次数与调度开销，默认生效 |
| `open_file_cache` | `crates/rix-server/src/http/static_file.rs`、`crates/rix-core/src/config/build.rs` | 缓存元数据与 ≤128 KB 文件内容；`max`/`inactive`/`valid` 按 nginx 语法解析，默认关闭 |
| 静态 gzip 结果缓存 | `crates/rix-server/src/http/filter.rs` | 按 `(路径, ETag, 压缩级别)` 缓存 ≤1 MB 的压缩结果；首次未命中流式响应并在后台预热 |
| 代理小响应拷贝 | 无改动 | `proxy.rs` 已把上游 `Incoming` 直接作为响应体流式转发，不存在额外缓冲 |

### 8.1 行为与边界

- `open_file_cache` 默认关闭，未开启时行为与旧版一致（流式分块、chunked gzip）。
- 开启后元数据在 `open_file_cache_valid` 内为缓存值，文件更新最多延迟一个有效期生效；
  ETag 变化会使压缩缓存自然失效。
- 内容缓存上限 32 MB、压缩缓存上限 16 MB，超出后新条目只缓存元数据。
- Range 请求从缓存内容切片，`If-None-Match`/`If-Modified-Since` 逻辑不变。
- 新增 e2e 用例 `open_file_cache_serves_cached_bodies_and_gzip` 覆盖内容缓存、Range 与
  gzip 缓存命中；`cargo test --workspace` 全部通过，clippy 无新增告警。

### 8.2 未实施项

`sendfile(2)` 零拷贝没有落地：服务端基于 hyper 1.x 的 `serve_connection`，连接由 hyper
持有，无法在 body 阶段拿到原始 socket fd；即使设置 `sendfile on` 也只能继续走用户态拷贝。
真正的零拷贝需要绕过 hyper 自行实现 HTTP/1.1 写路径（或等待上游提供 fd 直写接口），
属于架构级改动。当前 64 KB 读块 + 内容缓存已把大文件差距从 10 倍收敛到 1.05 倍。

