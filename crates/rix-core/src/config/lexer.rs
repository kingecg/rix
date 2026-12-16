//! nginx configuration lexer.

use crate::config::ConfigError;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    Word(String),
    Semi,
    LBrace,
    RBrace,
}

#[derive(Debug, Clone)]
pub struct Token {
    pub kind: TokenKind,
    pub line: u32,
}

/// Tokenize a configuration source. Handles `#` comments, single/double quoted
/// segments (which may be concatenated with unquoted ones) and backslash escapes.
pub fn tokenize(src: &str, file: &str) -> Result<Vec<Token>, ConfigError> {
    let bytes = src.as_bytes();
    let mut tokens = Vec::new();
    let mut i = 0;
    let mut line = 1u32;

    while i < bytes.len() {
        let c = bytes[i];
        match c {
            b'\n' => {
                line += 1;
                i += 1;
            }
            b' ' | b'\t' | b'\r' => i += 1,
            b'#' => {
                while i < bytes.len() && bytes[i] != b'\n' {
                    i += 1;
                }
            }
            b';' => {
                tokens.push(Token {
                    kind: TokenKind::Semi,
                    line,
                });
                i += 1;
            }
            b'{' => {
                tokens.push(Token {
                    kind: TokenKind::LBrace,
                    line,
                });
                i += 1;
            }
            b'}' => {
                tokens.push(Token {
                    kind: TokenKind::RBrace,
                    line,
                });
                i += 1;
            }
            _ => {
                let start_line = line;
                let mut word = String::new();
                let mut closed = false;
                while i < bytes.len() {
                    let b = bytes[i];
                    match b {
                        b' ' | b'\t' | b'\r' | b'\n' | b';' | b'{' | b'}' | b'#' => {
                            closed = true;
                            break;
                        }
                        b'\'' | b'"' => {
                            let quote = b;
                            i += 1;
                            let mut terminated = false;
                            while i < bytes.len() {
                                let q = bytes[i];
                                if q == b'\n' {
                                    line += 1;
                                }
                                if q == b'\\' && i + 1 < bytes.len() {
                                    let esc = bytes[i + 1];
                                    match esc {
                                        b'n' => word.push('\n'),
                                        b'r' => word.push('\r'),
                                        b't' => word.push('\t'),
                                        b'\\' => word.push('\\'),
                                        b'\'' => word.push('\''),
                                        b'"' => word.push('"'),
                                        other => {
                                            word.push('\\');
                                            word.push(other as char);
                                        }
                                    }
                                    i += 2;
                                    continue;
                                }
                                if q == quote {
                                    terminated = true;
                                    i += 1;
                                    break;
                                }
                                // Preserve UTF-8 sequences.
                                let ch_len = utf8_len(q);
                                let end = (i + ch_len).min(bytes.len());
                                word.push_str(std::str::from_utf8(&bytes[i..end]).unwrap_or(""));
                                i = end;
                            }
                            if !terminated {
                                return Err(ConfigError::new(
                                    file,
                                    start_line,
                                    "unterminated quoted string",
                                ));
                            }
                        }
                        b'\\' if i + 1 < bytes.len() => {
                            let esc = bytes[i + 1];
                            match esc {
                                b'n' => word.push('\n'),
                                b'r' => word.push('\r'),
                                b't' => word.push('\t'),
                                b'\\' => word.push('\\'),
                                b'\'' => word.push('\''),
                                b'"' => word.push('"'),
                                b'$' => {
                                    word.push('\\');
                                    word.push('$');
                                }
                                b'{' | b'}' => {
                                    word.push('\\');
                                    word.push(esc as char);
                                }
                                b' ' | b'\t' => word.push(esc as char),
                                other => {
                                    // Keep unknown escapes verbatim so regexes like
                                    // `\.php$` reach the regex engine intact.
                                    word.push('\\');
                                    word.push(other as char);
                                }
                            }
                            i += 2;
                        }
                        _ => {
                            let ch_len = utf8_len(b);
                            let end = (i + ch_len).min(bytes.len());
                            word.push_str(std::str::from_utf8(&bytes[i..end]).unwrap_or(""));
                            i = end;
                        }
                    }
                    if closed {
                        break;
                    }
                }
                if !word.is_empty() || closed {
                    tokens.push(Token {
                        kind: TokenKind::Word(word),
                        line: start_line,
                    });
                }
            }
        }
    }
    Ok(tokens)
}

fn utf8_len(first: u8) -> usize {
    match first {
        0x00..=0x7F => 1,
        0xC0..=0xDF => 2,
        0xE0..=0xEF => 3,
        0xF0..=0xF7 => 4,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn basic() {
        let toks = tokenize(
            r#"
            # comment
            worker_processes auto;
            http {
                server_name "a b" 'c$d';
            }
            "#,
            "test.conf",
        )
        .unwrap();
        let words: Vec<String> = toks
            .iter()
            .filter_map(|t| match &t.kind {
                TokenKind::Word(w) => Some(w.clone()),
                _ => None,
            })
            .collect();
        assert_eq!(
            words,
            vec![
                "worker_processes",
                "auto",
                "http",
                "server_name",
                "a b",
                "c$d"
            ]
        );
    }

    #[test]
    fn unterminated() {
        let e = tokenize(r#"log_format main "abc;"#, "f.conf").unwrap_err();
        assert_eq!(e.line, 1);
        assert!(e.message.contains("unterminated"));
    }

    #[test]
    fn escaped_quote() {
        let toks = tokenize(r#"add_header X "a\"b";"#, "f.conf").unwrap();
        let last = toks
            .iter()
            .rev()
            .find_map(|t| match &t.kind {
                TokenKind::Word(w) => Some(w.clone()),
                _ => None,
            })
            .unwrap();
        assert_eq!(last, "a\"b");
    }
}
