//! `Set-Cookie` parsing/serialization and nginx-style cookie rewriting
//! (`proxy_cookie_domain`, `proxy_cookie_path`, `proxy_cookie_flags`).

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SetCookie {
    pub name: String,
    pub value: String,
    /// Attributes in original order, name preserved (`Path`, `HttpOnly`, ...).
    pub attrs: Vec<(String, Option<String>)>,
}

impl SetCookie {
    pub fn parse(raw: &str) -> Option<Self> {
        let mut it = raw.split(';');
        let first = it.next()?.trim();
        let (name, value) = first.split_once('=')?;
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        let mut attrs = Vec::new();
        for part in it {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            match part.split_once('=') {
                Some((k, v)) => attrs.push((k.trim().to_string(), Some(v.trim().to_string()))),
                None => attrs.push((part.to_string(), None)),
            }
        }
        Some(SetCookie {
            name: name.to_string(),
            value: value.trim().to_string(),
            attrs,
        })
    }

    pub fn serialize(&self) -> String {
        let mut out = String::with_capacity(64 + self.value.len());
        out.push_str(&self.name);
        out.push('=');
        out.push_str(&self.value);
        for (k, v) in &self.attrs {
            out.push_str("; ");
            out.push_str(k);
            if let Some(v) = v {
                out.push('=');
                out.push_str(v);
            }
        }
        out
    }

    pub fn attr(&self, name: &str) -> Option<Option<&str>> {
        self.attrs
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_deref())
    }

    pub fn set_attr(&mut self, name: &str, value: Option<&str>) {
        if let Some(slot) = self
            .attrs
            .iter_mut()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
        {
            slot.0 = name.to_string();
            slot.1 = value.map(|v| v.to_string());
        } else {
            self.attrs
                .push((name.to_string(), value.map(|v| v.to_string())));
        }
    }

    pub fn remove_attr(&mut self, name: &str) {
        self.attrs.retain(|(k, _)| !k.eq_ignore_ascii_case(name));
    }
}

/// Rewrite the `Domain` attribute by suffix replacement.
pub fn rewrite_domain(cookie: &mut SetCookie, from: &str, to: &str) {
    let Some(Some(domain)) = cookie.attr("Domain").map(|v| v.map(str::to_string)) else {
        return;
    };
    let d = domain.trim_start_matches('.').to_ascii_lowercase();
    let f = from.trim_start_matches('.').to_ascii_lowercase();
    if f.is_empty() {
        return;
    }
    let new_domain = if d == f {
        Some(to.to_string())
    } else if d.ends_with(&f) {
        let head = &d[..d.len() - f.len()];
        if head.ends_with('.') {
            Some(format!("{}{}", head, to))
        } else {
            None
        }
    } else {
        None
    };
    if let Some(nd) = new_domain {
        cookie.set_attr("Domain", Some(&nd));
    }
}

/// Rewrite the `Path` attribute by prefix replacement (nginx semantics).
pub fn rewrite_path(cookie: &mut SetCookie, from: &str, to: &str) {
    let Some(Some(path)) = cookie.attr("Path").map(|v| v.map(str::to_string)) else {
        return;
    };
    if !from.is_empty() && path.starts_with(from) {
        let rest = &path[from.len()..];
        let mut np = String::from(to);
        if !np.ends_with('/') && rest.starts_with('/') {
            // keep as-is; config usually supplies the trailing slash
        }
        np.push_str(rest);
        cookie.set_attr("Path", Some(&np));
    }
}

/// Add flags (`Secure`, `HttpOnly`, `SameSite=Strict`, ...) if absent.
pub fn add_flags(cookie: &mut SetCookie, flags: &[String]) {
    for f in flags {
        let (name, value) = match f.split_once('=') {
            Some((k, v)) => (k.trim(), Some(v.trim())),
            None => (f.trim(), None),
        };
        if name.is_empty() {
            continue;
        }
        if cookie.attr(name).is_none() {
            cookie.set_attr(name, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_and_serialize() {
        let c = SetCookie::parse("sid=abc123; Path=/app; HttpOnly; SameSite=Lax").unwrap();
        assert_eq!(c.name, "sid");
        assert_eq!(c.value, "abc123");
        assert_eq!(c.attr("path"), Some(Some("/app")));
        let s = c.serialize();
        assert!(s.starts_with("sid=abc123; Path=/app"));
        assert!(s.contains("HttpOnly"));
    }

    #[test]
    fn domain_rewrite() {
        let mut c = SetCookie::parse("a=1; Domain=.example.com; Path=/").unwrap();
        rewrite_domain(&mut c, "example.com", "example.org");
        assert_eq!(c.attr("domain"), Some(Some("example.org")));

        let mut c = SetCookie::parse("a=1; Domain=api.example.com").unwrap();
        rewrite_domain(&mut c, "example.com", "example.org");
        assert_eq!(c.attr("domain"), Some(Some("api.example.org")));

        let mut c = SetCookie::parse("a=1; Domain=other.com").unwrap();
        rewrite_domain(&mut c, "example.com", "example.org");
        assert_eq!(c.attr("domain"), Some(Some("other.com")));
    }

    #[test]
    fn path_rewrite_and_flags() {
        let mut c = SetCookie::parse("a=1; Path=/proxy/x").unwrap();
        rewrite_path(&mut c, "/proxy", "");
        assert_eq!(c.attr("path"), Some(Some("/x")));

        let mut c = SetCookie::parse("a=1").unwrap();
        add_flags(&mut c, &["Secure".into(), "SameSite=Lax".into()]);
        assert_eq!(c.attr("secure"), Some(None));
        assert_eq!(c.attr("samesite"), Some(Some("Lax")));
    }
}
