//! nginx-style variable expansion (`$name`, `${name}`).

pub trait VarSource {
    /// Return `None` for unknown variables (rendered as empty text, like nginx).
    fn var_get(&self, name: &str) -> Option<String>;
}

fn is_var_char(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

/// Expand a template containing `$var` / `${var}` references.
pub fn expand(template: &str, src: &dyn VarSource) -> String {
    let mut out = String::with_capacity(template.len() + 32);
    expand_into(template, src, &mut out);
    out
}

pub fn expand_into(template: &str, src: &dyn VarSource, out: &mut String) {
    let bytes = template.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            let start = i;
            while i < bytes.len() && bytes[i] != b'$' {
                i += 1;
            }
            out.push_str(&template[start..i]);
            continue;
        }
        // `$` at end of template is a literal
        if i + 1 >= bytes.len() {
            out.push('$');
            break;
        }
        let braced = bytes[i + 1] == b'{';
        let name_start = if braced { i + 2 } else { i + 1 };
        let mut j = name_start;
        while j < bytes.len() && (braced && bytes[j] != b'}' || !braced && is_var_char(bytes[j])) {
            j += 1;
        }
        if braced {
            if j >= bytes.len() {
                // unterminated `${`
                out.push_str(&template[i..]);
                break;
            }
            let name = &template[name_start..j];
            if let Some(v) = src.var_get(name) {
                out.push_str(&v);
            }
            i = j + 1;
        } else {
            let name = &template[name_start..j];
            if name.is_empty() {
                out.push('$');
                i += 1;
            } else {
                if let Some(v) = src.var_get(name) {
                    out.push_str(&v);
                }
                i = j;
            }
        }
    }
}

/// True when the template contains at least one variable reference.
pub fn has_vars(s: &str) -> bool {
    s.as_bytes().contains(&b'$')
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

    fn src() -> S {
        S(HashMap::from([
            ("host", "example.com"),
            ("request_uri", "/a?b=1"),
            ("empty", ""),
        ]))
    }

    #[test]
    fn expands() {
        assert_eq!(expand("$host/x", &src()), "example.com/x");
        assert_eq!(expand("${host}-$missing", &src()), "example.com-");
        assert_eq!(expand("a$", &src()), "a$");
        assert_eq!(expand("cost $ 5", &src()), "cost $ 5");
        assert_eq!(expand("$empty/x", &src()), "/x");
        assert_eq!(expand("$host$request_uri", &src()), "example.com/a?b=1");
    }
}
