# 性能测试报告

- 测试日期：2026-12-30
- 被测版本：RIX 0.1.0（`x86_64-unknown-linux-gnu`，release 构建）
- 测试场景：静态文件服务（`examples/nginx.conf`，监听 `:8080`）
- 压测工具：`scripts/bench.sh`（本机未安装 `wrk`，回退到内置 Python asyncio 客户端）

## 1. 测试环境

| 项目 | 配置 |
| --- | --- |
| CPU | Intel Xeon 6986P-C，2 vCPU |
| 内存 | 3.8 GiB |
| 操作系统 | Linux 5.15.120 x86_64 |
| 工具链 | rustc 1.92.0 / cargo 1.92.0 |
| 构建参数 | `profile.release`：`opt-level=3`、`lto=thin`、`codegen-units=1` |
| 可执行文件 | `target/release/xrix`，12 MiB |
| 服务端配置 | `worker_processes auto`（2 进程/线程）、`keepalive_timeout 65s`、`gzip on`（`gzip_min_length 256`、`comp_level 5`） |
| 压测客户端 | Python 3.14.11，asyncio，每请求新建 TCP 连接（`Connection: close`） |

## 2. 测试方法

1. `cargo build --release -p xrix` 构建，`./target/release/xrix -t -c examples/nginx.conf` 校验配置通过。
2. `./target/release/xrix -c examples/nginx.conf` 启动，`curl` 确认 `/health`、`/index.html`、`/assets/app.js` 均返回 200。
3. 每个场景先以 8 并发预热 2 s，再按目标并发连续压测 5 s，记录总请求数、成功率与 RPS。
4. 并发梯度取 32 / 64 / 128，另测 `/index.html`（309 B）与 `/health`（`return 200 "ok\n"`，3 B）作为对照。

响应体大小：`/assets/app.js` 755 B（启用 gzip 时以 `content-encoding: gzip` + `transfer-encoding: chunked` 返回）。

## 3. 测试结果

| 场景 | 并发 | 请求数 | 失败数 | RPS |
| --- | --- | --- | --- | --- |
| `/assets/app.js` | 32 | 33606 | 0 | 6721.2 |
| `/assets/app.js` | 32 | 38622 | 0 | 7724.4 |
| `/assets/app.js` | 64 | 39707 | 0 | 7941.4 |
| `/assets/app.js` | 64 | 37367 | 0 | 7473.4 |
| `/assets/app.js` | 128 | 42734 | 0 | 8546.8 |
| `/assets/app.js` | 128 | 40981 | 0 | 8196.2 |
| `/index.html` | 32 | 37461 | 0 | 7492.2 |
| `/health` | 32 | 42945 | 0 | 8589.0 |

汇总：表中场景合计 313 423 个请求，另有 11 837 次预热请求，失败数为 0。

按并发的均值：32 并发约 7.2k RPS，64 并发约 7.7k RPS，128 并发约 8.3k RPS。

## 4. 服务端资源占用

在 128 并发、约 5 s 的压测轮次中采样主进程：

| 指标 | 数值 |
| --- | --- |
| 空闲 RSS | 8.4 MiB |
| 压测峰值 RSS | 17.7 MiB |
| CPU 时间 | 5.16 s 墙钟内消耗 2.94 s CPU |
| CPU 利用率 | 约 57% 单核（约 0.57 core） |

## 5. 结果分析

1. **吞吐随并发上升但增幅收窄**：32 → 64 → 128 并发仅从约 7.2k 提升到约 8.3k RPS，而服务端只用到约 0.57 个核，说明瓶颈在压测客户端（Python GIL + 每请求 TCP 握手），而非 RIX 本身。
2. **稳定性良好**：从 2 s 预热到 128 并发持续压测，全程无失败、无非 200 响应，服务端未出现重启或报错。
3. **小文件路径开销低**：`/health`（直接 `return`）与 755 B 静态文件、309 B `index.html` 的吞吐处于同一量级（7.5k ~ 8.6k RPS），说明静态文件读取与响应构造不是主要开销。
4. **gzip 生效**：带 `Accept-Encoding: gzip` 请求 `app.js` 时返回 `content-encoding: gzip`，以 chunked 传输且不再携带强 `ETag`，与未压缩响应（带 `etag`、`content-length`）区分开。

## 6. 局限

- 压测客户端为 Python asyncio 回退实现，每请求新建 TCP 连接且受 GIL 限制，数值偏保守，也无法给出 p50/p99 延迟分位数。
- 测试机为 2 vCPU 共享环境，绝对值仅适合本机横向对比，不宜直接作为生产容量依据。
- 本机未安装 nginx，未在同一机器上采集 nginx 基线。
- 未覆盖 HTTPS、HTTP/2、HTTP/3、反向代理与 WebSocket 等路径，这些场景的开销会高于静态文件。

## 7. 复现步骤

```bash
cargo build --release -p xrix
./target/release/xrix -c examples/nginx.conf

# 另开终端
./scripts/bench.sh http://127.0.0.1:8080/assets/app.js 5 32
./scripts/bench.sh http://127.0.0.1:8080/assets/app.js 5 128
```

安装 `wrk` 后脚本会自动改用 `wrk -t<c> -c<c> -d<5>s`，得到更精确的延迟统计。

## 8. 后续建议

1. 在压测机安装 `wrk`，补充 p50/p90/p99 延迟与 keep-alive 复用场景的数据。
2. 同机部署 nginx 作为基线，对相同静态文件做对照。
3. 增加 TLS、HTTP/2、反向代理等场景的压测，形成完整性能画像。
4. 若需要更高吞吐结论，应提高压测端配置（多进程/多机施压），避免客户端成为瓶颈。
