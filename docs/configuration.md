# RIX 配置语法与指令参考

本文档描述 RIX 当前**实际支持**的配置语法与指令，内容以代码为准
（`crates/rix-core/src/config/{lexer,parser,build,model}.rs`、
`crates/rix-core/src/vars.rs`、`crates/rix-server/src/router.rs` 等）。

> 说明：RIX 的目标是配置兼容 nginx，因此绝大多数写法与 nginx 一致；两者行为不同的地方在文中单独标注。

---

## 1. 配置文件与命令行

```bash
xrix -c /etc/nginx/nginx.conf            # 指定主配置
xrix -c conf/nginx.conf -p /usr/local/xrix  # 指定前缀（相对路径基于前缀解析）
xrix -c nginx.conf -g "worker_processes 2;" -g "error_log stderr;"  # 追加 main 级指令（可多次）
xrix -t -c nginx.conf                    # 只校验配置
xrix -t --check-files -c nginx.conf      # 校验并检查证书/私钥/密码文件
xrix -s reload|reopen|quit|stop -c ...   # 向运行中的实例发信号
xrix --build-info                        # 打印目标平台/构建信息
```

| 参数 | 含义 |
| --- | --- |
| `-c, --config` | 主配置文件，默认 `conf/nginx.conf` |
| `-p, --prefix` | 路径前缀；默认取配置文件所在目录 |
| `-g, --global` | 追加到 main 上下文的指令片段，可重复 |
| `-t, --test` | 解析 + 校验后退出 |
| `--check-files` | 等价 `-t`，额外校验 TLS 证书、私钥、`auth_basic_user_file` |
| `-s, --signal` | `reload` / `reopen` / `quit` / `stop` |
| `--worker-processes N` | 覆盖 `worker_processes` |

前缀（prefix）规则：配置里所有相对路径（日志、`root`、证书、密码文件、`include`）都以前缀为基准。

---

## 2. 词法与语法

### 2.1 注释

`#` 到行尾为注释。

### 2.2 指令与块

```nginx
name arg1 arg2 ...;      # 简单指令，以分号结尾
name arg1 {              # 块指令
    ...
}
```

- 指令名是第一个词，其余为参数。
- 分号、花括号必须成对；缺少 `;` 或多余 `}` 会给出带文件行号的错误。
- 块可以嵌套（`http → server → location` 等）。

### 2.3 引号与转义

- 单引号 `'...'`、双引号 `"..."` 内的空格、`;`、`{}` 不做分隔。
- 引号段可与未加引号的段拼接：`"a b"'c$d'` → `a bc$d`。
- 转义：`\n \r \t \\ \' \"`；`\ `（反斜杠空格）表示字面空格；
  未知转义（如 `\.php$` 中的 `\.`）原样保留，便于正则使用。
- 引号未闭合会报 `unterminated quoted string`。

### 2.4 include

```nginx
include /etc/nginx/mime.types;
include conf.d/*.conf;          # 支持 glob：* ? [ ]
include sites-enabled/*;
```

- 绝对路径直接使用，相对路径基于前缀。
- 支持 `*`、`?`、`[]` 通配，匹配结果按路径排序。
- 可写在任意块内（`http`/`server`/`stream` 等）。
- 递归深度上限 16；重复包含（循环）会报错；`include` 路径中**不支持变量**。

### 2.5 变量

语法：`$name` 或 `${name}`。未定义变量展开为空字符串（与 nginx 一致）。

```nginx
proxy_set_header Host $host;
return 302 https://$host$request_uri;
add_header X-Arg $arg_debug;
```

