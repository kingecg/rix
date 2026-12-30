# RIX 开发计划

> 目标：按里程碑交付一个可运行、可验证、配置兼容 nginx 的服务器实现。每个里程碑都包含"交付物 + 验收方式"，未通过验收不进入下一里程碑。
> 关联：[需求规格](require.md)、[架构设计](design.md)

## 0. 里程碑总览

| 阶段 | 内容 | 状态 |
| --- | --- | --- |
| M0 | 工程脚手架与依赖基线 | 完成 |
| M1 | 配置子系统（解析 / 模型 / 校验 / 变量） | 完成 |
| M2 | 日志子系统（异步 + 轮转） | 完成 |
| M3 | HTTP 运行时与静态站点（HTTP/1.1） | 完成 |
| M4 | 反向代理与负载均衡（含 WebSocket、粘滞） | 完成 |
| M5 | 安全与流量管控（限流 / 访问控制 / 防盗链 / Basic Auth） | 完成 |
| M6 | TLS / HTTP2 / HTTP3 | 完成 |
| M7 | 四层代理（TCP / UDP） | 完成 |
| M8 | 插件体系与示例模块 | 完成 |
| M9 | 测试、性能对比、文档与发布 | 完成（nginx 基线对比需本机安装 nginx） |

## M0 工程脚手架

- [x] 创建 cargo workspace：`rix-core`、`rix-log`、`rix-plugin-api`、`rix-server`、`rix`（bin）
- [x] 统一依赖版本与 feature（tokio full、hyper http1/http2、rustls、h3/quinn）
- [x] `#![forbid(unsafe_code)]`（`rix-plugin-api` 与 `rix-server::plugin` 局部豁免）
- [x] 平台构建脚本：`crates/rix/build.rs` 记录目标三元组、插件动态库后缀、Windows 链接参数；`scripts/build.sh` 支持多目标构建与 `dist/<target>/` 打包
- [x] `cargo build --workspace` 全绿

**验收**：`cargo build --workspace` 成功且无警告；`cargo clippy --workspace --all-targets` 无告警；`./scripts/build.sh --release` 生成可直接运行的 `dist/<target>/`。

## M1 配置子系统（rix-core）

- [x] 词法：`;`、`{}`、`#` 注释、单/双引号、`\` 转义、`$var`、`${var}`
- [x] 语法：指令树 + 文件/行号定位；`include` 通配与相对前缀；循环 include 检测
- [x] 模型：main/http/server/location/upstream/stream/map 全量指令解释
- [x] 校验：未知指令警告、非法值报错、`-t` 输出汇总
- [x] 继承：`ScopeConf::merged`（Option/标量/数组语义对齐 nginx）
- [x] 变量：`VarSource` + `expand()`；`log_format` 编译为段序列
- [x] 工具：`rewrite` 正则替换（`$1..$9`）、cookie 解析与改写、路径规范化与越权防护、ETag/Range/HTTP 日期
- [x] 单元测试：词法/语法/继承/变量/替换/路径（32 个）

**验收**：`cargo test -p rix-core` 全绿；`xrix -t -c examples/nginx.conf` 输出 `configuration file ... test is successful`。

## M2 日志子系统（rix-log）

- [x] `LogFormat` 编译与渲染
- [x] `AccessSink`：独立写线程 + 有界队列 + 批量 flush + 丢弃计数
- [x] 轮转：`SIGUSR1` reopen；按大小轮转与 `rotate_keep`
- [x] 错误日志分级与目标
- [x] 测试：并发写入不丢行、轮转后写入新文件（4 个单测 + `e2e_ops` 端到端验证）

**验收**：`cargo test -p rix-log` 全绿；`crates/xrix/tests/e2e_ops.rs` 覆盖 reload、reopen 与按大小轮转。

## M3 HTTP 运行时与静态站点

- [x] CLI：`run` / `-t` / `-s reload|reopen|quit|stop`、`-p`、`-c`、`-g`
- [x] 监听：TCP（`SO_REUSEPORT`）、端口分组、`default_server`
- [x] 路由：`server_name` 精确/通配/正则；location 全优先级与嵌套
- [x] vhost + 请求上下文 + 变量实现
- [x] 静态：root/alias/index/301/autoindex/条件请求/Range/HEAD
- [x] 响应：add_header、expires、error_page（含 `=code`）、return、try_files
- [x] GZip：类型、最小长度、级别、Vary、流式
- [x] 访问日志接线（含 `$request_time` 等）
- [x] 信号：`SIGHUP` 重载（ArcSwap）、`SIGQUIT`/`SIGTERM` 优雅退出、`SIGUSR1` reopen
- [x] 集成测试：多站点、静态、目录、304、Range、404、gzip

**验收**：`crates/rix/tests/e2e_http.rs` 通过；`examples/nginx.conf` 手工 curl 验证通过。

## M4 反向代理与负载均衡

- [x] 上游组模型：`weight`/`backup`/`down`/`max_fails`/`fail_timeout`
- [x] 算法：平滑 WRR、least_conn、ip_hash、hash（含 consistent）、random
- [x] 连接池与自定义 connector（TCP/TLS）
- [x] `proxy_pass` URI 规则、`proxy_set_header`/`hide_header`、超时
- [x] 被动健康检查与 `proxy_next_upstream` 重试
- [x] 粘滞：`sticky cookie`
- [x] WebSocket 隧道
- [x] `$upstream_addr`/`$upstream_status`/`$upstream_response_time`
- [x] 集成测试：负载分布、粘滞、WebSocket 回显

**验收**：`crates/rix/tests/e2e_proxy.rs` 通过。

## M5 安全与流量管控

- [x] `limit_req_zone`/`limit_req`（burst、nodelay、惰性回收）
- [x] `limit_conn_zone`/`limit_conn`（RAII 释放）
- [x] `allow`/`deny`（CIDR，首个命中短路）
- [x] `auth_basic`（`{PLAIN}`/`{SHA}`/apr1/bcrypt，常量时间比较）
- [x] `valid_referers` 与受限 `if`
- [x] `client_max_body_size`（长度早判 + 流式兜底）
- [x] 隐藏文件拒绝、`server_tokens`
- [x] 测试：限流 503、403/401、413

**验收**：`crates/rix/tests/e2e_http.rs::auth_basic_deny_and_rate_limit` 与 `client_max_body_size_returns_413` 通过。

## M6 TLS / HTTP2 / HTTP3

- [x] 证书加载、SNI 多证书、TLS1.2/1.3、ALPN
- [x] h2：`http2` 监听参数、并发流限制
- [x] h3：`listen ... quic`、`h3` ALPN、与 h2 共存
- [x] 测试：h2（hyper 客户端 + ALPN 断言）、h3（quinn + h3 客户端）

**验收**：`crates/rix/tests/e2e_tls.rs` 通过；`curl -k --http2 https://localhost:8443/` 返回 `HTTP/2 200`。

