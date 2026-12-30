# RIX

**你的 nginx.conf，不用改一行，跑在 Rust 上。**

[![CI](https://github.com/kingecg/rix/actions/workflows/ci.yml/badge.svg)](https://github.com/kingecg/rix/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/xrix.svg)](https://crates.io/crates/xrix)
[![docs.rs](https://docs.rs/xrix/badge.svg)](https://docs.rs/xrix)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-1.80%2B-orange.svg)](https://www.rust-lang.org)

HTTP/1.1 · h2 · h2c · HTTP/3 同端口 ｜ 内置 ACME 自动证书 ｜ 插件可扩展配置语法 ｜ MIT

用 Rust 实现的 nginx 兼容 Web 服务器与反向代理。

## 30 秒试一下

四种方式任选：crates.io、预编译二进制、容器镜像、源码编译。

**crates.io**（包名 `xrix`，安装后命令也是 `xrix`）：

```bash
cargo install xrix
```

**预编译二进制**（Linux x86_64 / aarch64，Windows x86_64 / aarch64）：
[Releases](https://github.com/kingecg/rix/releases/latest) · **容器镜像** `ghcr.io/kingecg/rix:latest`

```bash
# 拿你现有的 nginx.conf 校验一遍（不会启动服务）
xrix -c /etc/nginx/nginx.conf -t

# 校验通过就跑起来
xrix -c /etc/nginx/nginx.conf
```

> 项目名是 RIX，可执行文件与 crates.io 包名是 `xrix`（`rix` 在 crates.io 上已被一个
> 2018 年的 Matrix 客户端占用）。

Docker：

```bash
docker run --rm -p 8080:8080 \
  -v "$PWD/nginx.conf:/etc/xrix/nginx.conf:ro" \
  ghcr.io/kingecg/rix:latest -c /etc/xrix/nginx.conf
```

从源码（macOS 目前未提供预编译产物，需自行编译）：

```bash
cargo build --workspace --release
./target/release/xrix -c examples/nginx.conf
```

## 为什么是它

- **零迁移**：`main/http/server/location/upstream/stream/map` 上下文、`include` 通配、变量展开、`rewrite`、`return`、`try_files`、`error_page` 全按 nginx 语义实现。不需要把配置翻译成 TOML 或 YAML。
- **协议不缺课**：`h2c` 走 prior-knowledge 与 HTTP/1.1 同端口共存；HTTP/3 不需要单独构建或打补丁。TLS 1.2/1.3 + SNI + ALPN。
- **HTTPS 不用 certbot**：`autossl 30;` 一行指令完成 ACME（HTTP-01）签发与续期。首次签发前用自签占位证书保证监听可用，签发成功后热替换证书槽，**不重启**。
- **模块不用写 C**：版本化 C ABI + Rust SDK。插件不仅能挂 `on_request`/`on_response` 钩子，还能**声明并处理自己的配置指令**（`myswitch on;` 这类），在启动、`SIGHUP` 重载和 `xrix -t` 时被调用。

## 现在能用吗

**实验阶段（v0.1.x），不要用它替代生产环境的 nginx。**

协议与运维语义已对齐 nginx，测试覆盖静态文件、gzip、Range、条件请求、认证、限流、413、负载均衡、sticky、WebSocket、TCP/UDP 代理、插件、HTTP/2、HTTP/3、热重载、日志轮转。已知限制包括：

- 不支持 `fastcgi`、`uwsgi`、`proxy_cache`、动态 upstream API
- 限流为进程内计数，未实现跨 worker 共享内存 zone
- HTTP/2 Extended CONNECT（RFC 8441）未实现，h2 下 WebSocket 握手会失败——为该 server 去掉 `listen ... http2` 即可回退 HTTP/1.1
- 插件 ABI 为同步调用，插件内不应执行阻塞 IO
- 监听地址变更需要重启

完整清单见 [已知限制](#已知限制)。

## 和同类项目的区别

| | 配置格式 | HTTP/3 | 配置热重载 | 插件扩展配置语法 |
|---|---|---|---|---|
| **RIX** | nginx.conf | ✅ | ✅ | ✅ |
| nginx | nginx.conf | 需打补丁 | ✅ | C 模块 |
| ruxen | nginx.conf | ❌ | ❌ | ❌ |
| bext | TOML | — | — | — |

> 同类项目状态可能变化，请以各自仓库为准，欢迎提 issue 修正本表。

---

## 特性

- **配置兼容 nginx**：支持 `main/http/server/location/upstream/stream/map` 上下文、`include` 通配、变量展开、`rewrite`、`return`、`try_files`、`error_page` 等常用指令。
- **多协议**：HTTP/1.1、HTTP/2（TLS ALPN `h2`，明文 `h2c` 走 prior-knowledge 与 HTTP/1.1 同端口共存）、HTTP/3（QUIC），TLS 1.2/1.3 + SNI + ALPN。
- **静态资源**：`root`/`alias`、`index`、目录跳转、autoindex、ETag/Last-Modified 条件请求、Range、HEAD。
- **反向代理**：连接池、HTTP/HTTPS 上游、URI 改写、请求/响应头处理、超时、被动健康检查与 `proxy_next_upstream` 重试。
- **负载均衡**：平滑加权轮询、`least_conn`、`ip_hash`、`hash`（含 consistent）、`random`、`backup`。
- **会话粘滞**：`sticky cookie`。
- **安全**：令牌桶限流、连接数限制、CIDR 访问控制、`auth_basic`（PLAIN/SHA/apr1/bcrypt）、`valid_referers` 防盗链。
- **四层代理**：`stream` TCP/UDP 转发，复用上游组与负载均衡。
- **日志**：自定义 `log_format`、异步批量写入、按大小轮转、`SIGUSR1` reopen。
- **插件**：版本化 C ABI + Rust SDK，动态加载 `.so`，支持 `on_request`/`on_response` 钩子，以及插件自定义配置指令。
- **运维**：`-t` 配置校验、`SIGHUP` 热重载、优雅退出。

## 项目结构

```
rix/
├── Cargo.toml
├── crates/
│   ├── rix-core/          # 配置解析、模型、变量、工具函数
│   ├── rix-log/           # 非阻塞日志与轮转
│   ├── rix-plugin-api/    # 插件 C ABI 与 Rust SDK
│   ├── rix-server/        # HTTP/1.1、HTTP/2、HTTP/3、代理、stream
│   └── xrix/              # 二进制入口与端到端测试
├── plugins/
│   ├── rix-mod-hello/     # 示例动态库插件
│   └── rix-mod-autossl/   # `autossl` 指令：ACME 自动证书
├── examples/              # 示例配置、静态站点、证书脚本
├── scripts/               # build.sh、gen-cert.sh、bench.sh
└── docs/                  # 需求、设计、开发计划
```

## 构建

```bash
cargo build --workspace --release
./target/release/xrix --version       # xrix 0.1.0 (x86_64-unknown-linux-gnu, release)
./target/release/xrix --build-info    # 目标三元组、OS/架构、profile、插件后缀
```

`crates/xrix/build.rs` 在编译期记录目标平台，并输出插件动态库后缀
（Linux `.so`、macOS `.dylib`、Windows `.dll`）、Windows 的 `ws2_32`
链接参数以及交叉编译提示。

### 多目标平台构建

`scripts/build.sh` 封装了多目标构建、插件打包与示例配置重写：

```bash
./scripts/build.sh                          # 本机目标，debug
./scripts/build.sh --release                # 本机目标，release
./scripts/build.sh --release --all          # 内置目标列表
./scripts/build.sh --release --targets "x86_64-unknown-linux-musl aarch64-unknown-linux-gnu"
./scripts/build.sh --targets x86_64-unknown-linux-musl --no-install
```

内置目标（`--all`）：`x86_64-unknown-linux-gnu`、`x86_64-unknown-linux-musl`、
`aarch64-unknown-linux-gnu`、`x86_64-apple-darwin`、`aarch64-apple-darwin`、
`x86_64-pc-windows-gnu`。

产物布局（示例配置中的 `load_module` 已重写为对应平台的 `../modules/...`）：

```
dist/<target>/
├── xrix                # Windows 为 xrix.exe
├── modules/            # librix_mod_hello.so|dylib（Windows: rix_mod_hello.dll）
│                       # librix_mod_autossl.so|dylib
└── examples/           # 可直接运行的示例配置
```

直接运行打包结果：

```bash
cd dist/x86_64-unknown-linux-gnu
./xrix -c examples/nginx.conf
```

交叉编译需要对应平台的链接器：musl 用 `musl-gcc`，macOS 用 osxcross 或 macOS
主机，Windows GNU 用 mingw-w64。缺少工具链时只跳过该目标并在结尾汇总失败目标；
脚本默认通过 `rustup target add` 安装缺失的 Rust 标准库（`--no-install` 关闭）。

运行时平台差异：Unix 使用 `SIGHUP`/`SIGUSR1`/`SIGQUIT`/`SIGTERM` 管理进程；
Windows 仅响应 `Ctrl-C`，`-s reload|reopen` 不可用（需重启进程）。

## 快速开始

### 静态站点

```bash
cargo run --release -- -c examples/nginx.conf
curl -i http://127.0.0.1:8080/
curl -i http://127.0.0.1:8080/health
curl -i http://127.0.0.1:8080/private/            # 401
curl -i -u admin:secret http://127.0.0.1:8080/private/
curl -i http://127.0.0.1:8080/nope                # 自定义 404
curl -i -H 'Accept-Encoding: gzip' http://127.0.0.1:8080/assets/app.js
curl -i -H 'Range: bytes=0-9' http://127.0.0.1:8080/assets/app.js
```

`examples/nginx.conf` 同时监听：

- `:8080`：静态站点、认证、防盗链、自定义错误页
- `:8081`：反向代理与负载均衡（需要本地后端，见下文）
- `:8083`：rewrite/redirect 示例

### 启动测试后端

```bash
python3 - <<'PY'
# 简单 HTTP echo 后端，可分别用 9101/9102 启动两次
import http.server, sys
port, name = int(sys.argv[1]), sys.argv[2]
class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def do_GET(self):
        body = f"backend={name} path={self.path}\n".encode()
        self.send_response(200)
        self.send_header("Content-Length", str(len(body)))
        self.send_header("X-Backend", name)
        self.end_headers()
        self.wfile.write(body)
http.server.ThreadingHTTPServer(("127.0.0.1", port), H).serve_forever()
PY
```

分别启动 `9101 app1` 与 `9102 app2` 后：

```bash
curl -i http://127.0.0.1:8081/api
curl -i http://127.0.0.1:8083/old/a   # 301 -> /new/a
```

### HTTPS / HTTP/2 / HTTP/3

```bash
./scripts/gen-cert.sh
cargo run --release -- -c examples/https.conf
curl -k --http2 -I https://localhost:8443/
curl -k --http3 -I https://localhost:8443/   # 需要支持 HTTP/3 的 curl
```

`ssl_protocols` 可写在 `http`（作为各 server 的默认值）或 `server`（覆盖 http 值）：

```nginx
http {
    ssl_protocols TLSv1.2 TLSv1.3;    # 默认值，不写时就是这两个
    server {
        listen 443 ssl;
        ssl_protocols TLSv1.3;         # 该 server 只允许 TLS 1.3
        ssl_certificate certs/server.crt;
        ssl_certificate_key certs/server.key;
    }
}
```

注意：`TLSv1`/`TLSv1.1` 按 nginx 语法接受但会被忽略（rustls 不支持）；同一监听端口上的多个 server 共用 default server 的协议版本；含 `quic` 监听时必须保留 `TLSv1.3`。

### 四层代理

```bash
cargo run --release -- -c examples/stream.conf
# TCP :9300 -> upstream tcp_pool
# UDP :9303 -> 9304
```

### 动态插件

```bash
cargo build -p rix-mod-hello
cargo run --release -- -c examples/plugin.conf
curl -i http://127.0.0.1:8090/hello
curl -i 'http://127.0.0.1:8090/hello?name=RIX'
```

### 自动证书（autossl）

```bash
cargo build -p rix-mod-autossl
cargo run --release -- -c examples/autossl.conf
# 首次签发前使用自签占位证书，签发成功后热替换
openssl s_client -connect 127.0.0.1:9443 -servername example.com </dev/null
```

## 命令行

```text
xrix [OPTIONS]

Options:
  -c, --config <FILE>       配置文件路径，默认 conf/nginx.conf
  -p, --prefix <DIR>        配置前缀目录，默认配置文件所在目录
  -g, --global <TEXT>       附加全局配置指令
  -t, --test                校验配置并退出
  -s, --signal <SIGNAL>     发送信号：reload | reopen | quit | stop
      --worker-processes <N> 覆盖 worker_processes
      --check-files         检查证书、htpasswd 等文件可读性
  -v, --version             输出版本
  -h, --help                帮助
```

信号对应：

| 参数 | 信号 | 行为 |
| --- | --- | --- |
| `reload` | `SIGHUP` | 热重载配置 |
| `reopen` | `SIGUSR1` | 重新打开日志文件 |
| `quit` | `SIGQUIT` | 优雅退出 |
| `stop` | `SIGTERM` | 快速停止 |

## 配置示例

```nginx
worker_processes auto;
error_log logs/error.log warn;
pid logs/rix.pid;

events {
    worker_connections 4096;
}

http {
    log_format main '$remote_addr - [$time_local] "$request" $status $body_bytes_sent';
    access_log logs/access.log main;

    gzip on;
    gzip_types text/plain text/css application/javascript;
    gzip_min_length 256;

    upstream app_cluster {
        server 127.0.0.1:9101 weight=2 max_fails=3 fail_timeout=10s;
        server 127.0.0.1:9102;
        server 127.0.0.1:9103 backup;
        least_conn;
        keepalive 32;
        sticky cookie rix_sid path=/ httponly;
    }

    server {
        listen 8080;
        server_name localhost;
        root html;

        location / {
            try_files $uri $uri/ =404;
        }

        location /api/ {
            proxy_pass http://app_cluster/;
            proxy_set_header Host $host;
            proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
        }

        # proxy_pass 支持变量：每个请求展开后再决定目标与 URI
        location /dynamic/ {
            proxy_pass http://127.0.0.1:9101$request_uri;
            # 也可配合 map 使用完整 URL：proxy_pass $backend;
            # 展开后命中 upstream 组名则负载均衡，否则按系统 DNS 解析
        }

        location /private/ {
            auth_basic "restricted";
            auth_basic_user_file conf/htpasswd;
        }

        error_page 404 /404.html;
    }
}
```

完整示例见 `examples/` 目录。

## 插件开发

RIX 插件是动态库，通过 C ABI 与宿主交互。Rust 侧使用 `rix-plugin-api`：

```rust
use rix_plugin_api::{Action, PluginCtx, RixModule};

struct MyModule;

impl RixModule for MyModule {
    fn init(&mut self, params: &[String]) -> Result<(), String> {
        Ok(())
    }

    fn on_request(&self, ctx: &mut PluginCtx<'_>) -> Action {
        ctx.set_header("x-my-module", "1");
        if ctx.uri() == "/ping" {
            ctx.respond(200, "text/plain", "pong\n");
            return Action::Done;
        }
        Action::Continue
    }
}

rix_plugin_api::rix_export_plugin! {
    name = "my_module",
    version = "0.1.0",
    module = MyModule,
}
```

`Cargo.toml` 需要：

```toml
[lib]
crate-type = ["cdylib"]

[dependencies]
rix-plugin-api = { path = "../crates/rix-plugin-api" }
```

在 nginx 配置中加载：

```nginx
load_module /path/to/libmy_module.so;

http {
    rix_module my_module key=value;
    ...
}
```

### 插件部署

RIX 不扫描任何默认插件目录，遵循 nginx 语义：**每个动态库都必须用 `load_module` 显式声明**。

路径解析规则：

| 写法 | 解析方式 |
| --- | --- |
| 绝对路径 `/opt/rix/modules/libfoo.so` | 原样使用 |
| 相对路径 `modules/libfoo.so` | 相对 **prefix**（`-p` 参数，默认为配置文件所在目录） |

推荐部署布局：

```
/usr/local/rix/
├── conf/nginx.conf
├── logs/
└── modules/
    ├── libmy_module.so
    └── libother.so
```

```nginx
# conf/nginx.conf
load_module modules/libmy_module.so;
load_module modules/libother.so;

http {
    rix_module my_module key=value;
}
```

注意事项：

- 多个插件写多条 `load_module`；`rix_module` 只传参数，不负责加载库。
- `rix_module <name>` 中的 `name` 必须等于 `.so` 内 `rix_plugin_entry()` 返回的 `name`，否则只会打印 `has no matching load_module` 告警且插件不生效。
- 一个 `.so` 只初始化一个实例（同名 `rix_module` 仅取第一条）。
- 启动和 `SIGHUP` 热重载都会 `dlopen`；文件缺失、ABI 版本不符、`init` 返回非 0 都会导致**启动失败**，不会静默跳过。
- `xrix -t` 也会加载插件并执行 `init`，可在上线前发现路径或 ABI 问题：`xrix: [emerg] plugin: cannot load module ...: No such file or directory`。
- 升级插件：替换 `.so` 后执行 `xrix -s reload`；旧实例在最后一个在途请求结束后释放。

### 插件自定义配置指令

插件可以声明并处理 nginx 配置中的新指令，宿主会在启动、`SIGHUP` 重载和 `xrix -t` 时调用它们。扩展通过两个**可选导出符号**实现（`rix_plugin_directives` / `rix_plugin_config`），现有的 v1 插件无需任何修改。

```rust
use rix_plugin_api::{ConfigAction, ConfigCtx, RixModule};

struct MyModule;

impl RixModule for MyModule {
    fn directives(&self) -> &'static [&'static str] {
        &["myswitch"]              // 声明本模块处理的指令
    }

    fn on_config(&self, name: &str, args: &[String], cfg: &mut ConfigCtx<'_>) -> ConfigAction {
        if name != "myswitch" {
            return ConfigAction::Continue;
        }
        if args.len() != 1 {
            return ConfigAction::Error("myswitch expects one argument".into());
        }
        if !cfg.server_has_ssl() {
            cfg.log(rix_plugin_api::LOG_NOTICE, "myswitch ignored: no ssl listener");
            return ConfigAction::Done;
        }
        cfg.log(rix_plugin_api::LOG_NOTICE, &format!("server={}", cfg.server_name()));
        ConfigAction::Done
    }
}

rix_plugin_api::rix_export_plugin! {
    name = "my_module",
    version = "0.1.0",
    module = MyModule,
}
```

```nginx
load_module modules/libmy_module.so;

server {
    listen 443 ssl;
    server_name example.com;
    myswitch on;                 # 插件指令，服务端配置期处理
}
```

`ConfigCtx` 提供 `server_name()`、`server_has_ssl()`、`acme_enable(days)` 与日志；指令参数在 `xrix -t` 时同样会被校验，配置错误会阻止启动。

## 自动证书（autossl）

内置 `rix-mod-autossl` 模块通过 ACME（HTTP-01）自动申请并续期 TLS 证书：

```nginx
load_module modules/librix_mod_autossl.so;

server {
    listen 443 ssl http2;
    listen 443 quic;
    server_name example.com;

    autossl 30;        # 每 30 天续期一次（单位：天）
    root html;
}
```

行为说明：

- 只有该 server 存在 `ssl`/`quic` 监听时指令才生效，否则忽略并记录 notice。
- 不需要 `ssl_certificate`：宿主接管证书。首次签发前使用自签占位证书保证监听可用，签发成功后通过证书槽热替换，无需重启。
- 证书与 ACME 账户保存在 `<prefix>/acme/<server-id>/`（`cert.pem`、`key.pem`、`account.json`）。
- 启动时若已存在证书且未超过续期周期则直接复用；否则异步签发，失败每 5 分钟重试。
- 域名取自 `server_name`，必须是精确域名（不支持通配）。
- 可选环境变量：`RIX_ACME_EMAIL`（账户联系邮箱）、`RIX_ACME_DIRECTORY`（默认 Let's Encrypt 生产目录，测试可用 Pebble/staging）。
- `xrix -t` 只校验指令参数，不发起网络请求；修改 `autossl` 周期后需要重启（reload 不重建监听）。

### 挑战端口（重要）

`autossl` 不会自己开监听：`/.well-known/acme-challenge/<token>` 由本进程**所有明文 HTTP 监听**应答（在 vhost 匹配之前拦截），因此与 `autossl` 所在 server 的端口无关。

但 CA 执行 HTTP-01 验证时**固定访问 80 端口**，所以必须让 80 端口能到达本进程：

```nginx
# 任意一个明文 server 即可，不必是配置了 autossl 的那个
server {
    listen 80;
    server_name example.com;
    location / { return 200 "ok\n"; }
}
```

- 端口 80 需要 root 或 `CAP_NET_BIND_SERVICE`；绑定失败只告警并跳过该监听，不会中断启动。
- 80 被其他服务占用时，可用防火墙/前置代理把外部 80 转发到 xrix 的明文端口。
- 没有可达的 80 端口时，签发会失败并每 5 分钟重试，期间一直使用自签占位证书；启动日志会给出告警。

示例见 [examples/autossl.conf](examples/autossl.conf)。

## 调试反向代理

把 `error_log` 级别调到 `debug` 即可打开代理路径的详细日志（默认 `info` 下不产生任何格式化开销）：

```nginx
error_log logs/error.log debug;
```

每个请求会依次输出：

| 日志行 | 内容 |
| --- | --- |
| `proxy: start` | 方法、原始 URI、`proxy_pass` 目标、upstream 组名、是否变量目标、是否 upgrade、`proxy_set_header` 数量 |
| `proxy: dynamic target` | 变量展开后的 URL、是否命中 upstream 组、DNS 解析出的地址列表 |
| `proxy: attempt N/M` | 选中的节点地址、节点序号、sticky 是否命中、最终请求的 path |
| `proxy: upstream request` | 发给后端的完整请求行与**全部请求头**（排查 `Upgrade`/`Connection`/`Host` 是否如预期） |
| `proxy: upstream ... responded` | 后端状态码与耗时 |
| `proxy: retrying ...` / `... failed ... will_retry=` | 重试原因与是否会换节点重试 |
| `proxy: 101 ... starting client <-> upstream tunnel` | WebSocket 隧道建立 |
| `proxy: tunnel ... closed` | 隧道关闭方向与双向字节数；`upgrade failed` 表示客户端/后端一侧的 upgrade 句柄失败 |

示例：

```
[debug] proxy: start GET /ws -> http://127.0.0.1:9101 upstream=- dynamic=false upgrade=true set_headers=3
[debug] proxy: upstream request GET http://127.0.0.1:9101/ws headers=[upgrade: websocket, connection: upgrade, sec-websocket-key: ..., host: 127.0.0.1, ...]
[debug] proxy: upstream 127.0.0.1:9101 responded status=101 elapsed=0.002s upgrade=true
[debug] proxy: 101 from 127.0.0.1:9101, starting client <-> upstream tunnel
```

排查 WebSocket 时重点看 `upstream request` 一行里 `upgrade`、`connection`、`sec-websocket-key` 是否都存在，以及后端返回的状态码。

## 测试

```bash
# 全部单元测试 + 端到端测试
cargo test --workspace

# 构建并测试动态插件
cargo build -p rix-mod-hello
cargo test -p xrix --test e2e_stream dynamic_module_hooks

# 仅运行协议相关端到端测试
cargo test -p xrix --test e2e_tls
```

测试覆盖：静态文件、gzip、Range、条件请求、自定义错误页、认证、限流、413、负载均衡、sticky、WebSocket、TCP/UDP 代理、插件、HTTP/2、HTTP/3、热重载、日志轮转与 reopen。

## 性能对比

```bash
# 启动 RIX 后，对静态文件压测
./scripts/bench.sh http://127.0.0.1:8080/assets/app.js 5 32
```

脚本优先使用 `wrk`；未安装时回退到 Python asyncio 客户端。可将 URL 指向同机 nginx 做基线对比。

## 文档

- [需求规格](docs/require.md)
- [架构设计](docs/design.md)（含第三方库选型）
- [开发计划](docs/plan.md)
- [配置语法与指令参考](docs/configuration.md)
- [性能测试报告](docs/performance-report.md)

## 已知限制

- 监听地址变更需要重启；热重载覆盖 server/location/upstream/日志/限流等运行时配置。
- 不支持 `fastcgi`、`uwsgi`、`proxy_cache`、动态 upstream API。
- `if` 仅支持受限形式，用于防盗链等常见场景；块内允许 `return`/`rewrite`/`add_header`/`set`，location 内还允许 `proxy_pass`（命中时覆盖代理目标，不能带 URI 部分）。
- HTTP/3 请求体在内存中聚合，受 `client_max_body_size` 限制；即使该项配置为 0（不限），内存缓冲仍以 1 MiB 为上限（h1/h2 走流式转发，不受此限）。
- 限流为进程内计数，未实现跨 worker 共享内存 zone。
- 插件 ABI 为同步调用，插件内不应执行阻塞 IO。
- WebSocket 支持 HTTP/1.1 的 `ws://`/`wss://`（含 URI 改写、变量与 upstream 目标）；HTTP/2 的 Extended CONNECT（RFC 8441）未实现，客户端协商到 h2 时 WebSocket 握手会失败，可为该 server 去掉 `listen ... http2` 让其回退 HTTP/1.1。

## License

MIT
