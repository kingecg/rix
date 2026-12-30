# RIX 架构设计文档

| 项目 | 内容 |
| --- | --- |
| 版本 | v1.0 |
| 关联 | [需求规格](require.md)、[开发计划](plan.md) |
| 范围 | 架构、模块划分、关键流程、配置模型、插件 ABI、依赖选型、性能与可靠性设计 |

## 1. 总体架构

```
                         ┌──────────────────────────────────────────────┐
                         │                  xrix (bin)                   │
                         │  CLI: run / check / test / version / signal   │
                         └───────────────┬──────────────────────────────┘
                                         │ 解析参数、加载配置
        ┌────────────────────────────────┼────────────────────────────────┐
        │                                ▼                                │
        │  ┌──────────────┐   ┌───────────────────┐   ┌───────────────┐  │
        │  │  rix-core    │   │    rix-server      │   │   rix-log     │  │
        │  │ config lexer │──▶│  runtime/router    │──▶│ async sinks   │  │
        │  │ AST/模型/校验 │   │  http / stream     │   │ rotation      │  │
        │  │ 变量/工具     │   │  proxy / filters   │   └───────────────┘  │
        │  └──────┬───────┘   └─────────┬──────────┘                      │
        │         │                     │                                 │
        │         │                     ▼                                 │
        │         │           ┌───────────────────┐                       │
        │         │           │ rix-plugin-api    │  C ABI（版本化）       │
        │         │           └─────────┬─────────┘                       │
        │         │                     │ dlopen                          │
        │         │           ┌─────────▼─────────┐                       │
        │         │           │  librix_mod_*.so  │  第三方模块            │
        │         │           └───────────────────┘                       │
        └─────────┴───────────────────────────────────────────────────────┘
```

运行形态：**单进程、多线程、异步**。

- `worker_processes` 映射为 tokio runtime 的 worker 线程数（`auto` = CPU 核数）；
- 每个监听地址一个 accept 任务，连接在 worker 线程上异步驱动；
- 配置以 `Arc<RuntimeConfig>` 快照存在 `ArcSwap` 中，请求开始处取一次快照，热重载不影响在途请求。

## 2. 代码结构（Cargo workspace）

```
rix/
├── Cargo.toml                 # workspace
├── crates/
│   ├── rix-core/              # 配置与纯逻辑（无 IO）
│   │   └── src/
│   │       ├── config/
│   │       │   ├── lexer.rs   # nginx 词法
│   │       │   ├── ast.rs     # 指令树
│   │       │   ├── parser.rs  # 语法分析 + include
│   │       │   ├── model.rs   # 类型化模型
│   │       │   └── build.rs   # AST → 模型 + 校验
│   │       ├── vars.rs        # 变量展开（VarSource trait）
│   │       ├── cookie.rs      # Set-Cookie 解析与改写
│   │       ├── logfmt.rs      # log_format 编译与渲染
│   │       ├── path.rs        # root/alias 拼接与越权防护
│   │       ├── http_util.rs   # ETag/Range/日期/头工具
│   │       └── rewrite.rs     # rewrite 正则替换
│   ├── rix-log/               # 非阻塞日志、轮转
│   │   └── src/lib.rs
│   ├── rix-plugin-api/        # 插件 ABI + Rust SDK + 导出宏
│   │   └── src/lib.rs
│   ├── rix-server/            # 运行时
│   │   └── src/
│   │       ├── lib.rs         # 启动、信号、重载、`-t` 校验
│   │       ├── runtime.rs     # 配置 → 运行时（路由/上游/限流/日志/插件）
│   │       ├── router.rs      # server_name / location 匹配
│   │       ├── http/
│   │       │   ├── conn.rs    # h1/h2 连接驱动
│   │       │   ├── request.rs # ReqState、变量实现
│   │       │   ├── handler.rs # 阶段流水线
│   │       │   ├── body.rs    # RixBody 与错误页
│   │       │   ├── static_file.rs # 静态文件、Range、autoindex、try_files
│   │       │   ├── proxy.rs   # 反向代理、WebSocket 隧道
│   │       │   └── filter.rs  # add_header/expires/gzip/cookie
│   │       ├── lb.rs          # 上游组与负载均衡
│   │       ├── security.rs    # 限流、访问控制、auth_basic、referer
│   │       ├── tls.rs         # 证书加载、SNI、ALPN
│   │       ├── http3.rs       # QUIC/HTTP3
│   │       ├── stream.rs      # TCP/UDP 四层代理
│   │       ├── listen.rs      # 监听规划与 accept 循环
│   │       └── plugin.rs      # dlopen 宿主
│   └── rix/                   # 二进制入口 + 端到端测试
│       ├── src/main.rs
│       └── tests/             # e2e_http / e2e_proxy / e2e_stream / e2e_ops / e2e_tls
├── plugins/
│   └── rix-mod-hello/         # 示例第三方模块（cdylib）
├── examples/                  # nginx.conf、conf.d/、https.conf、stream.conf、plugin.conf、html/
├── scripts/                   # gen-cert.sh、bench.sh
└── docs/
```

