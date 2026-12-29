//! Markdown source -> small JSON node tree for the panel (04-04).
//!
//! Agent text is hostile input: parsing and the http/https link
//! allowlist happen here, host-side, so the panel only ever receives
//! inert nodes ({t, c, text?, href?}) and builds DOM with
//! createElement/textContent. Raw HTML becomes literal text, images
//! become their alt text, and any non-http(s) link degrades to its
//! link text as plain (non-clickable) text.

use pulldown_cmark::{Event, Options, Parser, Tag};

/// Node types the panel builder knows; anything else never appears.
#[cfg(test)]
pub const NODE_TYPES: &[&str] = &[
    "root",
    "p",
    "strong",
    "em",
    "ul",
    "ol",
    "li",
    "code",
    "pre",
    "a",
    "h1",
    "h2",
    "h3",
    "table",
    "tr",
    "th",
    "td",
    "blockquote",
    "text",
];

const MAX_DEPTH: usize = 200;

/// Only absolute http/https URLs with a host may become links.
/// The `://` form is required so `https:opaque` tricks stay literal.
fn link_allowed(dest: &str) -> bool {
    match url::Url::parse(dest) {
        Ok(u) => {
            (u.scheme() == "http" || u.scheme() == "https")
                && u.host_str().is_some_and(|h| !h.is_empty())
                && dest.contains("://")
        }
        Err(_) => false,
    }
}

#[derive(Default)]
struct Builder {
    t: String,
    href: Option<String>,
    lang: Option<String>,
    start: Option<u64>,
    head_row: bool,
    text: String,
    children: Vec<serde_json::Value>,
}

fn text_node(s: &str) -> serde_json::Value {
    serde_json::json!({"t": "text", "text": s, "c": []})
}

pub(crate) fn plain_text_of(v: &serde_json::Value) -> String {
    let mut out = String::new();
    if let Some(t) = v.get("text").and_then(|t| t.as_str())
        && v.get("t").and_then(|t| t.as_str()) == Some("text")
    {
        out.push_str(t);
    }
    if let Some(c) = v.get("c").and_then(|c| c.as_array()) {
        for child in c {
            out.push_str(&plain_text_of(child));
        }
    }
    if let Some(t) = v.get("text").and_then(|t| t.as_str())
        && v.get("t").and_then(|t| t.as_str()) == Some("code")
    {
        out.push_str(t);
    }
    out
}

fn push_child(children: &mut Vec<serde_json::Value>, v: serde_json::Value) {
    // Merge adjacent text nodes so streaming re-parses stay small.
    if v.get("t").and_then(|t| t.as_str()) == Some("text")
        && let Some(last) = children.last_mut()
        && last.get("t").and_then(|t| t.as_str()) == Some("text")
        && let Some(existing) = last
            .get("text")
            .and_then(|t| t.as_str())
            .map(str::to_string)
        && let Some(b) = v.get("text").and_then(|t| t.as_str()).map(str::to_string)
    {
        last["text"] = serde_json::Value::String(format!("{existing}{b}"));
        return;
    }
    children.push(v);
}

/// Convert a finished builder to a node absorbed by its parent.
/// Transparent ("span") and literal builders flatten to children/text.
fn finish(b: Builder, out: &mut Vec<serde_json::Value>) {
    match b.t.as_str() {
        "span" => {
            for c in b.children {
                push_child(out, c);
            }
        }
        "literal" | "imgalt" => {
            let text: String = b.children.iter().map(plain_text_of).collect();
            if !text.is_empty() {
                let mut all = text.clone();
                all.push_str(&b.text);
                push_child(out, text_node(&all));
            }
        }
        "pre" => {
            let raw: String = b.children.iter().map(plain_text_of).collect();
            let mut node = serde_json::json!({
                "t": "pre", "text": raw, "c": b.children,
            });
            if let Some(lang) = b.lang {
                node["lang"] = serde_json::Value::String(lang);
            }
            out.push(node);
        }
        _ => {
            let mut node = serde_json::json!({"t": b.t, "c": b.children});
            if let Some(href) = b.href {
                node["href"] = serde_json::Value::String(href);
            }
            if let Some(start) = b.start {
                node["start"] = serde_json::json!(start);
            }
            out.push(node);
        }
    }
}

