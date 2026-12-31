RIX 的第四个版本。相对 v0.1.2 只有一处行为修正，其余功能与性能数据不变。

## v0.1.3 变更

**代理先缓冲再联系上游**：请求体没有 `Content-Length`（chunked / HTTP/2）时，v0.1.2 是一边流式转发一边判 `client_max_body_size`。如果上游抢先回包（例如只读请求头就返回 200），超限请求会被放行。现在改为先在本地缓冲并按上限校验，超限直接返回 413、不联系上游，与 nginx 默认的 `proxy_request_buffering on` 一致。

带 `Content-Length` 的请求不受影响：仍先按长度校验，再流式转发。代价是无长度请求体最多会占用 `client_max_body_size` 大小的内存，且 `proxy_request_buffering off` 目前仍然没有效果。

这一版同时修掉了 CI 上 `chunked_body_over_limit_returns_413` 的偶发失败（就是上面这个竞态）。

## v0.1.2 的主要变化（性能）

### 明文 HTTP/1.1 快路径

新增 `fastpath`：只用 `httparse` 解析请求头，命中 `GET`/`HEAD` 时自己拼响应，绕过 hyper 的服务层与 body 装箱。任何一边不满足（非明文、非 GET/HEAD、需要代理/升级、插件介入等）就把已读的字节原样交回 hyper，语义与之前完全一致，可以随时回退。

快路径可用 `RIX_FASTPATH=off` 关闭，便于对照排查。

### 静态文件走 sendfile

响应体从「一律装箱的流」改成可识别的枚举 `RixBody`：静态文件响应直接持有描述符与区间，连接层用 `sendfile(2)` 交给内核（单次上限 1 MiB），小文件则一次 `write` 直接出。省掉用户态缓冲区与一次多余的写。

### open_file_cache 重写

`open_file_cache max=N inactive=T` / `open_file_cache_valid T` 现在会真正复用打开的文件描述符与已校验元数据（大小、mtime、ETag）：`valid` 内不再 `open` + `stat`，`max` 满时按 LRU 淘汰，文件变化会重新打开并生成新 ETag。实现见 `crates/rix-server/src/http/file_cache.rs`。

### gzip 后端换成 zlib-rs

`flate2` 启用 `zlib-rs` 后端，调用代码不变。同环境 A/B：gzip 响应从约 17.8k–19.9k 提升到 32.4k–33.6k req/s。

### 其它

- Gitee 流水线的构建目标与产物名对齐 GitHub，四个目标统一走 cargo-zigbuild，产物要求从 glibc 2.34 回到 2.17。
- 新增性能测试报告 `docs/performance-report.md`，含 nginx 对照数据、复现命令和两侧完整配置。

## 性能（同机 nginx 1.24.0 对照）

3 vCPU 共享云主机，`wrk 4.1.0`，keep-alive，每格 5 轮取中位数、两侧逐轮交替：

| 场景 | 并发 | RIX | nginx | RIX / nginx |
|---|---|---|---|---|
| `/health`（`return 200`） | 128 | 90 365 req/s | 32 486 req/s | 2.78× |
| `/index.html`（288 B） | 128 | 80 754 req/s | 31 577 req/s | 2.56× |
| `/assets/app.js`（755 B） | 64 | 82 207 req/s | 35 906 req/s | 2.29× |
| `app.js` + gzip | 128 | 40 705 req/s | 33 833 req/s | 1.20× |
| `big.bin`（1 MiB） | 32 | 8 275 req/s（8.1 GiB/s） | 8 201 req/s（8.0 GiB/s） | 1.01× |

1 MiB 大文件在 v0.1.1 上只有 753 req/s（nginx 的 8%），本版与 nginx 持平。gzip 仍是弱项，只领先 1.2 倍。

已知问题：RIX 饱和后 p99 会稳定落在 20–30 ms（`return 200` 场景也一样），并发 1 时 p99 只有 111 µs。报告里记录了现象、数据与排查方向，尚未定位。

