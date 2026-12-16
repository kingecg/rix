//! Configuration subsystem: lexer → directive tree → typed model → validation.

pub mod build;
pub mod lexer;
pub mod model;
pub mod parser;

use std::fmt;
use std::path::{Path, PathBuf};

pub use model::*;
pub use parser::Directive;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError {
    pub file: String,
    pub line: u32,
    pub message: String,
}

impl ConfigError {
    pub fn new(file: impl Into<String>, line: u32, message: impl Into<String>) -> Self {
        ConfigError {
            file: file.into(),
            line,
            message: message.into(),
        }
    }
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.line > 0 {
            write!(f, "{}:{}: {}", self.file, self.line, self.message)
        } else {
            write!(f, "{}: {}", self.file, self.message)
        }
    }
}

impl std::error::Error for ConfigError {}

#[derive(Debug, Clone)]
pub struct ConfigWarning {
    pub file: String,
    pub line: u32,
    pub message: String,
}

impl fmt::Display for ConfigWarning {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}: {}", self.file, self.line, self.message)
    }
}

#[derive(Debug)]
pub struct Config {
    pub main: MainConf,
    pub http: Option<HttpConf>,
    pub stream: Option<StreamConf>,
    pub warnings: Vec<ConfigWarning>,
    pub prefix: PathBuf,
    pub source: PathBuf,
}

/// Parse and validate a configuration file.
pub fn load_config(path: &Path, prefix: &Path) -> Result<Config, ConfigError> {
    load_config_with(path, prefix, &[])
}

/// Parse and validate a configuration file, appending `-g` style directives.
pub fn load_config_with(
    path: &Path,
    prefix: &Path,
    extra: &[String],
) -> Result<Config, ConfigError> {
    load_config_with_plugins(path, prefix, extra, &[])
}

/// Parse a configuration file knowing which directives are owned by plugins.
///
/// Those directives are preserved on the server block (`autossl`, ...) instead
/// of being dropped as unknown. Callers typically parse once to discover
/// `load_module`, load the modules, then re-parse with their directive names.
pub fn load_config_with_plugins(
    path: &Path,
    prefix: &Path,
    extra: &[String],
    plugin_directives: &[String],
) -> Result<Config, ConfigError> {
    let mut directives = parser::parse_file(path, prefix)?;
    for snippet in extra {
        let mut parsed = parser::parse_source(snippet, "command line")?;
        directives.append(&mut parsed);
    }
    build::build_config_with_plugins(directives, prefix, path, plugin_directives)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build(src: &str) -> Config {
        let dirs = parser::parse_source(src, "test.conf").unwrap();
        build::build_config(dirs, Path::new("/tmp"), Path::new("test.conf")).unwrap()
    }

    #[test]
    fn minimal() {
        let c = build(
            r#"
            worker_processes 2;
            http {
                server {
                    listen 8080;
                    server_name example.com;
                    location / { root /srv/www; }
                }
            }
            "#,
        );
        assert_eq!(c.main.worker_processes, 2);
        let http = c.http.unwrap();
        assert_eq!(http.servers.len(), 1);
        assert_eq!(http.servers[0].locations.len(), 1);
        assert_eq!(http.servers[0].locations[0].pattern, "/");
    }

    #[test]
    fn inheritance() {
        let c = build(
            r#"
            http {
                root /srv;
                add_header X-Parent 1;
                server {
                    listen 80;
                    location /a {
                        add_header X-Child 2;
                        proxy_set_header Host $host;
                    }
                }
            }
            "#,
        );
        let srv = &c.http.unwrap().servers[0];
        assert_eq!(srv.scope.root.as_deref(), Some(Path::new("/srv")));
        let loc = &srv.locations[0];
        assert_eq!(loc.scope.root.as_deref(), Some(Path::new("/srv")));
        assert_eq!(loc.scope.add_headers.len(), 1);
        assert_eq!(loc.scope.add_headers[0].name, "X-Child");
        assert_eq!(loc.scope.proxy.set_headers.len(), 1);
    }

    #[test]
    fn plugin_directives_are_preserved_on_the_server() {
        let src = r#"
        http {
            server {
                listen 443 ssl;
                server_name example.com;
                autossl 30;
            }
        }
        "#;
        let dirs = parser::parse_source(src, "test.conf").unwrap();
        let c = build::build_config_with_plugins(
            dirs,
            Path::new("/tmp"),
            Path::new("test.conf"),
            &["autossl".to_string()],
        )
        .unwrap();
        let srv = &c.http.unwrap().servers[0];
        assert_eq!(srv.plugin_directives.len(), 1);
        assert_eq!(srv.plugin_directives[0].name, "autossl");
        assert_eq!(srv.plugin_directives[0].args, vec!["30"]);
        assert!(
            c.warnings
                .iter()
                .all(|w| !w.message.contains("unknown directive `autossl`")),
            "warnings: {:?}",
            c.warnings
        );
    }

    #[test]
    fn unknown_directive_allows_missing_certificate_before_plugins_load() {
        // First pass: directive names are not known yet, but an unknown
        // directive may be supplied by a plugin, so no hard error.
        let dirs = parser::parse_source(
            r#"
            http {
                server {
                    listen 443 ssl;
                    server_name example.com;
                    autossl 30;
                }
            }
            "#,
            "test.conf",
        )
        .unwrap();
        let c = build::build_config(dirs, Path::new("/tmp"), Path::new("test.conf")).unwrap();
        let srv = &c.http.unwrap().servers[0];
        assert!(srv.ssl.is_none());
        assert!(srv.plugin_directives.is_empty());
    }

    #[test]
    fn ssl_listener_without_certificate_and_without_plugins_fails() {
        let dirs = parser::parse_source(
            r#"
            http {
                server {
                    listen 443 ssl;
                    server_name example.com;
                }
            }
            "#,
            "test.conf",
        )
        .unwrap();
        let err = build::build_config(dirs, Path::new("/tmp"), Path::new("test.conf")).unwrap_err();
        assert!(err.message.contains("ssl listener requires"));
    }

    #[test]
    fn location_priority_order_preserved() {
        let c = build(
            r#"
            http { server {
                listen 80;
                location / { }
                location = /exact { }
                location ~ \.php$ { }
                location ^~ /static/ { }
            } }
            "#,
        );
        let locs = &c.http.unwrap().servers[0].locations;
        assert_eq!(locs[0].matcher, LocationMatcher::Prefix);
        assert_eq!(locs[1].matcher, LocationMatcher::Exact);
        assert_eq!(locs[2].matcher, LocationMatcher::Regex);
        assert_eq!(locs[3].matcher, LocationMatcher::PrefixNoRegex);
    }
}
