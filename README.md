# RIX

用 Rust 实现的 nginx 兼容 Web 服务器与反向代理。

RIX 目标是在**配置兼容 nginx** 的前提下，提供静态托管、虚拟主机、HTTP/1.1、HTTP/2、HTTP/3、GZip、反向代理、负载均衡、限流、访问控制、防盗链、WebSocket、TCP/UDP 四层代理、非阻塞日志轮转，以及基于动态库的第三方插件接口。

## 特性

- **配置兼容 nginx**：支持 `main/http/server/location/upstream/stream/map` 上下文、`include` 通配、变量展开、`rewrite`、`return`、`try_files`、`error_page` 等常用指令。
- **多协议**：HTTP/1.1、HTTP/2（h2 / h2c）、HTTP/3（QUIC），TLS 1.2/1.3 + SNI + ALPN。
- **静态资源**：`root`/`alias`、`index`、目录跳转、autoindex、ETag/Last-Modified 条件请求、Range、HEAD。
- **反向代理**：连接池、HTTP/HTTPS 上游、URI 改写、请求/响应头处理、超时、被动健康检查与 `proxy_next_upstream` 重试。
- **负载均衡**：平滑加权轮询、`least_conn`、`ip_hash`、`hash`（含 consistent）、`random`、`backup`。
- **会话粘滞**：`sticky cookie`。
- **安全**：令牌桶限流、连接数限制、CIDR 访问控制、`auth_basic`（PLAIN/SHA/apr1/bcrypt）、`valid_referers` 防盗链。
- **四层代理**：`stream` TCP/UDP 转发，复用上游组与负载均衡。
- **日志**：自定义 `log_format`、异步批量写入、按大小轮转、`SIGUSR1` reopen。
- **插件**：版本化 C ABI + Rust SDK，动态加载 `.so`，支持 `on_request`/`on_response` 钩子。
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
│   └── rix/               # 二进制入口与端到端测试
├── plugins/
│   └── rix-mod-hello/     # 示例动态库插件
├── examples/              # 示例配置、静态站点、证书脚本
├── scripts/               # gen-cert.sh、bench.sh
└── docs/                  # 需求、设计、开发计划
```

## 构建

```bash
cargo build --workspace --release
```

产物在 `target/release/rix`。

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

## 命令行

```text
rix [OPTIONS]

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
- `rix -t` 也会加载插件并执行 `init`，可在上线前发现路径或 ABI 问题：`rix: [emerg] plugin: cannot load module ...: No such file or directory`。
- 升级插件：替换 `.so` 后执行 `rix -s reload`；旧实例在最后一个在途请求结束后释放。

## 测试

```bash
# 全部单元测试 + 端到端测试
cargo test --workspace

# 构建并测试动态插件
cargo build -p rix-mod-hello
cargo test -p rix --test e2e_stream dynamic_module_hooks

# 仅运行协议相关端到端测试
cargo test -p rix --test e2e_tls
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

## 已知限制

- 监听地址变更需要重启；热重载覆盖 server/location/upstream/日志/限流等运行时配置。
- 不支持 `fastcgi`、`uwsgi`、`proxy_cache`、动态 upstream API。
- `if` 仅支持受限形式，用于防盗链等常见场景。
- HTTP/3 请求体在内存中聚合，受 `client_max_body_size` 限制。
- 限流为进程内计数，未实现跨 worker 共享内存 zone。
- 插件 ABI 为同步调用，插件内不应执行阻塞 IO。

## License

MIT