## 安装

**crates.io**

```bash
cargo install xrix
```

**预编译二进制**

| 平台 | 文件 |
|---|---|
| Linux x86_64 | `xrix-x86_64-unknown-linux-gnu.tar.gz` |
| Linux aarch64 | `xrix-aarch64-unknown-linux-gnu.tar.gz` |
| Windows x86_64 | `xrix-x86_64-pc-windows-gnullvm.zip` |
| Windows aarch64 | `xrix-aarch64-pc-windows-gnullvm.zip` |

压缩包里是 `xrix` 可执行文件、`modules/` 动态模块、LICENSE 和 README。Linux 版按 glibc 2.17 编译，老发行版也能跑。

**容器镜像**

```bash
docker pull ghcr.io/kingecg/rix:0.1.3
```

> macOS 暂未提供预编译产物（GitHub 免费额度的 macOS runner 排队太久），请自行 `cargo build --workspace --release`。

## 30 秒试一下

```bash
# 拿你现有的 nginx.conf 校验一遍，不会启动服务
xrix -c /etc/nginx/nginx.conf -t

# 校验通过就跑
xrix -c /etc/nginx/nginx.conf
```

想对比快路径的收益，可以用同一个配置跑两遍：

```bash
RIX_FASTPATH=off xrix -c examples/nginx.conf
```

## 能做什么

- **配置直接兼容**：`main/http/server/location/upstream/stream/map` 上下文、`include` 通配、变量展开、`rewrite`、`return`、`try_files`、`error_page` 都按 nginx 语义实现。不需要把配置翻译成 TOML 或 YAML。
- **协议齐全**：HTTP/1.1、HTTP/2（含明文 h2c，与 HTTP/1.1 同端口共存）、HTTP/3（QUIC）。TLS 1.2/1.3 + SNI + ALPN。
- **HTTPS 不用 certbot**：`autossl 30;` 一行指令完成 ACME HTTP-01 签发与续期。签发前用自签占位证书保证监听可用，成功后热替换证书槽，不重启。
- **反向代理**：连接池、URI 改写、请求/响应头处理、超时、被动健康检查、`proxy_next_upstream` 重试、WebSocket 隧道。
- **负载均衡**：平滑加权轮询、`least_conn`、`ip_hash`、`hash`（含 consistent）、`random`、`backup`、`sticky cookie`。
- **安全**：令牌桶限流、连接数限制、CIDR 访问控制、`auth_basic`（PLAIN/SHA/apr1/bcrypt）、`valid_referers` 防盗链。
- **四层代理**：`stream` TCP/UDP 转发，复用上游组与负载均衡。
- **日志**：自定义 `log_format`、异步批量写入、按大小轮转、`SIGUSR1` reopen。
- **插件**：版本化 C ABI + Rust SDK，动态加载 `.so`，支持 `on_request`/`on_response` 钩子，插件还能**声明并处理自己的配置指令**。
- **运维**：`-t` 配置校验、`SIGHUP` 热重载、优雅退出。

## 已知限制

**这是实验阶段的软件（v0.1.x），不要用它替换生产环境的 nginx。**

- 不支持 `fastcgi`、`uwsgi`、`proxy_cache`、动态 upstream API
- 限流是进程内计数，没有跨 worker 的共享内存 zone
- HTTP/2 的 Extended CONNECT（RFC 8441）未实现，h2 下 WebSocket 握手会失败——把该 server 的 `listen ... http2` 去掉即可回退 HTTP/1.1
- 插件 ABI 是同步调用，插件里不要做阻塞 IO
- 监听地址变更需要重启
- `if` 只支持受限形式，用于防盗链这类常见场景
- 快路径只覆盖明文 HTTP/1.1 的 `GET`/`HEAD`，其余请求仍走 hyper 原路径

## License

MIT
