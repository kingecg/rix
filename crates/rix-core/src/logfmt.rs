//! `log_format` compilation and rendering.

use crate::vars::VarSource;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Segment {
    Lit(String),
    Var(String),
}

#[derive(Debug, Clone)]
pub struct LogFormat {
    pub name: String,
    pub segments: Vec<Segment>,
    pub json: bool,
}

impl LogFormat {
    pub fn compile(name: &str, fmt: &str, json: bool) -> Self {
        let mut segments = Vec::new();
        let bytes = fmt.as_bytes();
        let mut lit = String::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] != b'$' {
                lit.push(bytes[i] as char);
                i += 1;
                continue;
            }
            if i + 1 >= bytes.len() {
                lit.push('$');
                break;
            }
            let braced = bytes[i + 1] == b'{';
            let start = if braced { i + 2 } else { i + 1 };
            let mut j = start;
            while j < bytes.len()
                && ((braced && bytes[j] != b'}')
                    || (!braced && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_')))
            {
                j += 1;
            }
            let name = if braced {
                if j >= bytes.len() {
                    lit.push_str(&fmt[i..]);
                    break;
                }
                &fmt[start..j]
            } else {
                &fmt[start..j]
            };
            if name.is_empty() {
                lit.push('$');
                i += 1;
                continue;
            }
            if !lit.is_empty() {
                segments.push(Segment::Lit(std::mem::take(&mut lit)));
            }
            segments.push(Segment::Var(name.to_string()));
            i = if braced { j + 1 } else { j };
        }
        if !lit.is_empty() {
            segments.push(Segment::Lit(lit));
        }
        LogFormat {
            name: name.to_string(),
            segments,
            json,
        }
    }

    /// Default nginx `combined` format.
    pub fn combined() -> Self {
        Self::compile(
            "combined",
            r#"$remote_addr - $remote_user [$time_local] "$request" $status $body_bytes_sent "$http_referer" "$http_user_agent""#,
            false,
        )
    }

    pub fn render(&self, src: &dyn VarSource) -> String {
        let mut out = String::with_capacity(160);
        self.render_into(src, &mut out);
        out
    }

    pub fn render_into(&self, src: &dyn VarSource, out: &mut String) {
        for seg in &self.segments {
            match seg {
                Segment::Lit(s) => out.push_str(s),
                Segment::Var(name) => {
                    if let Some(v) = src.var_get(name) {
                        if self.json {
                            push_json_escaped(out, &v);
                        } else {
                            out.push_str(&v);
                        }
                    }
                }
            }
        }
    }
}

fn push_json_escaped(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    struct S(HashMap<&'static str, &'static str>);
    impl VarSource for S {
        fn var_get(&self, name: &str) -> Option<String> {
            self.0.get(name).map(|v| v.to_string())
        }
    }

    #[test]
    fn compile_and_render() {
        let f = LogFormat::compile(
            "main",
            r#"$remote_addr "$request" $status ${body_bytes_sent}"#,
            false,
        );
        let src = S(HashMap::from([
            ("remote_addr", "127.0.0.1"),
            ("request", "GET / HTTP/1.1"),
            ("status", "200"),
            ("body_bytes_sent", "12"),
        ]));
        assert_eq!(f.render(&src), r#"127.0.0.1 "GET / HTTP/1.1" 200 12"#);
    }

    #[test]
    fn json_escape() {
        let f = LogFormat::compile("j", "$http_user_agent", true);
        let src = S(HashMap::from([("http_user_agent", "a\"b\\c")]));
        assert_eq!(f.render(&src), r#"a\"b\\c"#);
    }
}
