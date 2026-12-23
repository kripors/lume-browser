use url::{Host, Url};

const SEARCH_BASE: &str = "https://duckduckgo.com/";

fn search_url(input: &str) -> String {
    Url::parse_with_params(SEARCH_BASE, [("q", input)])
        .map(|u| u.to_string())
        .unwrap_or_else(|_| SEARCH_BASE.to_string())
}

/// D-10: scheme / localhost / IP / dotted host => URL; otherwise DuckDuckGo search.
pub fn resolve_input(input: &str) -> String {
    let input = input.trim();
    if input.is_empty() || input.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return search_url(input);
    }

    let lower = input.to_ascii_lowercase();
    if lower.starts_with("http:") || lower.starts_with("https:") || lower.starts_with("file:") {
        if let Ok(url) = Url::parse(input)
            && (url.host().is_some() || url.scheme() == "file")
        {
            return url.to_string();
        }
        return search_url(input);
    }
    if input.contains("://") {
        return search_url(input);
    }

    // Scheme-less candidate: let the url crate parse `https://{input}`.
    if let Ok(url) = Url::parse(&format!("https://{input}")) {
        let host_ok = match url.host() {
            Some(Host::Ipv4(_)) | Some(Host::Ipv6(_)) => true,
            Some(Host::Domain(d)) => {
                d == "localhost"
                    || (d.contains('.')
                        && d.split('.')
                            .all(|label| !label.is_empty() && label.len() <= 63))
            }
            None => false,
        };
        if host_ok {
            return url.to_string();
        }
    }
    search_url(input)
}

/// D-11: unfocused display strips `https://` and a leading `www.`.
pub fn display_url(url: &str) -> String {
    let Ok(parsed) = Url::parse(url) else {
        return url.to_string();
    };
    let s = parsed.to_string();
    let rest = if let Some(r) = s.strip_prefix("https://") {
        r
    } else {
        return s;
    };
    rest.strip_prefix("www.").unwrap_or(rest).to_string()
}

/// D-12: secure iff HTTPS.
pub fn is_secure(url: &str) -> bool {
    Url::parse(url)
        .map(|u| u.scheme() == "https")
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn search_query(url: &str) -> Option<String> {
        Url::parse(url)
            .ok()?
            .query_pairs()
            .find(|(k, _)| k == "q")
            .map(|(_, v)| v.into_owned())
    }

    #[test]
    fn table() {
        let cases: &[(&str, &str)] = &[
            ("https://example.com/path", "https://example.com/path"), // scheme kept
            ("http://example.com", "http://example.com/"),
            ("file:///tmp/x.html", "file:///tmp/x.html"),
            ("example.com", "https://example.com/"),
            ("sub.example.co.uk/a?b=c", "https://sub.example.co.uk/a?b=c"),
            ("localhost", "https://localhost/"),
            ("localhost:3000/dev", "https://localhost:3000/dev"),
            ("127.0.0.1:8080", "https://127.0.0.1:8080/"),
            ("192.168.1.1", "https://192.168.1.1/"),
            ("[::1]:8080", "https://[::1]:8080/"),
            ("foo.local", "https://foo.local/"),
            ("EXAMPLE.COM", "https://example.com/"),
        ];
        for (input, expected) in cases {
            assert_eq!(resolve_input(input), *expected, "input={input}");
        }
    }

    #[test]
    fn searches() {
        for input in [
            "hello",
            "rust lang",
            "what is 2+2?",
            "javascript:void(0)",
            "ftp://example.com/x",
            "example .com",
            "",
        ] {
            let out = resolve_input(input);
            assert!(out.starts_with(SEARCH_BASE), "{input} -> {out}");
            assert_eq!(
                search_query(&out).as_deref(),
                Some(input.trim()),
                "{input} -> {out}"
            );
        }
        // Percent-encoding: special chars must not break out of the q param.
        let out = resolve_input("a&b=c d");
        assert_eq!(search_query(&out).as_deref(), Some("a&b=c d"));
        assert!(Url::parse(&out).unwrap().query() == Some("q=a%26b%3Dc+d"));
    }

    #[test]
    fn display() {
        assert_eq!(display_url("https://www.example.com/a"), "example.com/a");
        assert_eq!(display_url("https://example.com/a"), "example.com/a");
        assert_eq!(display_url("http://example.com/a"), "http://example.com/a");
        assert_eq!(
            display_url("https://www2.example.com/"),
            "www2.example.com/"
        );
        assert_eq!(display_url("not a url"), "not a url");
    }

    #[test]
    fn secure() {
        assert!(is_secure("https://example.com"));
        assert!(!is_secure("http://example.com"));
        assert!(!is_secure("file:///tmp/x"));
        assert!(!is_secure("junk"));
    }
}