依赖方向严格单向：`rix-core` ← `rix-log` ← `rix-server` ← `rix`。`rix-plugin-api` 独立，不依赖运行时，保证插件可单独编译。

## 3. 配置子系统

### 3.1 三阶段

1. **词法/语法**：把配置文本变成 `Directive { name, args, block, file, line }` 树。
2. **模型化**：按上下文解释指令 → `Config`（强类型）。此处完成：
   - 值解析（大小 `10m`、时长 `30s`、布尔 `on/off`）；
   - 未知指令 → `Warning`；已知指令非法值 → `Error`（带文件:行号）；
   - 继承合并（`ScopeConf::merge`）；
   - 编译正则（location、`valid_referers`、`rewrite`）；
   - 相对路径基于 `prefix` 归一化。
3. **运行时构建**：路由表、上游组（含 LB 状态）、限流器、日志器、插件实例 → `RuntimeConfig`。

`xrix -t` 只执行第 1、2 阶段（以及证书、密码文件的可读性检查），不监听端口。

### 3.2 配置模型（核心类型）

```rust
pub struct Config { pub main: MainConf, pub http: Option<HttpConf>, pub stream: Option<StreamConf> }

pub struct MainConf {
    pub worker_processes: usize,
    pub error_log: ErrorLogConf,
    pub pid: Option<PathBuf>,
    pub load_modules: Vec<PathBuf>,
    pub module_params: HashMap<String, Vec<String>>, // rix_module name ["k=v", ...]
}

pub struct HttpConf {
    pub servers: Vec<ServerConf>,
    pub upstreams: IndexMap<String, UpstreamConf>,
    pub log_formats: HashMap<String, LogFormat>,
    pub limit_req_zones: HashMap<String, LimitReqZone>,
    pub limit_conn_zones: HashMap<String, LimitConnZone>,
    pub maps: Vec<MapConf>,
    pub scope: ScopeConf,     // http 级默认值
}

pub struct ServerConf {
    pub listens: Vec<ListenConf>,     // addr, port, ssl, http2, quic, default_server
    pub names: Vec<ServerName>,       // Exact / LeadingWildcard / TrailingWildcard / Regex
    pub ssl: Option<SslConf>,
    pub scope: ScopeConf,
    pub locations: Vec<LocationConf>,
}

pub struct LocationConf {
    pub matcher: LocationMatcher,     // Exact / Prefix{no_regex} / Regex{case_insensitive}
    pub pattern: String,
    pub children: Vec<LocationConf>,
    pub scope: ScopeConf,
}

pub struct ScopeConf {
    pub root: Option<PathBuf>, pub alias: Option<PathBuf>, pub index: Option<Vec<String>>,
    pub proxy_pass: Option<ProxyPassConf>,
    pub returns: Option<ReturnConf>, pub rewrites: Vec<RewriteConf>,
    pub try_files: Option<TryFilesConf>,
    pub add_headers: Vec<HeaderOp>, pub expires: Option<ExpiresConf>,
    pub proxy_set_headers: Vec<(String, String)>, pub proxy_hide_headers: Vec<String>,
    pub proxy_cookie: CookieRules,
    pub gzip: Option<GzipConf>, pub client_max_body_size: Option<u64>,
    pub limit_reqs: Vec<LimitReqRef>, pub limit_conns: Vec<LimitConnRef>,
    pub access: Vec<AccessRule>, pub auth_basic: Option<AuthBasicConf>,
    pub valid_referers: Option<RefererConf>,
    pub error_pages: Vec<ErrorPageConf>, pub access_log: Option<Vec<AccessLogConf>>,
    pub internal: bool, pub autoindex: Option<bool>,
    pub proxy_timeouts: ProxyTimeouts, pub next_upstream: NextUpstream,
    // …按需扩展
}
```

`ScopeConf::merge(parent, child)`：标量/Option 取子值；`Vec` 若子非空则整体替换（与 nginx 一致）；`upstream` 特有字段（时间、重试）逐项继承。

