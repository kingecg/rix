//! RIX —— 不用改一行 `nginx.conf`，直接跑在 Rust 上的 Web 服务器与反向代理。
//!
//! 项目的交付物是可执行文件 `xrix`（`cargo install xrix` 即可安装）。这个 crate
//! 另有一个空的库目标，用于在 docs.rs 上承载文档：docs.rs 只构建库目标，纯二进制
//! crate 会以 `no library targets found` 失败。
//!
//! 常用入口：
//!
//! - 命令行：`xrix -c /etc/nginx/nginx.conf`
//! - 预编译二进制：仓库 Releases 页面
//! - 容器镜像、源码编译与完整配置示例：仓库 README
//!
//! 配置语法与 nginx 保持兼容，支持 HTTP/1.1、h2、h2c、HTTP/3 同端口监听、内置
//! ACME 证书、反向代理、负载均衡与插件扩展。