变量清单见 [第 5 节](#5-变量清单)。

### 2.6 通用值格式

| 类型 | 形式 | 示例 |
| --- | --- | --- |
| 大小 | 数字 + `k` / `m` / `g`（1024 进制，大小写不敏感） | `1k`、`10m`、`2G` |
| 时间 | `ms` / `s` / `m` / `h` / `d` / `w` / `M` / `y`，纯数字按秒 | `500ms`、`30s`、`10m` |
| 开关 | `on/off`（也接受 `yes/no`、`true/false`、`1/0`） | `gzip on;` |
| 限速 | `Nr/s` 或 `Nr/m` | `rate=10r/s` |
| 状态码 | 100–599 | `return 404;` |

---

## 3. 上下文与继承

### 3.1 上下文树

```
main
├── worker_processes / error_log / pid / user / daemon / load_module ...
├── events { worker_connections ...; }
├── http
│   ├── upstream { ... }
│   ├── map $src $dst { ... }
│   ├── log_format name "fmt";
│   ├── limit_req_zone $key zone=NAME:SIZE rate=Nr/s;
│   ├── limit_conn_zone $key zone=NAME:SIZE;
│   ├── types { text/html html htm; ... }
│   ├── rix_module NAME params...;
│   └── server
│       ├── listen / server_name / ssl_*
│       ├── location [=|^~|~|~*] PATTERN { ... }
│       └── location { location { ... } }   # 支持嵌套
└── stream
    ├── upstream { ... }
    ├── log_format / access_log / proxy_timeout
    └── server { listen ...; proxy_pass ...; }
```

### 3.2 继承规则

`http → server → location` 三层按 nginx 语义合并：

- **标量指令**（`root`、`index`、`autoindex`、`client_max_body_size`、`expires`、
  `default_type`、`send_timeout`、`keepalive_timeout`、`keepalive_requests`、
  `client_header_timeout`、`server_tokens`、`access_log`）：子层未写则继承父层。
- **数组类指令**（`add_header`、`error_page`、`rewrite`、`allow/deny`、`limit_req`、
  `limit_conn`、`if`）：子层只要写了任意一条，就**整体替换**父层的列表（nginx 语义）。
- **gzip** 与 **proxy** 相关：按字段部分继承，未写的字段继续向上取。
- `internal`：任一祖先/自身为 `true` 即生效。
- `alias`、`return`、`try_files`、`auth_basic`、`valid_referers`：子层设置后覆盖父层。

> 多数指令 RIX 不强制 nginx 的上下文限制（例如 `root` 写在 `http` 也可作为默认值继承）。
> 明确限制上下文的只有：`alias`、`internal` 仅限 `location`；`set`、`if` 仅限 `server`/`location`。

### 3.3 虚拟主机（server_name）选择

同一端口上按以下顺序匹配 `Host`（忽略大小写、去掉端口和末尾点）：

1. 精确匹配 `server_name example.com;`
2. 最长前缀通配 `*.example.com`（存为 `.example.com`，要求有前缀部分）
3. 最长后缀通配 `www.*`（存为 `www.`，要求有后缀部分）
4. 按声明顺序的首个正则 `server_name ~^api\d+\.example\.com$;`
5. `listen ... default_server`（或 `default`）
6. 该端口上的第一个 server

### 3.4 location 匹配

`location` 修饰符：

| 写法 | 类型 | 说明 |
| --- | --- | --- |
| `location = /p` | 精确 | 路径完全相等 |
| `location ^~ /p` | 前缀（不测试正则） | 命中最长前缀后直接使用，跳过正则 |
| `location /p` | 前缀 | 最长前缀 |
| `location ~ re` | 正则（区分大小写） | 按声明顺序取第一个命中 |
| `location ~* re` | 正则（忽略大小写） | 同上 |

匹配顺序：

1. 精确匹配命中 → 立即使用；
2. 取最长前缀（含 `^~`）；若该最长前缀是 `^~` → 直接使用，不再看正则；
3. 否则按声明顺序找第一个命中的正则 → 使用；
4. 否则使用第 2 步的最长前缀；
5. 都没有 → 使用 `server` 层 scope（等价前缀 `/`）。

嵌套 `location` 会在父 location 命中后，继续在子 location 中递归匹配，取最深的命中。

---

## 4. 指令参考

> “上下文”列按 nginx 习惯标注；除第 3.2 节列出的限制外，RIX 允许在更外层书写并继承。

### 4.1 main / events

| 指令 | 说明 |
| --- | --- |
| `worker_processes auto\|N` | 运行期 worker 线程数；`auto` = CPU 核数 |
| `error_log PATH [level]` | 错误日志与级别（`debug/info/notice/warn/error/crit/alert/emerg`）；`stderr`/`-` 表示标准错误。仅在 main 生效 |
| `pid PATH` | pid 文件路径 |
| `user NAME` | 解析保存；RIX 不切换用户（不 fork/setuid） |
| `daemon on\|off` | 解析保存；RIX 不 daemonize |
| `load_module PATH` | 加载动态库插件（可多次） |
| `worker_rlimit_nofile N` | 接受，无动作 |
| `events { worker_connections N; }` | 解析保存；`use`、`multi_accept`、`accept_mutex` 接受但无动作 |

### 4.2 http 顶层声明

| 指令 | 说明 |
| --- | --- |
| `server { ... }` | 虚拟主机 |
| `upstream NAME { ... }` | 上游组，见 4.9 |
| `map $src $dst { ... }` | 变量映射：`default VALUE;` + 字面量键值对；**不支持正则键** |
| `log_format NAME [escape=json] "fmt";` | 定义日志格式，见 4.11 |
| `limit_req_zone $key zone=NAME:SIZE rate=Nr/s;` | 令牌桶限流 zone（`SIZE` 仅取名字，容量不生效） |
| `limit_conn_zone $key zone=NAME:SIZE;` | 连接数限制 zone |
| `types { type ext1 ext2; ... }` | MIME 映射，通常 `include mime.types;` |
| `default_type TYPE` | 默认 `text/plain` |
| `http2_max_concurrent_streams N` | HTTP/2 并发流上限，默认 128 |
| `ssl_protocols ...` | http 级默认协议，见 4.10 |
| `rix_module NAME args...` | 向插件传递模块参数（可多次） |
| `index / autoindex / root / gzip* / add_header / ...` | 作为 server/location 的默认值继承，见后续小节 |

### 4.3 静态文件与响应

| 指令 | 上下文 | 说明 |
| --- | --- | --- |
| `root PATH` | http/server/location | 文档根 |
| `alias PATH` | location | 路径替换；**正则 location 下不支持**（告警并退回 root/rewrite） |
| `index f1 f2 ...` | http/server/location | 目录默认文件，默认 `index.html` |
| `autoindex on\|off` | http/server/location | 目录列表 |
| `try_files a b ... uri\|=code` | server/location | 依次探测文件/目录，最后一项作为内部跳转目标或状态码 |
| `error_page code... [=code] target` | http/server/location | 支持 `error_page 404 /404.html;`、`error_page 404 =200 /x.html;`、`= /x.html`、以及 `http(s)://` 目标（302） |
| `internal` | location | 仅内部跳转可访问，直接访问 404 |
| `expires off\|max\|epoch\|[+-]time` | http/server/location | 不支持 `@时间点` 形式 |
| `add_header NAME VALUE [always]` | http/server/location | `always` 表示错误响应也添加；值支持变量 |
| `client_max_body_size SIZE` | http/server/location | 超过返回 413 |
| `open_file_cache off\|max=N [inactive=TIME]` | http/server/location | 缓存静态文件的句柄与元数据；`max` 为条目上限，超过后按最近最少使用淘汰。默认 `off` |
| `open_file_cache_valid TIME` | http/server/location | 缓存条目的元数据重新校验间隔，默认 60s；文件变化后最多延迟该时间生效 |
| `default_type TYPE` | http/server/location | 无扩展名/未知类型的响应类型 |
| `server_tokens on\|off` | http/server/location | `off` 时 `Server: xrix`，`on` 时 `xrix/版本` |
| `send_timeout TIME` | http/server/location | 解析保存（当前未用于超时控制） |
| `keepalive_timeout TIME` | http/server/location | 解析保存（当前未用于空闲回收） |
| `keepalive_requests N` | http/server/location | 单连接最大请求数，达到后 `Connection: close` |
| `client_header_timeout TIME` | http/server/location | 读请求头超时 |

### 4.4 gzip

| 指令 | 说明 |
| --- | --- |
| `gzip on\|off` | 开关，默认 off |
| `gzip_types t1 t2 ...` | 可压缩类型，`text/html` 始终包含；支持 `type/*` |
| `gzip_min_length SIZE` | 小于该长度不压缩 |
| `gzip_comp_level 1..9` | 压缩级别，默认 1 |
| `gzip_vary on\|off` | 是否追加 `Vary: Accept-Encoding` |

仅在客户端发送 `Accept-Encoding: gzip` 时压缩；`gzip_buffers`、`gzip_disable`、
`gzip_http_version`、`gzip_proxied`、`gzip_static` 接受但无动作。

### 4.5 open_file_cache

开启后 `root`/`alias` 下的静态文件会缓存：

- 已打开的文件描述符与元数据（大小、mtime、ETag），`valid` 内不再 `open` + `stat`；
- 明文 HTTP/1.1 的 `GET`/`HEAD` 命中缓存时，响应体直接持有该描述符，由连接层用
  `sendfile(2)` 交给内核，不再经用户态缓冲区拷贝。

`valid` 到期后下一次请求重新校验元数据，文件变化会重新打开并生成新 ETag；`inactive`
用于缓存满（`max`）时淘汰最近未使用的条目。

```nginx
open_file_cache max=1024 inactive=60s;
open_file_cache_valid 60s;
```

`open_file_cache_min_uses`、`open_file_cache_errors` 仍为兼容性忽略。

### 4.6 重写与条件

| 指令 | 上下文 | 说明 |
| --- | --- | --- |
| `return CODE [text\|url]` | server/location | 3xx 时第二参数作为 `Location`；其它状态作为响应体 |
| `rewrite regex replacement [last\|break\|redirect\|permanent]` | server/location | 相对替换做内部重写；`http(s)://` 开头直接 302/301 |
| `set $var value` | server/location/if | 赋值，值支持变量；按声明顺序与 `if` 一起执行 |
| `if (cond) { ... }` | server/location | 条件块 |

`if` 条件支持：

```nginx
if ($var) { ... }                  # 非空且不为 "0"
if ($var = value) { ... }
if ($var != value) { ... }
if ($var ~ regex) { ... }          # 区分大小写
if ($var ~* regex) { ... }         # 忽略大小写
if ($var !~ regex) { ... }
if ($var !~* regex) { ... }
```

`if` 块内仅支持：`return`、`rewrite`、`add_header`、`set`、`proxy_pass`。
其中 `proxy_pass` 只允许出现在 `location` 内的 `if` 中，且**不能带 URI 部分**
（不能写 `/v1/`），否则报错。

### 4.7 访问控制与安全

| 指令 | 说明 |
| --- | --- |
| `allow ADDR\|CIDR\|all` / `deny ...` | 按书写顺序匹配，支持 IPv4/IPv6；无匹配则默认允许 |
| `auth_basic "realm"\|off` | Basic 认证域 |
| `auth_basic_user_file PATH` | 密码文件，支持 PLAIN / SHA / apr1 / bcrypt |
| `valid_referers none\|blocked\|server_names\|domain\|*.wild\|~regex ...` | 防盗链；`$invalid_referer` 可用于 `if` |
| `limit_req zone=NAME [burst=N] [nodelay\|delay=N]` | 请求限速；`delay=` 按 `nodelay` 处理 |
| `limit_conn ZONE N` | 并发连接数限制 |

`limit_req_zone` / `limit_conn_zone` 在 http 层声明，`limit_req` / `limit_conn` 在
server/location 引用；引用不存在的 zone 会告警。

### 4.8 反向代理

| 指令 | 说明 |
| --- | --- |
| `proxy_pass URL` | `http://` 或 `https://`，目标可以是地址、主机名或 upstream 名；**不支持 `unix:`** |
| `proxy_set_header NAME VALUE` | 覆盖/追加请求头，值支持变量；空值表示删除 |
| `proxy_hide_header NAME` | 从响应中移除该头 |
| `proxy_pass_request_headers on\|off` | 是否透传客户端请求头，默认 on |
| `proxy_http_version 1.0\|1.1` | 解析保存（上游固定使用 HTTP/1.1） |
| `proxy_connect_timeout TIME` | 建立上游连接（TCP + TLS 握手）的超时，默认 60s；仅作用于新建连接，复用连接池时不生效 |
| `proxy_read_timeout TIME` | 等待上游响应头的超时，默认 60s |
| `proxy_send_timeout TIME` | 解析保存 |
| `proxy_next_upstream ...` | `error timeout invalid_header http_500 http_502 http_503 http_504 http_403 http_404 off` |
| `proxy_next_upstream_tries N` | 最大尝试次数；带请求体时只尝试一次（除非地址回退在连接阶段完成） |
| `proxy_cookie_domain FROM TO` | 重写 `Set-Cookie` 的 Domain |
| `proxy_cookie_path FROM TO` | 重写 `Set-Cookie` 的 Path |
| `proxy_cookie_flags NAME flags...\|off` | 为指定 Cookie 增加标记（`secure`、`httponly`、`samesite=...`） |
| `proxy_ssl_verify on\|off` | 解析保存（当前始终校验证书链） |
| `proxy_ssl_server_name on\|off` | 解析保存（当前始终以上游主机名做 SNI） |
| `proxy_buffering on\|off` | 解析保存（响应始终流式转发） |

请求体：带 `Content-Length` 的请求按该长度先校验 `client_max_body_size` 再流式转发；
没有长度的请求体（chunked / HTTP/2）会先缓冲到内存并按上限校验，超限直接返回 413、
不联系上游（对齐 nginx 默认的 `proxy_request_buffering on`）。因此 `proxy_request_buffering off`
目前没有效果，且无长度请求体的内存占用以 `client_max_body_size` 为上限。

`proxy_pass` 的 URI 规则：

```nginx
location /api/ { proxy_pass http://backend; }        # 原样透传 /api/x
location /api/ { proxy_pass http://backend/; }       # 前缀替换：/api/x → /x
location /api/ { proxy_pass http://backend/v1/; }    # /api/x → /v1/x
location ~ ^/v1/(.*)$ { proxy_pass http://backend/$1; }  # 正则 location：URI 原样
location / { set $t http://127.0.0.1:9000; proxy_pass $t; }  # 变量目标，运行时解析
```

- 目标含变量时按请求展开并解析，可指向 upstream 名或主机名。
- HTTPS 上游使用系统根证书校验；连接池按 authority 复用。
- 直连目标（非 upstream 组）解析出多个地址时，按主机名交给连接器逐个尝试，
  因此带请求体的请求也能在首个地址不可达时回退到下一个地址。

### 4.9 upstream

```nginx
upstream app {
    server 10.0.0.1:8080 weight=3 max_fails=2 fail_timeout=10s;
    server 10.0.0.2:8080 backup;
    server 10.0.0.3:8080 down;
    least_conn;          # 或 ip_hash / hash $request_uri [consistent] / random
    keepalive 32;
    sticky cookie rix_sid path=/ httponly secure samesite=Lax;
}
```

| 指令/参数 | 说明 |
| --- | --- |
| `server ADDR[:PORT]` | 上游节点，默认端口 80；主机名在启动时解析 |
| `weight=N` | 权重，默认 1 |
| `max_fails=N` | 被动健康检查失败阈值，默认 1 |
| `fail_timeout=TIME` | 摘除时长，默认 10s |
| `backup` | 备用节点（主节点不可用时才使用） |
| `down` | 手动下线 |
| `max_conns=N` / `slow_start=TIME` | 接受但不生效 |
| `least_conn` | 最少连接 |
| `ip_hash` | 按客户端 IP 哈希 |
| `hash KEY [consistent]` | 按变量哈希，`consistent` 为一致性哈希 |
| `random` | 随机 |
| `keepalive N` | 连接池空闲连接上限 |
| `sticky cookie NAME [path=] [httponly\|nohttponly] [secure] [samesite=]` | 会话粘滞；`expires=`/`domain=` 接受但不发送 |
| `zone` / `resolver` | 接受但无动作 |

多个负载均衡指令同时出现时最后一个生效，并给出告警。

### 4.10 监听与 TLS

`listen` 形式：

```nginx
listen 80;                    # 所有 IPv4 地址
listen 127.0.0.1:8080;
listen [::]:443 ssl http2;
listen 443 ssl default_server;
listen 53 udp;                # stream 中的 UDP
```

参数：`ssl`、`http2`、`spdy`（同 http2）、`quic`（隐含 ssl）、
`default_server`/`default`、`reuseport`、`udp`、`proxy_protocol`。
`backlog=`、`so_keepalive=`、`ipv6only=`、`fastopen=`、`rcvbuf=`、`sndbuf=`、
`accept_filter=`、`deferred` 接受但忽略；其它未知参数直接报错。

| 指令 | 上下文 | 说明 |
| --- | --- | --- |
| `server_name NAME...` | server | 精确、`*.x`、`x.*`、`~regex`、`""` |
| `ssl_certificate PATH` | server | 证书链 |
| `ssl_certificate_key PATH` | server | 私钥 |
| `ssl_protocols ...` | http/server | `TLSv1`/`TLSv1.1`/`TLSv1.2`/`TLSv1.3`；rustls 不实现的 1.0/1.1 会被丢弃，默认 1.2+1.3 |

`listen ... ssl` 必须有证书（或由插件提供，如 `autossl`），否则 `-t` 报错。

### 4.11 日志

```nginx
log_format main '$remote_addr - $remote_user [$time_local] "$request" '
                '$status $body_bytes_sent "$http_referer" "$http_user_agent"';
log_format json_log escape=json '{"uri":"$request_uri","status":$status}';

access_log logs/access.log main;
access_log off;
access_log logs/access.log main buffer=32k flush=1s rotate=100m rotate_keep=7;
```

| 指令 | 说明 |
| --- | --- |
| `log_format NAME [escape=json] "fmt"` | 内置 `combined`；`escape=json` 对值做 JSON 转义 |
| `access_log PATH\|off [format] [buffer=SIZE] [flush=TIME] [rotate=SIZE] [rotate_keep=N]` | 异步批量写入、按大小轮转；`rotate*` 为 RIX 扩展 |

`access_log`/`log_format` 在 http 层定义后可在 server/location 使用；`stream` 块也有
自己的 `access_log`/`log_format`。

### 4.12 stream（四层代理）

```nginx
stream {
    upstream tcp_pool { server 10.0.0.1:3306 weight=2; }

    server {
        listen 3307;
        proxy_pass tcp_pool;
        proxy_timeout 10m;
        proxy_connect_timeout 5s;
    }
    server {
        listen 5353 udp;
        proxy_pass 10.0.0.2:53;
    }
}
```

| 指令 | 说明 |
| --- | --- |
| `listen ...` | 沿用 http 的 `listen` 参数；当前 `udp` 生效，`ssl`/`proxy_protocol` 仅解析 |
| `proxy_pass TARGET` | 必须是无 URI 的地址或 upstream 名，**不支持变量**、不支持 `unix:` |
| `proxy_timeout TIME` | 会话空闲超时，默认 10m |
| `proxy_connect_timeout TIME` | 连接上游超时，默认 60s |
| `upstream` / `log_format` / `access_log` | 同 http，复用负载均衡与日志 |

### 4.13 插件

| 指令 | 说明 |
| --- | --- |
| `load_module PATH;`（main） | 加载 `.so`/`.dylib`/`.dll` 插件 |
| `rix_module NAME args...;`（http） | 传参给对应模块 |
| 插件自定义指令 | 插件通过 `rix_plugin_directives` 声明后，可写在 `server` 块中，由插件在运行时解释（如 `autossl`） |

插件声明未知指令前，`-t` 不会因该指令报错；声明后不再产生 “unknown directive” 警告。

---

## 5. 变量清单

| 变量 | 含义 |
| --- | --- |
| `$remote_addr` / `$binary_remote_addr` | 客户端 IP |
| `$remote_port` | 客户端端口 |
| `$server_addr` / `$server_port` | 本地地址/端口 |
| `$server_name` | 命中的虚拟主机名（无精确名时为 `server#N`） |
| `$host` / `$http_host` | 请求 Host（去端口、小写） |
| `$scheme` | `http` / `https` |
| `$https` | HTTPS 时 `on`，否则空 |
| `$request_method` | 请求方法 |
| `$request_uri` | 原始 URI（含查询串） |
| `$uri` / `$document_uri` | 当前 URI（不含查询串） |
| `$args` / `$query_string` | 查询串 |
| `$is_args` | 有查询串时为 `?` |
| `$request` | 请求行 |
| `$status` | 响应状态码 |
| `$body_bytes_sent` / `$bytes_sent` | 响应体/总发送字节 |
| `$request_time` | 请求耗时（秒，3 位小数） |
| `$connection` / `$connection_requests` | 连接 ID / 该连接上的第几个请求 |
| `$connection_time` | 连接建立至今秒数 |
| `$request_id` | 请求 ID |
| `$remote_user` | Basic 认证用户名 |
| `$upstream_addr` / `$upstream_status` | 上游地址/状态（多次尝试逗号分隔） |
| `$upstream_response_time` / `$upstream_connect_time` | 上游耗时 |
| `$upstream_cache_status` | 保留字段，当前为空 |
| `$proxy_add_x_forwarded_for` | 追加客户端 IP 后的 XFF |
| `$proxy_host` | 请求 Host 去端口 |
| `$invalid_referer` | 防盗链判定为真时 `1`，否则空 |
| `$time_local` / `$time_iso8601` / `$msec` | 时间 |
| `$hostname` / `$pid` | 主机名/进程号 |
| `$http_NAME` | 请求头，`-` 转 `_`，如 `$http_user_agent` |
| `$arg_NAME` | 查询参数 |
| `$cookie_NAME` | Cookie 值 |
| `map` / `set` 定义的变量 | 按名字直接引用 |
| `$upstream_http_*` | **未实现**（展开为空） |

---

## 6. 校验、告警与兼容忽略

- `xrix -t` 会解析全部配置并校验：TLS 证书/私钥是否可读、`auth_basic_user_file`
  是否可读、SSL 监听是否有证书、插件 `on_config` 结果。
- 未知指令默认**只告警不致命**，格式为 `文件名:行号: unknown directive ...`；
  但未知 `listen` 参数、非法 `proxy_pass` scheme、`unix:` 上游、语法错误等会直接报错。
- 引用不存在的 `limit_req`/`limit_conn` zone、`http` 块无 `server`、上游主机名启动时
  解析失败等只告警。

以下指令**接受但无实际作用**（为兼容 nginx 配置）：

```text
sendfile, tcp_nopush, tcp_nodelay, types_hash_max_size, types_hash_bucket_size,
server_names_hash_bucket_size, server_names_hash_max_size, variables_hash_max_size,
variables_hash_bucket_size, log_not_found, log_subrequest, recursive_error_pages,
underscores_in_headers, ignore_invalid_headers, merge_slashes, charset, source_charset,
msie_padding, msie_refresh,
open_file_cache_min_uses, open_file_cache_errors, client_body_timeout,
client_body_buffer_size, client_header_buffer_size, large_client_header_buffers,
reset_timedout_connection, lingering_close, lingering_time, lingering_timeout,
proxy_buffers, proxy_buffer_size, proxy_busy_buffers_size, proxy_temp_path,
proxy_max_temp_file_size, proxy_headers_hash_max_size, proxy_headers_hash_bucket_size,
proxy_request_buffering, proxy_intercept_errors, proxy_socket_keepalive,
proxy_ssl_session_reuse, proxy_ssl_protocols, proxy_ssl_ciphers, proxy_ssl_verify_depth,
proxy_ssl_trusted_certificate, proxy_ssl_crl, ssl_session_cache, ssl_session_timeout,
ssl_prefer_server_ciphers, ssl_ciphers, ssl_dhparam, ssl_session_tickets, ssl_stapling,
ssl_stapling_verify, ssl_trusted_certificate, resolver_timeout, aio, aio_threads,
directio, output_buffers, postpone_output, read_ahead, subrequest_output_buffer_size,
limit_rate, limit_rate_after, gzip_buffers, gzip_disable, gzip_http_version,
gzip_proxied, gzip_static, http2, http2_body_preread_size, http2_idle_timeout,
http2_recv_buffer_size, http2_max_field_size, http2_max_header_size, http3, http3_hq,
http3_max_concurrent_streams, http3_stream_buffer_size, quic_retry, quic_gso,
quic_host_key, ssl_early_data, worker_aio_requests, worker_cpu_affinity, worker_priority,
worker_shutdown_timeout(*), working_directory, lock_file, env, timer_resolution, pcre_jit,
thread_pool, debug_points, error_log(**)
```

- `(*)` main 层的 `worker_shutdown_timeout` 会用于优雅退出；写在其它上下文时被忽略。
- `(**)` `error_log` 只在 main 上下文生效，写在 http/server/location 时被忽略。

---

## 7. 已知限制与差异

- 不支持 Unix domain socket 上游（`unix:` 报错）。
- `map` 不支持正则键（`~regex` 报错）。
- `alias` 与正则 `location` 组合不支持，会告警并退回 `root`/`rewrite`。
- `expires` 不支持 `@hh:mm`（每日固定时间）形式。
- `if` 内只允许 `return/rewrite/add_header/set/proxy_pass`，且 `proxy_pass` 不能带 URI。
- 变量 `proxy_pass` 在 `stream` 中不支持。
- `limit_req_zone` 的 `zone=NAME:SIZE` 只使用 `NAME`，`SIZE` 与共享内存无关。
- 下列指令能解析但当前不影响行为：`send_timeout`、`keepalive_timeout`、
  `proxy_http_version`（固定 1.1）、`proxy_ssl_verify`（始终校验）、
  `proxy_ssl_server_name`（始终发送 SNI）、`proxy_buffering`（始终流式）、
  `user`、`daemon`、`worker_connections`。
- `$upstream_http_*`、`$request_length` 未实现（空或 `0`）。

---

## 8. 最小示例

```nginx
worker_processes auto;
error_log logs/error.log info;
pid logs/rix.pid;

events { worker_connections 1024; }

http {
    include /etc/nginx/mime.types;
    default_type application/octet-stream;
    access_log logs/access.log;

    gzip on;
    gzip_types text/css application/javascript application/json;
    gzip_min_length 1k;

    upstream api {
        server 127.0.0.1:9001 weight=2;
        server 127.0.0.1:9002;
        keepalive 16;
    }

    server {
        listen 8080;
        server_name example.com www.example.com;

        root /srv/www;

        location / {
            try_files $uri $uri/ /index.html;
        }

        location /assets/ {
            expires 7d;
            add_header Cache-Control "public" always;
        }

        location /api/ {
            proxy_pass http://api/;
            proxy_http_version 1.1;
            proxy_set_header Host $host;
            proxy_set_header X-Real-IP $remote_addr;
            proxy_set_header X-Forwarded-For $proxy_add_x_forwarded_for;
            proxy_read_timeout 30s;
        }

        location /socket.io/ {
            proxy_set_header Upgrade $http_upgrade;
            proxy_set_header Connection "upgrade";
            proxy_pass http://127.0.0.1:19092;
        }
    }

    server {
        listen 8443 ssl http2;
        server_name secure.example.com;
        ssl_certificate examples/certs/server.crt;
        ssl_certificate_key examples/certs/server.key;

        location / {
            return 200 "hello tls\n";
        }
    }
}

stream {
    upstream db { server 127.0.0.1:3306; }
    server {
        listen 3307;
        proxy_pass db;
        proxy_timeout 10m;
    }
}
```