### 3.3 变量系统

- `rix-core::vars` 定义 `trait VarSource { fn var_get(&self, name: &str) -> Option<String>; }`；
- `expand("$remote_addr $http_user_agent", &src)` 支持 `$name`、`${name}`，未知变量展开为空（与 nginx 一致）；
- `rix-log::LogFormat` 预编译为 `Vec<Segment>`（字面量/变量），渲染时避免二次扫描；
- 服务端 `ReqState` 实现 `VarSource`，覆盖：`remote_addr/port`、`server_name/port`、`scheme`、`request*`、`uri`、`args`、`host`、`status`、`bytes_sent`、`body_bytes_sent`、`request_time`、`http_*`、`arg_*`、`cookie_*`、`upstream_*`、`connection*`、`time_local`、`time_iso8601`、`msec`、`proxy_add_x_forwarded_for`、`invalid_referer`、`request_id`。

## 4. HTTP 请求处理流水线

### 4.1 连接层

| 协议 | 实现 |
| --- | --- |
| HTTP/1.1 | `hyper::server::conn::http1`，开启 `keep_alive`、`half_close`；按 `client_header_timeout`/`keepalive_timeout` 超时 |
| HTTP/2 (h2c) | `hyper::server::conn::http2`；`http2_max_concurrent_streams` |
| HTTPS | `tokio-rustls` 握手 → ALPN 选 `h2` 或 `http/1.1` → 进入对应连接驱动 |
| HTTP/3 | `quinn` + `h3`，ALPN `h3`，请求体聚合成 `Bytes` 后进入同一 handler |

连接层职责：peer/local 地址、连接 id、请求计数、TLS SNI、超时、Upgrade 句柄注入。之后统一封装：

**TLS 版本**：`ssl_protocols` 可写在 http 或 server 上下文，server 覆盖 http，缺省 `TLSv1.2 TLSv1.3`。解析结果存于 `ServerConf.ssl_protocols`（独立于 `SslConf`，因此 `autossl` 这类无静态证书的 server 也生效），`tls::build_server_config` 据此调用 rustls 的 `with_protocol_versions`。协议版本在 SNI 选证书之前协商，所以同一监听端口上的多个 server 共用 default server 的配置；`TLSv1`/`TLSv1.1` 按 nginx 语法接受但被 rustls 忽略，全部排除后无可用版本则启动报错；含 `quic` 监听时必须保留 `TLSv1.3`。只写 `ssl_protocols` 不会把明文 server 变成 TLS server。

```rust
pub struct ServerReq {
    pub state: ReqState,             // method/uri/headers/peer/scheme/…
    pub body: RixBody,               // BoxBody<Bytes, BoxError>
    pub on_upgrade: Option<hyper::upgrade::OnUpgrade>,
    pub server: Arc<ServerConf>,
}
```

### 4.2 阶段划分

```
accept ─▶ vhost 选择 ─▶ plugin:on_request ─▶ location 匹配 + rewrite 循环
      ─▶ access（allow/deny → auth_basic → referer → limit_conn → limit_req）
      ─▶ content（return / proxy_pass / static / autoindex / 404）
      ─▶ error_page 映射 ─▶ filter（header/cookie/gzip/plugin:on_response）
      ─▶ access_log
```

- **vhost 选择**：`listen` 端口分组后按 `server_name` 优先级精确 > 通配 > 正则 > `default_server`。
- **location 匹配**：`=` 精确 → `^~` 最长前缀（命中即终止正则）→ 正则按声明序 → 最长普通前缀；命中后若有子 location 继续在子集内匹配。`rewrite ... last` 重新匹配，循环上限 10 次。
- **内容阶段**：由合并后的 `ScopeConf` 决定。`try_files` 在静态分支中展开为候选序列。
- **error_page**：本地文件直接读；内部跳转以 GET 重新进入 location 匹配（带递归上限与 `internal` 访问限制）。
- **filter**：`add_header`（`always` 语义：错误响应仅在 always 时添加）、`expires`、cookie 规则、gzip（仅 200 且类型匹配且未压缩）、插件响应钩子。

### 4.3 静态资源

- `root`：`root + uri`；`alias`：`alias + (uri - location前缀)`；路径经 `path.rs` 规范化，拒绝 `..` 越界；
- 目录：URI 不以 `/` 结尾 → 301；否则尝试 `index` 列表，`autoindex on` 时输出列表；
- 缓存头：`ETag`（`mtime-size` 十六进制），`Last-Modified`（RFC 7231），条件请求 → 304；
- `Range`：单区间 `bytes=a-b` → 206/416，只对常规文件生效；
- 发送：`tokio::fs::File` + `ReaderStream`（64KB chunk），可选 `sendfile`（后续以 `tokio::io::zero_copy` 优化）。

