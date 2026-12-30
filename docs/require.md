# RIX 需求规格说明书

| 项目 | 内容 |
| --- | --- |
| 产品名称 | RIX（Rust Implementation of nginx-compatible server） |
| 文档版本 | v1.0 |
| 目标 | 使用 Rust 实现一个兼容 nginx 配置文件与核心行为的反向代理 / Web 服务器，可直接复用存量 nginx 站点配置 |
| 关联文档 | [设计文档](design.md)、[开发计划](plan.md)、[README](../README.md) |

## 1. 背景与目标

### 1.1 背景

大量在线业务的网关层由 nginx 承载，配置文件（`nginx.conf`、`conf.d/*.conf`、`sites-enabled/*`）是运维资产的核心载体。迁移到其他网关通常意味着重写配置、改变运维习惯，成本高且风险大。

RIX 的目标是提供一个 **配置层面兼容 nginx** 的服务器实现：

- 运维人员继续使用 nginx 的指令、块结构、日志格式、变量语法；
- 业务侧获得 Rust 带来的内存安全、低尾部延迟与单二进制交付；
- 通过动态库模块机制，使自有网关逻辑可以插件化扩展，而不需要 fork 主程序。

### 1.2 产品目标（Goals）

| 编号 | 目标 |
| --- | --- |
| G1 | 直接加载并运行 nginx 风格的 site 配置，无需转换工具 |
| G2 | 覆盖 nginx 在 Web 服务、反向代理、负载均衡、安全管控、四层代理上的常用能力 |
| G3 | HTTP/1.1、HTTP/2、HTTP/3 三协议共存，可对同一端口按 ALPN 自动协商 |
| G4 | 单进程多线程模型，性能不低于同机 nginx（7.0 版本基准） |
| G5 | 功能模块化，第三方模块以动态库（`.so`）形式热部署 |
| G6 | 日志在高并发下不成为请求路径上的阻塞点，支持快速轮转 |

### 1.3 非目标（Non-Goals）

以下内容本期明确不实现，但架构上保留扩展点：

- NGINX Plus 商业特性（`sticky` 之外的会话保持策略、API、健康检查面板）；
- 动态 DNS 解析的高级策略（`resolver` + SRV、EDNS）；
- `rewrite` 之外的 `if` 指令完整语义（仅支持受限形式，见 3.4）；
- HTTP/3 的 0-RTT 恢复、连接迁移调优；
- 邮件代理（mail module）、RTMP、njs / Lua 脚本嵌入。

## 2. 用户与使用场景

| 角色 | 场景 |
| --- | --- |
| 运维工程师 | 将现有 nginx 站点配置复制到 RIX，仅调整少量不支持的指令，验证后灰度切换 |
| 后端开发 | 使用 RIX 作为本地开发网关，热重载配置，查看与 nginx 一致的访问日志 |
| 平台研发 | 编写 `.so` 插件实现鉴权、灰度、特殊响应处理，并通过配置声明加载 |
| SRE | 通过信号完成配置重载、日志轮转；观测限流命中与上游健康状态 |

## 3. 功能需求

需求分级：**M**（Must，本期必须）、**S**（Should，本期应实现）、**C**（Could，本期可实现则实现）。

### 3.1 配置解析与兼容（对应 G1）