fn start_builder(tag: &Tag<'_>) -> Builder {
    let mut b = Builder::default();
    b.t = match tag {
        Tag::Paragraph => "p".into(),
        Tag::Heading { level, .. } => match level {
            pulldown_cmark::HeadingLevel::H1 => "h1".into(),
            pulldown_cmark::HeadingLevel::H2 => "h2".into(),
            pulldown_cmark::HeadingLevel::H3 => "h3".into(),
            _ => "literal".into(),
        },
        Tag::BlockQuote(_) => "blockquote".into(),
        Tag::CodeBlock(kind) => {
            b.t = "pre".into();
            if let pulldown_cmark::CodeBlockKind::Fenced(info) = kind {
                let lang = info.split_whitespace().next().unwrap_or("");
                if !lang.is_empty() {
                    b.lang = Some(lang.to_string());
                }
            }
            "pre".into()
        }
        Tag::List(start) => {
            b.t = if start.is_some() {
                "ol".into()
            } else {
                "ul".into()
            };
            b.start = *start;
            b.t.clone()
        }
        Tag::Item => "li".into(),
        Tag::FootnoteDefinition(_) => "span".into(),
        Tag::Table(_) => "table".into(),
        Tag::TableHead => {
            b.head_row = true;
            "tr".into()
        }
        Tag::TableRow => "tr".into(),
        Tag::TableCell => "td".into(), // fixed up against the row below
        Tag::Emphasis => "em".into(),
        Tag::Strong => "strong".into(),
        Tag::Strikethrough => "span".into(),
        Tag::Link { dest_url, .. } => {
            if link_allowed(dest_url) {
                b.t = "a".into();
                b.href = Some(dest_url.to_string());
                "a".into()
            } else {
                "literal".into()
            }
        }
        Tag::Image { .. } => "imgalt".into(),
        _ => "span".into(),
    };
    b
}

/// Parse Markdown into the node tree. Never panics on hostile input:
/// depth is capped and unmatched ends are ignored.
pub fn markdown_to_nodes(source: &str) -> serde_json::Value {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_TABLES);
    let parser = Parser::new_ext(source, opts);
    let mut stack: Vec<Builder> = vec![Builder {
        t: "root".into(),
        ..Default::default()
    }];
    let mut skipped: usize = 0;
    for event in parser {
        match event {
            Event::Start(tag) => {
                if stack.len() >= MAX_DEPTH {
                    skipped += 1;
                    continue;
                }
                let mut b = start_builder(&tag);
                if matches!(tag, Tag::TableCell) && stack.last().is_some_and(|p| p.head_row) {
                    b.t = "th".into();
                }
                stack.push(b);
            }
            Event::End(_) => {
                if skipped > 0 {
                    skipped -= 1;
                    continue;
                }
                if stack.len() <= 1 {
                    continue;
                }
                let b = stack.pop().expect("stack checked");
                let parent = stack.last_mut().expect("root remains");
                finish(b, &mut parent.children);
            }
            Event::Text(s) => {
                if let Some(top) = stack.last_mut() {
                    push_child(&mut top.children, text_node(&s));
                }
            }
            Event::Code(s) => {
                if let Some(top) = stack.last_mut() {
                    top.children
                        .push(serde_json::json!({"t": "code", "text": s.as_ref(), "c": []}));
                }
            }
            Event::Html(s) | Event::InlineHtml(s) => {
                if let Some(top) = stack.last_mut() {
                    push_child(&mut top.children, text_node(&s));
                }
            }
            Event::SoftBreak => {
                if let Some(top) = stack.last_mut() {
                    push_child(&mut top.children, text_node(" "));
                }
            }
            Event::HardBreak => {
                if let Some(top) = stack.last_mut() {
                    push_child(&mut top.children, text_node("\n"));
                }
            }
            Event::Rule => {
                if let Some(top) = stack.last_mut() {
                    top.children
                        .push(serde_json::json!({"t": "p", "c": [text_node("---")]}));
                }
            }
            Event::FootnoteReference(_) => {}
            Event::TaskListMarker(_) => {}
            Event::InlineMath(s) | Event::DisplayMath(s) => {
                if let Some(top) = stack.last_mut() {
                    push_child(&mut top.children, text_node(&s));
                }
            }
        }
    }
    while stack.len() > 1 {
        let b = stack.pop().expect("stack checked");
        let parent = stack.last_mut().expect("root remains");
        finish(b, &mut parent.children);
    }
    let root = stack.pop().expect("root remains");
    serde_json::json!({"t": "root", "c": root.children})
}