### 4.4 反向代理

```rust
pub struct UpstreamGroup {
    nodes: Vec<UpstreamNode>,          // addr, weight, max_fails, fail_timeout, backup, down
    state: Vec<NodeState>,             // fw: AtomicU32 平滑 WRR 计数; fails, down_until
    policy: LbPolicy,                  // Wrr | LeastConn | IpHash | Hash{consistent} | Random2
    sticky: Option<StickyConf>,        // cookie name/path/flags
    keepalive: Option<usize>,
}
```

- **选点**：粘滞 cookie 优先（校验节点存活）→ 策略选点 → 过滤 `down`/熔断节点；全部不可用返回 502（`no live upstreams`）。
- **失败记录**：连接错误/超时/5xx 累加 `fails`，达到 `max_fails` 置 `down_until = now + fail_timeout`；到期后半开。
- **URI 改写**：`proxy_pass` 带 URI → 用 URI 前缀替换 location 前缀（保留剩余 path 与 query）；不带 URI → 原样透传。
- **变量目标**：`proxy_pass` 含变量时保留为模板（`ProxyPass::dynamic`），每个请求先展开再解析：主机名命中 upstream 组则走负载均衡，否则经系统 DNS 解析；展开得到的 URI 作为最终请求 URI（不再做 location 前缀替换，也不自动追加 query），目标为空或解析失败返回 502。stream 的 `proxy_pass` 没有请求变量，仍拒绝变量。
- **map 变量**：`MapConf::dest` 在解析期规范化为不带 `$` 的名字；`apply_maps` 把结果写入 `ReqState::map_values`，`var_get` 对未识别变量回查该表，因此 `$backend` 这类自定义变量可用于 `proxy_pass`、`proxy_set_header`、`return` 等所有模板位置。
- **`set` 与顺序语义**：`set $var value;` 解析为 `IfAction::Set`，作用域级 `set` 包装成恒真的 `IfConf` 与 `if` 块进入同一列表，因此赋值与条件块严格按声明顺序执行——先 `set $backend 默认`，再在 `if` 里覆盖，或反过来由后写的赋值取胜。运行时把展开后的值写入 `map_values`，与 map 变量共用查找路径。
- **头处理**：过滤 hop-by-hop；应用 `proxy_set_header`（空值 = 删除）；未显式设置时注入 `Host: $proxy_host`；
- **连接复用**：`hyper_util::client::legacy::Client` + 自定义 `Connect`（TCP / TLS），连接池按 authority 复用；
- **超时**：`tokio::time::timeout` 分别包裹 connect（由 connector 内部）与整体请求；
- **重试**：仅当请求体可重放（无 body 或已完整缓冲）且状态匹配 `proxy_next_upstream` 时换点重试；
- **WebSocket**：识别 `Upgrade` 后仍走 hyper 客户端发起上游请求，收到 `101` 后用 `hyper::upgrade::on` 取得升级后的双向流，与客户端 `OnUpgrade` 对接后 `copy_bidirectional` 透传；
- **响应**：删除 hop-by-hop、`proxy_hide_header`、cookie 规则、`add_header`；body 流式回传（不整体缓冲）。

### 4.5 四层代理（stream）

- TCP：`listen` 端口 → accept → 选点 → `copy_bidirectional`，`proxy_timeout` 空闲断开；
- UDP：单 socket 多客户端，按客户端地址建会话表（`DashMap`），每条会话独立上游 socket + 空闲回收任务；
- 与 HTTP 共用 `lb.rs`，支持 `weight`/`backup`/`least_conn`。

## 5. 安全模块

| 能力 | 设计 |
| --- | --- |
| 限流 `limit_req` | 按 key 分桶的令牌桶：`rate`（r/s 或 r/m）、`burst`、`nodelay`；`DashMap<Key, Bucket>` 惰性清理（超过 10 分钟未访问且已满桶则回收）；拒绝返回 503 |
| 限流 `limit_conn` | 连接计数 `DashMap<Key, AtomicU32>` + RAII guard，超限 503 |
| `allow`/`deny` | 解析为 CIDR 列表，按声明顺序首次命中短路 |
| `auth_basic` | 解析 htpasswd：`{PLAIN}`、`{SHA}`(SHA1+base64)、apr1(`$apr1$`)、bcrypt(`$2y$`)；密码比较常量时间；失败 401 + `WWW-Authenticate` |
| `valid_referers` | 支持 `none`/`blocked`/`server_names`/通配/正则；失败置 `$invalid_referer=1`，配合 `if ($invalid_referer) { return 403; }` 使用 |
| 请求体限制 | `Content-Length` 早判 + 流式包装器兜底（chunked） |
| 路径安全 | 百分号解码 + 路径规范化，越界 404/403 |

