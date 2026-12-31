RIX 的第二个版本。功能与 v0.1.0 完全相同，只做了一件事：把包名和可执行文件统一成 `xrix`。

## 为什么改名

`rix` 这个名字在 crates.io 上被一个 2018 年的 Matrix 客户端占用了（0.3.0，七千多次下载），没法沿用。

改的只有两处：crates.io 包名、可执行文件名。仓库名、品牌名 RIX、插件模块名（`rix_mod_*`）、配置指令（`rix_module`）全部不变——你现有的 nginx.conf 一行都不用动。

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
docker pull ghcr.io/kingecg/rix:0.1.1
```

> macOS 暂未提供预编译产物（GitHub 免费额度的 macOS runner 排队太久），请自行 `cargo build --workspace --release`。

## 30 秒试一下

```bash
# 拿你现有的 nginx.conf 校验一遍，不会启动服务
xrix -c /etc/nginx/nginx.conf -t

# 校验通过就跑
xrix -c /etc/nginx/nginx.conf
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

## 性能

`docs/performance-report.md` 里有本机压测数据。但**这些数字不能和 nginx 比**——那份报告是在没装 nginx 的机器上跑的，没有同机基线，而且瓶颈在压测客户端而不是服务端（服务端只用到约 0.57 个核）。想要可信的对比，得在同一台机器上跑 wrk + nginx 做对照。

## License

MIT
