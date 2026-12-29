本次只做代码审查，未修改代码。检查结果：`cargo clippy --workspace --all-targets` 退出码为 0，只有一些风格类 warning；`cargo test --workspace` 全部通过。

## 高优先级问题（行为错误或安全相关）

1. **3xx 或 204 的 `return` 会发出错误的 Content-Length**
   `crates/rix-server/src/http/handler.rs:473-511`：`build_return` 为 3xx 或 204 生成空响应体，但末尾仍按 `body.len()` 注入 `Content-Length`。因此，`return 302 /new` 会发出 `Content-Length: 4` 加空响应体，客户端会等待或被截断。现有测试只覆盖了 `rewrite ... permanent`，没有覆盖这个分支。

2. **ACME HTTP-01 验证令牌被提前删除**
   `crates/rix-server/src/acme.rs` 的 `issue()` 中，`challenge.set_ready().await` 之后立刻调用 `state().clear_challenge(&token)`。此时 CA 尚未抓取 challenge，令牌就被删除，导致验证大概率失败。应等 `poll_ready` 或授权状态变为 Valid 后再清理。

3. **`client_max_body_size` 只检查 `Content-Length`，流式请求可绕过**
   `handler.rs:150-165` 只比较请求头。分块传输（`Transfer-Encoding: chunked`）或 HTTP/2 无长度请求不会返回 413。`listen.rs:60` 写入了 `ConnConfig.max_body`，但 `conn.rs` 从未读取该字段；`docs/plan.md` 写过“流式兜底”，实际未实现。`http3.rs:66` 只取 http 层配置，忽略 server 和 location 的限制。

4. **`least_conn` 实际不生效**
   `lb.rs:204-216` 的 `begin()`、`end()` 只在单元测试中调用；`proxy.rs` 和 `stream.rs` 选址后从不调用，因此并发数始终为 0，退化为按权重选节点。

5. **gzip 后仍保留强 ETag**
   `filter.rs:249` 的 `drop_etag` 没有任何调用点。压缩与未压缩响应共用同一个强 ETag，会导致缓存和范围请求行为错误。例如，客户端缓存了 gzip 版本，但用同一 ETag 做条件请求时可能得到未压缩表示。

6. **Windows 构建下存在路径穿越风险**
   `path.rs:29-45` 只按 `/` 切分并归一化路径。README 声明支持 `x86_64-pc-windows-gnu`，但 Windows 会把 `\` 当目录分隔符，`%5c..%5c` 解码后可能绕过 `..` 检查。

## 中优先级问题（功能与文档不一致）

7. **明文 HTTP/2（h2c）未实现**：README 写支持 h2 和 h2c，但 `conn.rs:56` 在无 TLS 时总是走 HTTP/1.1，配置 `listen ... http2` 会被静默忽略。
8. **HTTP/2 响应插入 `Connection: close`**：`conn.rs:127-132` 在达到 `keepalive_requests` 时无条件添加该头，这在 HTTP/2 中不合法。
9. **`stream` 的 `proxy_timeout` 是整条连接上限**：`stream.rs` 用 `timeout` 包住整个 `copy_bidirectional`，因此长连接会被定期切断；nginx 按单次读空闲计算。
10. **`proxy_connect_timeout` 不生效**：`proxy.rs` 中写成 `let _ = connect_timeout;`，只受 `proxy_read_timeout` 约束，且只覆盖到收到响应头。`docs/configuration.md` 已说明这一点，但 `docs/require.md` 仍标为支持。
11. **访问日志的 `body_bytes_sent` 不准**：`handler.rs:83-90` 从响应头 `Content-Length` 推导，gzip 删除该头后记为 0，代理流式响应也不准。
12. **调试日志泄露敏感请求头**：`proxy.rs` 在 debug 级别打印全部上游请求头，含 `Authorization`、`Cookie`。

## 低优先级建议

- `acme.rs` 的 `write_private` 先按默认权限写文件，再 `chmod 0600`，存在短暂竞态；应在打开文件时直接指定 `0o600`。
- `serve_file` 对 If-Modified-Since 的 304 响应不带 `ETag` 和 `Last-Modified`。
- `proxy.rs` 的 `upstream_connect_time` 直接复用响应耗时，数值不准。
- `handler.rs` 里有空函数 `unused()`、`proxy.rs` 里有未使用的 `body_bytes()`。
- clippy warning：未使用导入和变量（`e2e_proxy.rs`、`e2e_autossl.rs`）、`filter.rs` 的 `io::Error::other`、`proxy.rs` 的 `MaybeTlsStream` 枚举体积差过大等。

建议优先修第 1、2、3、4 项，它们会造成客户端挂起、证书签发失败、请求体限制失效和负载不均衡。