> 说明：`if` 仅支持 `if ($var) { return ...; }` 与 `if ($var = value) { ... }` 的受限形式，用于防盗链等常见场景，避免引入完整 rewrite 脚本引擎。块内允许 `return`/`rewrite`/`add_header`/`set`，以及 location 内的 `proxy_pass`（与 nginx 的 `if in location` 一致：命中时覆盖本 location 的代理目标，不允许带 URI 部分；server 级 `if` 不允许 `proxy_pass`）。

## 6. 日志子系统

```
请求线程                         日志线程
  │ format(LogFormat) → Bytes      │
  ├── try_send ────────────────▶  ├── recv_timeout(batch 256KB / 5ms)
  │   (有界队列, 满则丢弃计数)      ├── write_all → BufWriter
  │                               ├── 检查 rotate 阈值 → rename + reopen
  └── 返回（不触碰磁盘）            └── SIGUSR1 → reopen
```

- `AccessSink`：每个 `access_log` 目标一个线程 + 有界队列（默认 8192 条，可配）；
- 批量写：一次 `write_all` 合并多条，减少 syscall；
- 轮转：先 `flush`，再 `rename(path → path.1 → …)`，最后 reopen；`rotate_keep` 控制保留数量；写线程独立，轮转期间请求路径零影响；
- `SIGUSR1` 对所有 sink 触发 `reopen`（兼容 logrotate）；
- 错误日志：分级 + 目标路径，直接写（量小），启动阶段同步输出到 stderr。

## 7. 插件体系（动态库）

### 7.1 ABI（C）

```c
#define RIX_PLUGIN_ABI_VERSION 1u
typedef struct { const uint8_t *ptr; size_t len; } rix_str;   // 非 NUL 结尾

typedef struct rix_host_api {
    uint32_t abi_version;
    void (*log)(int level, rix_str msg);
    int  (*req_method)(rix_ctx*, rix_str*);
    int  (*req_uri)(rix_ctx*, rix_str*);
    int  (*req_header)(rix_ctx*, rix_str name, rix_str *out);
    void (*req_set_header)(rix_ctx*, rix_str name, rix_str value);
    void (*req_remove_header)(rix_ctx*, rix_str name);
    int  (*var)(rix_ctx*, rix_str name, rix_str *out);
    void (*resp_set_status)(rix_ctx*, uint16_t);
    int  (*resp_header)(rix_ctx*, rix_str name, rix_str *out);
    void (*resp_set_header)(rix_ctx*, rix_str name, rix_str value);
    void (*resp_remove_header)(rix_ctx*, rix_str name);
    int  (*respond)(rix_ctx*, uint16_t status, rix_str ctype, rix_str body);
} rix_host_api;

typedef struct rix_plugin {
    uint32_t abi_version;
    rix_str name, version;
    int32_t (*init)(const rix_host_api *host, rix_str params);
    int32_t (*on_request)(rix_ctx *ctx);    // 0=continue 1=done
    int32_t (*on_response)(rix_ctx *ctx);
    void    (*shutdown)(void);
} rix_plugin;

rix_plugin *rix_plugin_entry(void);   // 唯一导出符号
```

约束：

- `rix_str` 由宿主分配、在单次钩子调用内有效（内部 `CString` 池），插件不得保存指针；
- 插件钩子执行在 tokio worker 线程，必须 `Send + Sync`；宿主以 `catch_unwind` 包裹调用，插件 panic 只影响当前请求；
- ABI 版本不匹配、`rix_plugin_entry` 缺失、`init` 返回非 0 → 启动失败（FR-PLG-06）。

### 7.2 Rust SDK

```rust
pub trait RixModule: Send + Sync {
    fn init(&mut self, params: &[String]) -> Result<()>;
    fn on_request(&self, ctx: &mut PluginCtx) -> Action { Action::Continue }
    fn on_response(&self, ctx: &mut PluginCtx) -> Action { Action::Continue }
}
rix_export_plugin!(HelloModule::new());
```