| 编号 | 级别 | 需求 |
| --- | --- | --- |
| FR-CFG-01 | M | 支持 nginx 配置语法：指令以 `;` 结束、块以 `{}` 组织、`#` 注释、单/双引号字符串、`\` 转义 |
| FR-CFG-02 | M | 支持 `include` 指令，支持相对路径（相对配置前缀）与通配符（`conf.d/*.conf`） |
| FR-CFG-03 | M | 支持主配置上下文 `main`、`http`、`server`、`location`、`upstream`、`stream`、`map` |
| FR-CFG-04 | M | 支持变量语法 `$name`、`${name}`，变量可用于日志格式、`proxy_set_header`、`add_header`、`rewrite`、限流 key 等 |
| FR-CFG-05 | M | 指令继承遵循 nginx 语义：子上下文未声明时继承父上下文；数组类指令在声明层整体覆盖父层 |
| FR-CFG-06 | M | `xrix -t` 校验配置：语法错误必须报文件名与行号；未知/未实现指令给出警告清单，不阻断启动 |
| FR-CFG-07 | S | 支持 `-p prefix`、`-c file` 指定前缀与主配置路径；`-s reload|reopen|stop|quit` 控制运行中实例 |
| FR-CFG-08 | S | 收到 `SIGHUP` 重载配置；`SIGUSR1` 重开日志文件（配合 logrotate）；`SIGQUIT` 优雅退出 |
| FR-CFG-09 | C | 支持 `map` 指令（`$http_upgrade → $connection_upgrade` 场景） |

### 3.2 Web 服务器能力（对应 G2）

| 编号 | 级别 | 需求 |
| --- | --- | --- |
| FR-WEB-01 | M | 静态资源托管：`root`、`alias`、`index`、目录重定向（`/dir` → `/dir/`）、隐藏文件拒绝 |
| FR-WEB-02 | M | 正确处理 `Content-Type`（按扩展名 + `default_type`）、`Last-Modified`、`ETag`、`If-None-Match`、`If-Modified-Since` → 304 |
| FR-WEB-03 | M | 支持单区间 `Range` 请求（`206`、`Content-Range`、`416`）；支持 `HEAD` |
| FR-WEB-04 | M | 虚拟主机：`server_name` 精确匹配、通配符（`*.a.com`、`www.*`）、正则（`~^...$`）、`default_server` 兜底 |
| FR-WEB-05 | M | `location` 匹配遵循 nginx 优先级：`=` 精确 > `^~` 前缀终止正则 > `~`/`~*` 正则（按声明顺序） > 最长普通前缀；支持嵌套 location |
| FR-WEB-06 | M | 响应头改写：`add_header`（含 `always`）、`expires`；请求/响应头均可通过代理指令增删改 |
| FR-WEB-07 | M | Cookie 改写：可在响应中增删改 `Set-Cookie`，支持域/路径改写与 `Secure`/`HttpOnly`/`SameSite` 标记注入 |
| FR-WEB-08 | M | `error_page`：状态码映射到本地文件或内部跳转（`=` 改写响应码、`internal` 限制外部直访） |
| FR-WEB-09 | M | GZip 压缩：`gzip`、`gzip_types`、`gzip_min_length`、`gzip_comp_level`、`gzip_vary`、`gzip_proxied`，流式压缩不缓存整包 |
| FR-WEB-10 | M | `try_files` 文件探测与回退（`$uri`、`$uri/`、`=404`、内部跳转） |
| FR-WEB-11 | S | `return` 指令：`return 302 https://...`、`return 200 "text"`、`return 444` |
| FR-WEB-12 | S | `autoindex on` 目录列表 |
| FR-WEB-13 | C | 预压缩文件（`.gz`）优先返回，需显式开启 |

### 3.3 反向代理与负载均衡（对应 G2）

| 编号 | 级别 | 需求 |
| --- | --- | --- |
| FR-PRX-01 | M | `proxy_pass` 支持 `http://`、`https://`、`unix:`；URI 重写规则与 nginx 一致（带 URI 时替换 location 前缀，不带 URI 时透传原始 URI） |
| FR-PRX-02 | M | 请求头改写：`proxy_set_header`、`proxy_hide_header`、`proxy_pass_request_headers`；默认注入 `Host`、`X-Real-IP`、`X-Forwarded-For`、`X-Forwarded-Proto` |
| FR-PRX-03 | M | 响应头改写：`add_header`、`proxy_hide_header`、`proxy_cookie_domain`、`proxy_cookie_path`、`proxy_cookie_flags` |
| FR-PRX-04 | M | 上游连接池（keepalive）复用，`proxy_http_version`、`proxy_connect_timeout`、`proxy_read_timeout`、`proxy_send_timeout` |
| FR-PRX-05 | M | 负载均衡算法：加权轮询（平滑 WRR）、`least_conn`、`ip_hash`、`hash $key [consistent]`、`random two` |
| FR-PRX-06 | M | 被动健康检查：`max_fails`、`fail_timeout`，失败节点在窗口内摘除，窗口后半开重试 |
| FR-PRX-07 | M | 失败重试：`proxy_next_upstream`（`error`、`timeout`、`http_5xx`）、`proxy_next_upstream_tries`（含请求体已发送的安全判定） |
| FR-PRX-08 | M | 会话粘滞：`sticky cookie <name>`（网关签发/校验 cookie，支持 `path`、`httponly`、`secure`），`ip_hash` 作为无 cookie 方案 |
| FR-PRX-09 | M | WebSocket：检测 `Upgrade` 后建立双向隧道，透传帧与关闭语义 |
| FR-PRX-10 | S | 上游 TLS：`https://` 上游、SNI、`proxy_ssl_verify`、`proxy_ssl_server_name` |
| FR-PRX-11 | S | 上游健康状态在日志/指标中可见（`$upstream_status`、`$upstream_addr`） |
| FR-PRX-12 | C | `proxy_buffering`：默认流式透传，可选缓冲以适配慢下游 |

### 3.4 安全与流量管控（对应 G2）

| 编号 | 级别 | 需求 |
| --- | --- | --- |
| FR-SEC-01 | M | 限流：`limit_req_zone` + `limit_req`（令牌桶、`burst`、`nodelay`、按 key 分桶），超限返回 503 |
| FR-SEC-02 | M | 连接数限制：`limit_conn_zone` + `limit_conn`，按连接生命周期归还配额 |
| FR-SEC-03 | M | 访问控制：`allow`/`deny`（IPv4/IPv6/CIDR/`all`），按声明顺序短路 |
| FR-SEC-04 | M | 防盗链：`valid_referers none blocked server_names *.example.com ~regex`，失败置 `$invalid_referer` 并可由业务 `if`/`return` 拒绝 |
| FR-SEC-05 | M | 基础认证：`auth_basic` + `auth_basic_user_file`（支持 `{PLAIN}`、`{SHA}`、apr1/bcrypt 校验；密码文件加载失败必须启动报错） |
| FR-SEC-06 | M | 请求体大小限制：`client_max_body_size`，超限返回 413 |
| FR-SEC-07 | S | `server_tokens off` 隐藏版本信息；隐藏文件（`.git`、`.env`）默认拒绝 |
| FR-SEC-08 | S | 超时与慢速攻击防护：请求头读取超时、空闲超时、请求体最小速率 |
| FR-SEC-09 | C | 访问日志脱敏 `$remote_user`、UA 截断 |

### 3.5 协议支持（对应 G3）

| 编号 | 级别 | 需求 |
| --- | --- | --- |
| FR-PRO-01 | M | HTTP/1.1：keep-alive、pipelining 语义（顺序处理）、`Transfer-Encoding: chunked`、`Expect: 100-continue` |
| FR-PRO-02 | M | HTTP/2：TLS ALPN `h2`，同一连接多路复用；`http2` 监听参数与 `http2_max_concurrent_streams` |
| FR-PRO-03 | M | HTTPS：`ssl_certificate`、`ssl_certificate_key`、`ssl_protocols`（TLS1.2/1.3）、SNI 证书选择 |
| FR-PRO-04 | S | HTTP/3：UDP/QUIC 监听（`listen 443 quic`），ALPN `h3`，与 HTTP/2 同证书共存 |
| FR-PRO-05 | M | WebSocket（见 FR-PRX-09），要求 `HTTP/1.1` upgrade 正确透传 `Sec-WebSocket-*` |
| FR-PRO-06 | M | 四层代理 `stream {}`：TCP 与 UDP（`listen ... udp`），支持 `proxy_timeout`、上游组、简单负载均衡 |
| FR-PRO-07 | S | 连接数、字节数统计进入访问日志（`$bytes_sent`、`$body_bytes_sent`、`$connection_requests`） |

### 3.6 日志管理（对应 G6）

| 编号 | 级别 | 需求 |
| --- | --- | --- |
| FR-LOG-01 | M | `access_log path [format [buffer=..] [flush=..]]`，支持多目标、`access_log off`、`syslog:` 之外的文件目标 |
| FR-LOG-02 | M | `log_format` 自定义格式，变量与 nginx 同名同义；内置 `combined` 默认格式 |
| FR-LOG-03 | M | 错误日志 `error_log path level`，分级 `debug|info|notice|warn|error|crit` |
| FR-LOG-04 | M | 非阻塞写入：请求路径只做格式化并入队，落盘由独立线程批量完成；队列满时丢弃并计数，不阻塞请求 |
| FR-LOG-05 | M | 快速轮转：`SIGUSR1` 触发 reopen；支持按大小轮转（`access_log ... rotate=100m`，保留 `rotate_keep=7`） |
| FR-LOG-06 | S | 轮转期间不丢日志：旧句柄写完再做 rename，新句柄原子切换 |
| FR-LOG-07 | S | 提供 `$request_time`、`$upstream_response_time` 级耗时字段，精度毫秒 |

### 3.7 模块化与第三方扩展（对应 G5）

| 编号 | 级别 | 需求 |
| --- | --- | --- |
| FR-PLG-01 | M | 核心功能按模块拆分：配置、日志、HTTP 处理、代理/负载均衡、安全过滤、四层代理、插件宿主 |
| FR-PLG-02 | M | 插件以动态库（`.so`/`.dylib`）交付，通过 `load_module /path/mod.so;` 加载，无需重新编译主程序 |
| FR-PLG-03 | M | 插件 ABI 使用稳定 C ABI：版本号校验、能力位、初始化参数（来自配置块）、请求/响应钩子 |
| FR-PLG-04 | M | 提供 Rust SDK（`rix-plugin-api`）与宏，屏蔽 C ABI 细节；提供示例插件工程 |
| FR-PLG-05 | M | 插件可读写请求头、读取变量、提前返回响应、修改响应头与状态；插件线程安全要求写入文档 |
| FR-PLG-06 | S | 插件加载失败（ABI 不匹配、符号缺失、初始化返回错误）时启动失败并给出明确错误，不做静默降级 |
| FR-PLG-07 | C | 插件注册自定义指令（在当前 ABI 版本中通过 `rix_module` 参数块传递，后续版本扩展为指令表） |

### 3.8 运维与可观测性

| 编号 | 级别 | 需求 |
| --- | --- | --- |
| FR-OPS-01 | M | 单二进制 + 配置文件运行；`xrix -t` 配置校验、`xrix -v` 版本信息 |
| FR-OPS-02 | M | 优雅退出：停止接受新连接，等待在途请求完成（可配超时） |
| FR-OPS-03 | M | 重载不中断已有连接；监听地址变化需重启（文档明示） |
| FR-OPS-04 | S | `$upstream_*` 变量可用于日志与插件，反映实际上游选择结果 |
| FR-OPS-05 | C | 暴露 Prometheus 指标端点（连接数、请求数、限流命中、上游健康） |

## 4. 非功能需求

### 4.1 性能（对应 G4）

| 编号 | 级别 | 指标 | 验收方法 |
| --- | --- | --- | --- |
| NFR-PERF-01 | M | 静态小文件（1KB）吞吐 ≥ nginx 同机水平的 95% | `wrk -t4 -c256 -d30s` 对比测试 |
| NFR-PERF-02 | M | 大文件（10MB）静态下载吞吐 ≥ nginx 水平 | `curl` + 带宽统计 |
| NFR-PERF-03 | M | 反向代理转发延迟 P99 ≤ nginx + 1ms | `wrk` 对固定延迟上游压测 |
| NFR-PERF-04 | M | 10k 空闲 keep-alive 连接内存占用 ≤ 300MB | `ps` RSS 观测 |
| NFR-PERF-05 | M | 日志全开（access + error）时吞吐下降 ≤ 5% | 开关日志对比 |
| NFR-PERF-06 | S | 单次请求分配次数可控（热路径零拷贝转发、文件发送零拷贝） | 代码评审 + 基准测试 |

### 4.2 可靠性

| 编号 | 级别 | 需求 |
| --- | --- | --- |
| NFR-REL-01 | M | 任何单请求错误（上游断开、文件读取失败、客户端中断）不得导致进程退出 |
| NFR-REL-02 | M | 配置错误不污染运行态：重载失败时继续使用旧配置并记录错误 |
| NFR-REL-03 | M | 上游全不可用时快速失败（连接超时内返回 502/504），不无限排队 |
| NFR-REL-04 | S | 文件句柄与连接数有上限保护，超限返回 503 |

### 4.3 安全

| 编号 | 级别 | 需求 |
| --- | --- | --- |
| NFR-SEC-01 | M | 静态文件路径必须做规范化校验，禁止 `..` 越权访问 |
| NFR-SEC-02 | M | 请求头/响应头 CRLF 注入防护（统一使用 `HeaderMap` 校验） |
| NFR-SEC-03 | M | TLS 默认仅启用 TLS1.2/1.3，禁用弱套件；私钥文件权限异常时告警 |
| NFR-SEC-04 | S | 支持 `auth_basic` 常量时间比较，避免时序侧信道 |

### 4.4 可维护性

| 编号 | 级别 | 需求 |
| --- | --- | --- |
| NFR-MNT-01 | M | 每个 crate 职责单一，配置模型与运行时分离，核心无 `unsafe`（插件宿主除外并集中封装） |
| NFR-MNT-02 | M | 单元测试覆盖配置解析、location 匹配、变量展开、cookie 改写、负载均衡算法 |
| NFR-MNT-03 | M | 端到端测试覆盖：静态、代理、WebSocket、限流、日志轮转、插件加载 |
| NFR-MNT-04 | S | `cargo clippy -- -D warnings` 无告警，`cargo fmt` 统一风格 |

### 4.5 兼容性

| 编号 | 级别 | 需求 |
| --- | --- | --- |
| NFR-CMP-01 | M | 支持 Linux x86_64 与 aarch64；glibc ≥ 2.31 |
| NFR-CMP-02 | M | 支持 nginx 1.24 常用指令集（见附录 A 的覆盖矩阵） |
| NFR-CMP-03 | S | 同一份配置可在 nginx 与 RIX 间双向复用（除 RIX 扩展指令 `rix_module`） |

## 5. 架构需求

1. **模块化**：核心能力按 crate 划分，模块之间通过 trait / 明确的数据结构交互；模块可单独测试。
2. **插件接口**：
   - ABI 版本化（`RIX_PLUGIN_ABI_VERSION`），不兼容直接拒绝加载；
   - 宿主向插件暴露受限 API（变量读取、头读写、响应短路、日志），不暴露 Rust 内部类型；
   - 插件加载路径、初始化参数由配置驱动；
   - 插件运行在请求线程上，必须 `Send + Sync`，文档中明确禁忌（阻塞调用、panic 必须被 catch）。
3. **配置模型**：解析（AST）→ 校验（类型化模型）→ 运行时（路由表/上游组/限流器）三阶段，任何阶段可独立做单元测试。
4. **热重载**：配置经 `ArcSwap` 原子替换；在途请求持有旧配置的 `Arc`，保证一致性。

## 6. 验收标准

发布前必须同时满足：

1. `xrix -t -c examples/conf/nginx.conf` 通过，且对未实现指令输出警告清单。
2. 附录 A 中所有 **M** 级指令在端到端测试中生效。
3. 性能测试达到 4.1 中 M 级指标（同机 nginx 对比，误差 ±5%）。
4. 配置重载、日志轮转、优雅退出在压测过程中执行不报错、不丢请求。
5. 示例插件 `plugins/rix-mod-hello` 能通过配置加载并影响响应头。
6. WebSocket 回显、HTTP/2（`curl --http2`）、HTTP/3（`curl --http3`）均验证通过。

## 7. 附录 A：nginx 指令覆盖矩阵

图例：✅ 支持，◐ 部分支持（语义受限），⬜ 接受但不生效（兼容占位），❌ 未支持（启动时警告）

### 7.1 main

| 指令 | 状态 | 说明 |
| --- | --- | --- |
| `worker_processes` | ✅ | `auto` = CPU 核数；决定 tokio worker 线程数 |
| `worker_rlimit_nofile` | ◐ | 启动时 `setrlimit` |
| `error_log` | ✅ | 支持级别与路径 |
| `pid` | ✅ | 写入 pid 文件 |
| `daemon` | ◐ | 默认前台运行（容器友好）；`on` 时不再 fork，仅记录警告 |
| `load_module` | ✅ | RIX 扩展：加载 `.so` 插件 |
| `include` | ✅ | 通配符 |
| `events {}` | ⬜ | 接受，`worker_connections` 仅作为上限提示 |

### 7.2 http / server

| 指令 | 状态 | 说明 |
| --- | --- | --- |
| `server` / `listen` / `server_name` | ✅ | 含 `ssl`、`http2`、`quic`、`default_server`、`reuseport` |
| `root` / `alias` / `index` | ✅ | 继承与覆盖 |
| `location` | ✅ | 全部修饰符与嵌套 |
| `error_page` | ✅ | 本地文件与内部跳转 |
| `client_max_body_size` | ✅ | |
| `keepalive_timeout` / `keepalive_requests` | ✅ | |
| `send_timeout` / `client_header_timeout` | ✅ | |
| `gzip*` | ✅ | `gzip_static` 为 ◐ |
| `add_header` / `expires` | ✅ | |
| `return` / `rewrite` | ✅ | `break`/`last`/`redirect`/`permanent` |
| `try_files` | ✅ | |
| `autoindex` | ◐ | 仅 `on/off`，无 `exact_size` 格式化选项 |
| `access_log` / `log_format` | ✅ | 含 `buffer`、`flush`、`rotate` 扩展参数 |
| `limit_req_zone` / `limit_req` | ✅ | |
| `limit_conn_zone` / `limit_conn` | ✅ | |
| `allow` / `deny` | ✅ | |
| `auth_basic` / `auth_basic_user_file` | ✅ | |
| `valid_referers` | ✅ | |
| `server_tokens` | ✅ | |
| `ssl_certificate` / `ssl_certificate_key` / `ssl_protocols` | ✅ | |
| `http2_max_concurrent_streams` | ✅ | |
| `map` | ✅ | 字符串映射与 `default` |
| `types` | ◐ | 接受自定义 MIME 映射 |
| `sendfile` / `tcp_nopush` / `tcp_nodelay` | ⬜ | Rust 运行时已最优，接受配置 |
| `resolver` / `proxy_cache*` / `fastcgi_*` / `uwsgi_*` | ❌ | 警告 |

### 7.3 proxy

| 指令 | 状态 |
| --- | --- |
| `proxy_pass` | ✅ |
| `proxy_set_header` / `proxy_hide_header` | ✅ |
| `proxy_http_version` | ✅ |
| `proxy_connect_timeout` / `proxy_read_timeout` / `proxy_send_timeout` | ✅ |
| `proxy_next_upstream` / `proxy_next_upstream_tries` | ✅ |
| `proxy_cookie_domain` / `proxy_cookie_path` / `proxy_cookie_flags` | ✅ |
| `proxy_redirect` | ◐ |
| `proxy_ssl_verify` / `proxy_ssl_server_name` | ◐ |
| `proxy_buffering` | ◐ |
| `proxy_cache*` | ❌ |

### 7.4 upstream / stream

| 指令 | 状态 |
| --- | --- |
| `upstream` + `server weight/max_fails/fail_timeout/backup/down` | ✅ |
| `least_conn` / `ip_hash` / `hash` / `random` / `keepalive` | ✅ |
| `sticky cookie` | ✅（RIX 扩展，语义对齐 NGINX Plus） |
| `stream` / `listen udp` / `proxy_pass` / `proxy_timeout` | ✅ |
| `stream` 的 `ssl_preread` | ❌ |

## 8. 术语

| 术语 | 含义 |
| --- | --- |
| 上下文（context） | 配置块层级：main/http/server/location/upstream/stream |
| 上游（upstream） | 被代理的后端服务集合，含负载均衡与健康状态 |
| 阶段（phase） | 请求处理流水线：access → content → filter → log |
| 粘滞（sticky） | 同一客户端会话固定路由到同一上游节点 |
| 插件（module） | 以动态库形式加载的扩展模块，实现请求/响应钩子 |
