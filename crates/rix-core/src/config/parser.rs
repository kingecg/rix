//! Directive tree parser with `include` expansion.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::config::lexer::{tokenize, Token, TokenKind};
use crate::config::ConfigError;

#[derive(Debug, Clone)]
pub struct Directive {
    pub name: String,
    pub args: Vec<String>,
    pub block: Option<Vec<Directive>>,
    pub file: Arc<str>,
    pub line: u32,
}

impl Directive {
    pub fn arg(&self, idx: usize) -> Option<&str> {
        self.args.get(idx).map(|s| s.as_str())
    }

    pub fn err(&self, msg: impl Into<String>) -> ConfigError {
        ConfigError::new(self.file.to_string(), self.line, msg)
    }

    pub fn describe(&self) -> String {
        if self.args.is_empty() {
            self.name.clone()
        } else {
            format!("{} {}", self.name, self.args.join(" "))
        }
    }
}

/// Parse a configuration file, expanding `include` recursively.
pub fn parse_file(path: &Path, prefix: &Path) -> Result<Vec<Directive>, ConfigError> {
    let mut visited = HashSet::new();
    parse_file_rec(path, prefix, 0, &mut visited)
}

fn parse_file_rec(
    path: &Path,
    prefix: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> Result<Vec<Directive>, ConfigError> {
    if depth > 16 {
        return Err(ConfigError::new(
            path.display().to_string(),
            0,
            "include nesting too deep",
        ));
    }
    let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
    if !visited.insert(canonical.clone()) {
        return Err(ConfigError::new(
            path.display().to_string(),
            0,
            "recursive include detected",
        ));
    }
    let src = std::fs::read_to_string(path).map_err(|e| {
        ConfigError::new(
            path.display().to_string(),
            0,
            format!("cannot read configuration: {e}"),
        )
    })?;
    let file_name = path.display().to_string();
    let tokens = tokenize(&src, &file_name)?;
    let mut pos = 0usize;
    let mut directives = parse_directives(&tokens, &mut pos, &file_name, true)?;
    if pos < tokens.len() {
        return Err(ConfigError::new(
            &file_name,
            tokens[pos].line,
            "unexpected `}`",
        ));
    }
    expand_includes(&mut directives, prefix, depth, visited)?;
    visited.remove(&canonical);
    Ok(directives)
}

/// Parse a source string without include resolution (used by tests and `-g`).
pub fn parse_source(src: &str, file: &str) -> Result<Vec<Directive>, ConfigError> {
    let tokens = tokenize(src, file)?;
    let mut pos = 0;
    let directives = parse_directives(&tokens, &mut pos, file, true)?;
    if pos < tokens.len() {
        return Err(ConfigError::new(file, tokens[pos].line, "unexpected `}`"));
    }
    Ok(directives)
}

fn parse_directives(
    tokens: &[Token],
    pos: &mut usize,
    file: &str,
    top_level: bool,
) -> Result<Vec<Directive>, ConfigError> {
    let mut out = Vec::new();
    loop {
        if *pos >= tokens.len() {
            if top_level {
                return Ok(out);
            }
            return Err(ConfigError::new(
                file,
                0,
                "unexpected end of file, expecting `}`",
            ));
        }
        if matches!(tokens[*pos].kind, TokenKind::RBrace) {
            if top_level {
                return Err(ConfigError::new(file, tokens[*pos].line, "unexpected `}`"));
            }
            *pos += 1;
            return Ok(out);
        }

        let line = tokens[*pos].line;
        let mut words: Vec<String> = Vec::new();
        loop {
            if *pos >= tokens.len() {
                if words.is_empty() {
                    return Ok(out);
                }
                return Err(ConfigError::new(
                    file,
                    line,
                    format!(
                        "unexpected end of file, expecting `;` after `{}`",
                        words.join(" ")
                    ),
                ));
            }
            let tok = &tokens[*pos];
            match &tok.kind {
                TokenKind::Word(w) => {
                    words.push(w.clone());
                    *pos += 1;
                }
                TokenKind::Semi => {
                    *pos += 1;
                    if words.is_empty() {
                        return Err(ConfigError::new(file, tok.line, "unexpected `;`"));
                    }
                    let name = words.remove(0);
                    out.push(Directive {
                        name,
                        args: words,
                        block: None,
                        file: Arc::from(file),
                        line,
                    });
                    break;
                }
                TokenKind::LBrace => {
                    *pos += 1;
                    if words.is_empty() {
                        return Err(ConfigError::new(file, tok.line, "unexpected `{`"));
                    }
                    let name = words.remove(0);
                    let block = parse_directives(tokens, pos, file, false)?;
                    out.push(Directive {
                        name,
                        args: words,
                        block: Some(block),
                        file: Arc::from(file),
                        line,
                    });
                    break;
                }
                TokenKind::RBrace => {
                    return Err(ConfigError::new(
                        file,
                        tok.line,
                        format!("unexpected `}}`, expecting `;` after `{}`", words.join(" ")),
                    ));
                }
            }
        }
    }
}

fn expand_includes(
    directives: &mut Vec<Directive>,
    prefix: &Path,
    depth: usize,
    visited: &mut HashSet<PathBuf>,
) -> Result<(), ConfigError> {
    let mut i = 0;
    while i < directives.len() {
        if directives[i].name == "include" && directives[i].block.is_none() {
            let d = directives.remove(i);
            if d.args.is_empty() {
                return Err(d.err("include requires a path"));
            }
            let mut included = Vec::new();
            for pattern in &d.args {
                if pattern.contains('$') {
                    return Err(d.err("variables are not supported in include paths"));
                }
                let full = if Path::new(pattern).is_absolute() {
                    PathBuf::from(pattern)
                } else {
                    prefix.join(pattern)
                };
                let pattern_str = full.to_string_lossy().to_string();
                let has_meta = pattern_str.contains('*')
                    || pattern_str.contains('?')
                    || pattern_str.contains('[');
                if !has_meta {
                    included.extend(parse_file_rec(&full, prefix, depth + 1, visited)?);
                    continue;
                }
                let paths = glob::glob(&pattern_str)
                    .map_err(|e| d.err(format!("invalid include pattern `{pattern}`: {e}")))?;
                let mut matched: Vec<PathBuf> = paths.filter_map(|p| p.ok()).collect();
                matched.sort();
                for p in matched {
                    included.extend(parse_file_rec(&p, prefix, depth + 1, visited)?);
                }
            }
            let inserted = included.len();
            for (off, item) in included.into_iter().enumerate() {
                directives.insert(i + off, item);
            }
            i += inserted;
            continue;
        }
        if let Some(block) = directives[i].block.as_mut() {
            // Recurse into nested blocks (e.g. include inside http/server).
            let mut nested = std::mem::take(block);
            expand_includes(&mut nested, prefix, depth + 1, visited)?;
            directives[i].block = Some(nested);
        }
        i += 1;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nested_blocks() {
        let d = parse_source(
            r#"
            http {
              server {
                listen 8080;
                location / {
                  root /tmp;
                }
              }
            }
            "#,
            "t.conf",
        )
        .unwrap();
        assert_eq!(d.len(), 1);
        let http = &d[0];
        assert_eq!(http.name, "http");
        let server = &http.block.as_ref().unwrap()[0];
        assert_eq!(server.name, "server");
        let loc = &server.block.as_ref().unwrap()[1];
        assert_eq!(loc.name, "location");
        assert_eq!(loc.args, vec!["/"]);
    }

    #[test]
    fn missing_semicolon() {
        let e = parse_source("worker_processes auto\n", "t.conf").unwrap_err();
        assert!(e.message.contains("expecting"));
    }

    #[test]
    fn stray_brace() {
        assert!(parse_source("}", "t.conf").is_err());
    }
}