宏生成 C 导出、`OnceLock` 实例、`Mutex` 保护初始化、panic 捕获与返回码转换。示例插件 `respond` 模式演示：读取变量、改写请求头、短路响应、追加响应头。

### 7.3 部署与加载

- **不设默认插件目录**：与 nginx 一致，每个库必须用 `load_module <path>` 显式声明，可多条；相对路径基于 `prefix`（`-p`，默认为配置文件目录），绝对路径原样使用。推荐统一放在 `prefix/modules/`。
- **绑定方式**：`rix_module <name> [k=v ...]` 只提供参数，按插件名与已加载库匹配；名字来自 `.so` 内 `rix_plugin_entry()` 的 `name` 字段。名字不匹配仅告警，不生效；一个库只初始化一个实例。
- **加载时机**：启动与 `SIGHUP` 重载时 `dlopen`。文件缺失、缺少 `rix_plugin_entry`、ABI 版本不符、`init` 返回非 0 均视为致命错误，启动失败并输出具体 `dlerror` 信息。
- **静态校验**：`xrix -t` 会加载插件并执行 `init`，用于在上线前发现路径/ABI/初始化问题；因此 `init` 不应依赖监听端口等运行期资源。
- **重载语义**：新配置构建出新的 `PluginRegistry` 后由 `ArcSwap` 原子替换；旧实例在最后一个在途请求释放引用后 Drop，触发 `dlclose`，因此替换 `.so` 文件后 `reload` 即可生效。

### 7.4 插件自定义指令与 autossl

**ABI 扩展策略**：保持 `RixPlugin` 与请求期 `RixHostApi` 布局不变，新增两个**可选导出符号**与一张独立的配置期宿主表，v1 插件无需重新编译：

| 符号 / 类型 | 作用 |
| --- | --- |
| `rix_plugin_directives() -> RixStr` | 返回空格分隔的指令名列表，未导出表示不支持自定义指令 |
| `rix_plugin_config(host, ctx, name, args) -> i32` | 处理一条指令；`1` 已处理、`0` 未处理、负数错误 |
| `RixConfigHostApi` | 配置期能力：`log`、`server_name`、`server_has_ssl`、`acme_enable(days)` |

**配置加载三遍式**（`rix-server::load_config_for_run`）：

1. 解析配置，得到 `load_module`（此时插件指令按未知指令告警并忽略；存在未知指令时允许 `ssl` 监听暂时没有证书）；
2. `probe_directives()` 仅 `dlopen` 并读取指令名（不执行 `init`，避免副作用）；
3. 带指令名重新解析，插件指令保留在 `ServerConf.plugin_directives`，运行时按名字分发到对应模块的 `on_config`。

**autossl 数据流**：

```
server { listen 443 ssl; server_name example.com; autossl 30; }
        │
        ├─ core：保留 plugin_directives，无证书仅告警
        ├─ runtime：PluginRegistry::on_config → 插件校验 30 天 → host.acme_enable(30)
        ├─ runtime::build_acme → AcmeRuntime { domains, days, slot, storage }
        ├─ tls：slot 无证书 → rcgen 自签占位 → SniResolver 引用 slot
        └─ acme::spawn_once → 后台签发/续期 → 写入 cert.pem/key.pem → slot.store(新证书)
```

**证书热替换**：`SniResolver` 的每个条目持有 `Arc<ArcSwapOption<CertifiedKey>>`，`resolve()` 每次握手读取当前值；ACME 签发成功后原子替换，已建立的连接不受影响，也不需要重建监听。

**ACME 流程**（`instant-acme`，HTTP-01）：

1. 账户：读取 `acme/<id>/account.json`，缺失则创建并 0600 落盘；
2. 下单：`NewOrder`（每个精确 `server_name` 一个 identifier）；
3. 挑战：把 `token → key_authorization` 写入进程内映射，调用 `set_ready`；HTTP handler 在 vhost/插件之前拦截 `/.well-known/acme-challenge/<token>`；
4. 完成：`poll_ready` → `finalize`（库生成密钥与 CSR）→ `poll_certificate`；
5. 持久化并替换证书槽；失败则每 5 分钟重试，占位证书继续服务。

**调度**：以 `cert.pem` 的 mtime 判断年龄，达到 `autossl` 天数后再次签发；任务按 `(server_id, domains, days)` 去重，`reload` 修改周期只告警、需重启生效。