## M7 四层代理

- [x] `stream` 解析与 TCP 转发（`proxy_timeout`）
- [x] UDP 会话表与回收
- [x] 上游组复用与负载均衡
- [x] 四层访问日志（`$protocol`/`$bytes_sent`/`$bytes_received`/`$session_time`）
- [x] 测试：TCP echo、UDP echo

**验收**：`crates/rix/tests/e2e_stream.rs::stream_tcp_and_udp_proxying` 通过。

## M8 插件体系

- [x] `rix-plugin-api`：C ABI、Rust SDK、`rix_export_plugin!` 宏
- [x] 宿主：`dlopen`、ABI 校验、参数传递、`catch_unwind`、`on_request`/`on_response`
- [x] `load_module` / `rix_module` 配置
- [x] 示例插件 `rix-mod-hello`：改请求头、读变量、短路响应、追加响应头
- [x] 插件自定义配置指令：`rix_plugin_directives` / `rix_plugin_config` 可选导出 + 配置期宿主表
- [x] `rix-mod-autossl`：`autossl <days>` 指令、ACME 自动签发/续期、自签占位证书、证书热替换
- [x] 测试：加载、生效、`-t` 校验插件指令、autossl 占位证书与无 ssl 忽略

**验收**：`crates/rix/tests/e2e_stream.rs::dynamic_module_hooks`、`crates/rix/tests/e2e_autossl.rs` 通过；`cargo build -p rix-mod-hello -p rix-mod-autossl` 产出动态库。

## M9 测试、性能与文档

- [x] 单元测试（配置 32、日志 4、插件 ABI 1、服务端路由/LB/安全 14）
- [x] 端到端测试套件（静态/安全/重写/代理/负载/粘滞/WebSocket/流/插件/TLS/HTTP2/HTTP3）
- [x] 压测脚本 `scripts/bench.sh`（优先 wrk，缺失时回退 python asyncio 客户端）
- [x] 文档：需求规格、架构设计、开发计划（本文件）
- [x] 示例配置：静态站点、反向代理、HTTPS/HTTP2/HTTP3、stream、插件
- [ ] 与 nginx 的同机基线对比（需在安装 nginx 的机器上执行 `scripts/bench.sh`）

**验收**：`cargo test --workspace` 全绿；`scripts/bench.sh` 可在任意目标上输出 RPS。

## 实现状态与已知限制

- 当前测试规模：`cargo test --workspace` 共 74 个测试通过（含 17 个端到端测试）。
- `h3` 仍为 0.0.x，HTTP/3 请求体在 handler 前一次性聚合，受 `client_max_body_size` 约束。
- `error_page 404 /404.html` 保留原状态码；`error_page 404 =200 /404.html` 才改写状态。
- `gzip` 仅在响应状态 200、未自带 `Content-Encoding` 且长度达到 `gzip_min_length` 时启用；启用后移除 `Content-Length` 改为流式输出。
- `try_files` 命中目录且无 index 时返回目录语义（301 / autoindex / 403），与 nginx 一致。
- 插件 `rix_module` 参数按空白切分，含空格的参数值需由模块自行约定（示例使用单值）。
- 插件无默认目录，必须用 `load_module` 显式声明（相对路径基于 prefix）；一个 `.so` 只支持一个实例。
- `xrix -t` 会加载插件并执行 `init`，`init` 不应依赖监听端口等运行期资源。
- 插件自定义指令目前只在 `server` 上下文生效；`xrix -t` 会调用 `on_config` 校验参数。
- `autossl` 仅支持 HTTP-01 与精确 `server_name`；挑战由任意明文 HTTP 监听应答，但 CA 固定验证 80 端口，需配置 `listen 80` 或转发 80；签发失败期间使用自签占位证书。
- `autossl` 续期周期按证书文件 mtime 计算，不解析证书 `notAfter`；修改周期需重启（reload 不重建监听）。
- 配置文件中的未知指令按 nginx 习惯告警并忽略，出现在 `-t` 输出中。
- 未实现：`proxy_cache`、`ssl_session_tickets` 调优、动态 upstream API、共享内存 zone 跨 worker 精确计数（限流为进程内）。