#[cfg(test)]
mod tests {
    use super::*;

    fn types(v: &serde_json::Value, out: &mut Vec<String>) {
        if let Some(t) = v.get("t").and_then(|t| t.as_str()) {
            out.push(t.to_string());
        }
        if let Some(c) = v.get("c").and_then(|c| c.as_array()) {
            for child in c {
                types(child, out);
            }
        }
    }

    fn all_types(src: &str) -> Vec<String> {
        let mut out = Vec::new();
        types(&markdown_to_nodes(src), &mut out);
        out
    }

    fn text_of(src: &str) -> String {
        plain_text_of(&markdown_to_nodes(src))
    }

    fn find_hrefs(v: &serde_json::Value, out: &mut Vec<String>) {
        if let Some(h) = v.get("href").and_then(|h| h.as_str()) {
            out.push(h.to_string());
        }
        if let Some(c) = v.get("c").and_then(|c| c.as_array()) {
            for child in c {
                find_hrefs(child, out);
            }
        }
    }

    #[test]
    fn subset_round_trip() {
        let nodes = markdown_to_nodes(
            "# Title\n\nSome **bold** and *em* and `code`.\n\n- one\n- two\n\n1. first\n2. second",
        );
        let t = all_types(
            "# Title\n\nSome **bold** and *em* and `code`.\n\n- one\n- two\n\n1. first\n2. second",
        );
        for want in ["h1", "p", "strong", "em", "code", "ul", "li", "ol"] {
            assert!(t.contains(&want.to_string()), "missing {want} in {t:?}");
        }
        assert_eq!(nodes["t"], "root");
        assert!(text_of("Some **bold** text").contains("bold"));
    }

    #[test]
    fn fenced_code_and_table() {
        let src = "```rust\nlet x = 1 < 2;\n```\n\n| A | B |\n|---|---|\n| 1 | 2 |";
        let t = all_types(src);
        for want in ["pre", "table", "tr", "th", "td"] {
            assert!(t.contains(&want.to_string()), "missing {want} in {t:?}");
        }
        assert!(text_of(src).contains("let x = 1 < 2;"));
        // Ragged row: parser pads/truncates; test only that it renders.
        let ragged = "| A | B |\n|---|---|\n| only |\n| 1 | 2 | 3 |";
        let rt = all_types(ragged);
        assert!(rt.contains(&"table".to_string()));
    }

    #[test]
    fn raw_html_is_literal_text() {
        let src = "hi <script>alert(1)</script> <img src=x onerror=alert(1)> end";
        let nodes = markdown_to_nodes(src);
        let mut hrefs = Vec::new();
        find_hrefs(&nodes, &mut hrefs);
        assert!(hrefs.is_empty());
        let text = text_of(src);
        assert!(text.contains("<script>alert(1)</script>"), "{text}");
        assert!(text.contains("onerror=alert(1)"), "{text}");
        for ty in all_types(src) {
            assert!(NODE_TYPES.contains(&ty.as_str()), "bad node type {ty}");
        }
    }

    #[test]
    fn image_renders_alt_only() {
        let src = "![alt words](https://evil.example/x.png) after";
        let t = all_types(src);
        assert!(!t.iter().any(|x| x == "a"), "{t:?}");
        assert!(!t.iter().any(|x| x.contains("img")), "{t:?}");
        assert!(text_of(src).contains("alt words"));
        assert!(!text_of(src).contains("evil.example"));
    }