**挑战应答与端口**：`autossl` 不额外监听端口。`AcmeState` 维护进程内的 `token → key_authorization` 映射，HTTP handler 在 vhost/插件之前拦截 `/.well-known/acme-challenge/<token>`，因此**任意明文 HTTP 监听**都能应答，与 `autossl` 所在 server 的端口无关。但 CA 的 http-01 验证固定访问 80 端口，故配置中需有 `listen 80` 的明文 server（或由防火墙/代理把 80 转发到 xrix 的明文端口）；`runtime::build_http_runtime` 在启用 autossl 却没有任何 80 端口明文监听时输出告警。

**限制**：仅 HTTP-01、仅精确域名；HTTP-01 依赖 80 端口可达（`autossl` 自身端口不参与验证）；不解析证书 `notAfter`，周期由配置决定；ACME 失败期间浏览器会看到自签证书告警。

## 8. 依赖选型（第三方库）

### 8.1 运行时与协议栈

| 库 | 版本 | 用途 | 选择理由与备选 |
| --- | --- | --- | --- |
| `tokio` | 1.x | 异步运行时、信号、文件、网络 | 生态与 hyper/quinn 深度集成；备选 `smol`/`glommio`（io_uring 生态不成熟，跨平台差） |
| `hyper` | 1.x | HTTP/1.1、HTTP/2 编解码 | 生产级、零拷贝 body、支持 upgrade；备选 `h2`/`httparse`（需自研连接管理）或 Web 框架（`axum`/`actix-web` 侵入路由模型，不适合 nginx 语义） |
| `hyper-util` | 0.1 | 连接驱动、`TokioIo`、客户端连接池 | 官方补充库；`legacy::Client` 的自定义 `Connect` 满足上游 TLS/超时控制 |
| `http` / `bytes` / `http-body-util` | 1.x | 头/方法/状态与 body 抽象 | hyper 生态标准类型 |
| `h3` + `h3-quinn` + `quinn` | 0.0.9 / 0.0.12 / 0.11 | HTTP/3 与 QUIC | 目前 Rust 生态唯一可用的成熟 h3 实现；备选自研 QUIC 不可行 |
| `rustls` + `tokio-rustls` + `rustls-pemfile` | 0.23 / 0.26 / 2 | TLS 1.2/1.3、ALPN、SNI | 纯 Rust、无 OpenSSL 部署负担；备选 `openssl`（系统依赖、许可） |
| `socket2` | 0.6 | `SO_REUSEPORT`、`TCP_FASTOPEN`、backlog | tokio 未暴露的 sockopt |
| `async-compression` | 0.4 | gzip 流式压缩 | 基于 `flate2` 的 async 封装，支持背压；备选 `flate2`（需自研流式适配） |

### 8.2 配置、文本与安全

| 库 | 版本 | 用途 | 理由与备选 |
| --- | --- | --- | --- |
| `regex` | 1.x | location / rewrite / referer 正则 | 线性时间、防 ReDoS；备选 `pcre2`（支持回溯引用但引入 C 依赖与性能风险） |
| `ipnet` | 2.x | `allow/deny` 的 CIDR 解析 | 轻量、IPv4/IPv6 统一 |
| `percent-encoding` | 2.x | URI 解码 | 标准实现 |
| `mime_guess` | 2.x | 扩展名 → MIME | 内置常用表，`types{}` 可覆盖 |
| `httpdate` | 1.x | HTTP 日期格式化/解析 | 严格 RFC 7231 |
| `base64` | 0.22 | Basic Auth | 标准实现 |
| `glob` | 0.3 | `include` 通配 | 与 nginx 行为接近 |
| `sha1` + `md-5` + `bcrypt` | 0.10 / 0.10 / 0.17 | htpasswd 校验（`{SHA}`、apr1、bcrypt） | 均为纯 Rust、审核充分；仅认证路径使用 |
| `subtle` | 2.x | 常量时间比较 | 防时序侧信道 |
| `chrono` | 0.4 | 本地时区日志时间（`$time_local`） | 仅 `clock` feature；按秒线程本地缓存格式化结果 |

### 8.3 运行时支撑

| 库 | 版本 | 用途 | 理由与备选 |
| --- | --- | --- | --- |
| `arc-swap` | 1.x | 配置热重载原子替换 | 读多写少场景优于 `RwLock` |
| `dashmap` | 6.x | 限流桶、UDP 会话表、上游状态 | 分片锁，读多写少；备选 `moka`（带淘汰但引入后台任务） |
| `libloading` | 0.9 | `dlopen` 插件 | 事实标准；备选 `abi_stable`（要求插件同编译器版本，违背独立编译目标） |
| `instant-acme` | 0.8 | ACME（RFC 8555）客户端 | 纯 Rust、hyper + rustls、可选 ring 后端；自研需实现 JWS/nonce/订单轮询，风险高 |
| `rcgen` | 0.14 | ACME 前的自签占位证书 | 与 instant-acme 共用 ring 后端，API 简单 |
| `serde_json` | 1 | ACME 账户凭据持久化 | instant-acme 已依赖，仅用于 `account.json` |
| `tower-service` | 0.3 | 自定义 `Connect` 的 `Service<Uri>` 契约 | hyper-util legacy 客户端要求 |
| `webpki-roots` | 1.x | 反向代理到 HTTPS 上游时的根证书 | 免系统证书路径依赖 |
| `tokio-util` | 0.7 | `ReaderStream`/`StreamReader` 文件与压缩流适配 | 与 tokio IO 组合自然 |
| `clap` | 4.x | CLI 参数 | derive 简洁 |
| `anyhow` | 1.x | 启动期错误上下文 | 二进制/运行时层统一 `Result` |

### 8.4 明确不引入

| 候选 | 不采用原因 |
| --- | --- |
| `axum`/`actix-web` | 框架化路由与中间件模型无法表达 location 优先级、内部跳转、error_page |
| `nginx-config` 类解析库 | 覆盖指令有限、无法携带行号、扩展需 fork |
| `tracing` + `tracing-subscriber` | 本项目需要的是 nginx 语义的访问日志（自定义格式、轮转、丢弃策略），日志框架反而增加分配与抽象开销 |
| `governor` | 限流语义（`burst` + `nodelay` + 按 key 惰性回收）与 nginx 不一致 |
| `openssl` | 部署依赖与许可问题；rustls 已满足 TLS1.2/1.3 + ALPN + SNI |
| `notify`（文件监听） | 重载以 `SIGHUP` 显式触发更可控，避免抖动 |

## 9. 性能设计

1. **零拷贝转发**：代理与静态下载均以 64KB `Bytes` 流式转发，不整包缓冲；
2. **连接复用**：上游连接池（`pool_max_idle_per_host`）+ 客户端 keep-alive；
3. **头处理最小化**：只在需要时拷贝 `HeaderMap`；变量渲染使用 `Vec<Segment>` 与预分配 `String`；
4. **日志异步化**：见第 6 节，队列满时丢弃而非阻塞；
5. **锁竞争**：热路径仅 `ArcSwap` 读（无锁）、`DashMap` 分片锁（限流/UDP 会话）；
6. **accept 扩展**：`SO_REUSEPORT` 支持多 listener 任务，减少单 accept 队列争用；
7. **超时与背压**：`proxy_read_timeout` 用 `tokio::time::timeout` 包裹读取；gzip 压缩流带背压，不积压内存；
8. **后续优化**：Linux `sendfile`/`splice`（`tokio::io::zero_copy` 或 `nix`）、`io_uring` runtime、SIMD 正则。

基准测试方法见 `docs/plan.md` 的验收阶段：同机 nginx 与 xrix 使用同一静态文件与同一上游，`wrk -t4 -c256 -d30s` 对比 RPS 与 P99。

## 10. 错误处理与可观测性

- 启动阶段：任何配置/证书/插件错误 → 打印 `file:line` 并退出码 1；
- 运行阶段：单请求错误映射为状态码（`400/403/404/413/499/502/503/504`），不 panic；
- 重载失败：保留旧配置，错误日志记录新配置错误（NFR-REL-02）；
- 日志字段：`$upstream_addr`、`$upstream_status`、`$upstream_response_time`、`$request_time` 供排障；
- 优雅退出：`SIGQUIT` 停止 accept，等待在途请求最多 `worker_shutdown_timeout`（默认 10s）。

## 11. 已知限制（v1.0）

1. 监听地址变更需要重启，热重载仅覆盖 server/location/upstream/日志/限流/插件参数；
2. 不支持 `fastcgi`/`uwsgi`/`proxy_cache`/`resolver` 动态解析；
3. `if` 仅支持受限形式（见 5 节），不支持任意脚本；
4. `proxy_buffering` 默认流式，开启缓冲语义受限；
5. HTTP/3 请求体在内存聚合（上限受 `client_max_body_size` 约束；即使显式配置为 0（不限），内存缓冲仍以 1 MiB 为上限，超出返回 413，因为 h3 不像 h1/h2 那样流式转发）；
6. 插件 ABI 为同步调用，插件内不得执行阻塞 IO（文档约束），后续版本提供异步回调。