    #[test]
    fn bad_schemes_never_become_links() {
        for src in [
            "[x](javascript:alert(1))",
            "[x](data:text/html;base64,PHNjcmlwdD4=)",
            "[x](vbscript:msgbox)",
            "[x](file:///etc/passwd)",
            "[x](//evil.example/phish)",
            "[x](mailto:a@b.example)",
            "[x](/relative/path)",
            "[x](#frag)",
            "[x](https:missing-slashes)",
            "[x](java\tscript:alert(1))",
        ] {
            let nodes = markdown_to_nodes(src);
            let mut hrefs = Vec::new();
            find_hrefs(&nodes, &mut hrefs);
            assert!(hrefs.is_empty(), "{src} -> {hrefs:?}");
            assert!(text_of(src).contains('x'), "{src} keeps link text");
        }
    }

    #[test]
    fn http_links_become_anchors() {
        for src in ["[x](http://example.com/a?b=1)", "[x](https://example.com/)"] {
            let nodes = markdown_to_nodes(src);
            let mut hrefs = Vec::new();
            find_hrefs(&nodes, &mut hrefs);
            assert_eq!(hrefs.len(), 1, "{src} -> {hrefs:?}");
        }
    }

    #[test]
    fn headings_beyond_h3_are_literal() {
        let t = all_types("#### deep heading");
        assert!(
            !t.iter().any(|x| x == "h4" || x == "h5" || x == "h6"),
            "{t:?}"
        );
        assert!(text_of("#### deep heading").contains("deep heading"));
        for ty in all_types("## ok\n\n### also ok") {
            assert!(NODE_TYPES.contains(&ty.as_str()), "bad node type {ty}");
        }
    }

    #[test]
    fn empty_and_unterminated_do_not_panic() {
        assert_eq!(markdown_to_nodes("")["c"].as_array().unwrap().len(), 0);
        let _ = markdown_to_nodes("```\nunterminated fence");
        let _ = markdown_to_nodes("`unterminated code span");
        let _ = markdown_to_nodes("**unterminated bold");
        assert!(text_of("`unterminated").contains("unterminated"));
    }

    #[test]
    fn hostile_corpus_stays_in_node_set() {
        let corpus = [
            "<script>alert(1)</script>",
            "[click](javascript:alert(document.cookie))",
            "![x](data:image/svg+xml,<svg onload=alert(1)>)",
            "<iframe src=javascript:alert(1)>",
            "<a href=\"javascript:alert(1)\">x</a>",
            "[x](JaVaScRiPt:alert(1))",
            "[x](java%0ascript:alert(1))",
            "[[[[[[[[deep]]]]]]]]",
            "<math><mtext><script>alert(1)</script>",
            "[x](https://example.com\" onclick=\"alert(1))",
            "***a*** ___b___ ~~c~~",
            "<details open ontoggle=alert(1)>x</details>",
            "| <script>a</script> |\n|---|\n| <img src=x onerror=alert(1)> |",
            "```html\n<script>alert(1)</script>\n```",
            "[![alt](https://e.example/i.png)](javascript:alert(1))",
        ];
        for src in corpus {
            let nodes = markdown_to_nodes(src);
            for ty in all_types(src) {
                assert!(
                    NODE_TYPES.contains(&ty.as_str()),
                    "{src:?} produced node type {ty}"
                );
            }
            let mut hrefs = Vec::new();
            find_hrefs(&nodes, &mut hrefs);
            for h in &hrefs {
                assert!(
                    h.starts_with("http://") || h.starts_with("https://"),
                    "{src:?} -> href {h}"
                );
            }
        }
    }

    #[test]
    fn deep_nesting_does_not_overflow() {
        let src = "> ".repeat(5000) + "deep";
        let _ = markdown_to_nodes(&src);
        let src2 = "*".repeat(20000) + "x" + &"*".repeat(20000);
        let _ = markdown_to_nodes(&src2);
    }
}
