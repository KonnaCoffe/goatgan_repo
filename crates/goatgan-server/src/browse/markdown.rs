//! Repository introductions (`settings.page`) to HTML. Raw HTML in the
//! Markdown is shown as text, and links keep only safe targets, so a page
//! cannot run script in a reader's browser (the browse page's CSP is a
//! second line).

use pulldown_cmark::{CowStr, Event, Options, Parser, Tag};

/// Whether a link may go where `url` says: relative, `#…`, `http(s)` or `mailto`.
fn safe_url(url: &str) -> bool {
    let scheme_end = url.find([':', '/', '?', '#']);
    match scheme_end {
        Some(i) if url.as_bytes()[i] == b':' => {
            let scheme = url[..i].to_ascii_lowercase();
            matches!(scheme.as_str(), "http" | "https" | "mailto")
        }
        _ => true,
    }
}

fn fix(url: CowStr<'_>) -> CowStr<'_> {
    if safe_url(url.trim()) {
        url
    } else {
        CowStr::Borrowed("#")
    }
}

pub fn to_html(md: &str) -> String {
    let opts = Options::ENABLE_TABLES
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES;
    let events = Parser::new_ext(md, opts).map(|e| match e {
        Event::Html(h) | Event::InlineHtml(h) => Event::Text(h),
        Event::Start(Tag::Link {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Link {
            link_type,
            dest_url: fix(dest_url),
            title,
            id,
        }),
        Event::Start(Tag::Image {
            link_type,
            dest_url,
            title,
            id,
        }) => Event::Start(Tag::Image {
            link_type,
            dest_url: fix(dest_url),
            title,
            id,
        }),
        e => e,
    });
    let mut out = String::new();
    pulldown_cmark::html::push_html(&mut out, events);
    out
}

#[cfg(test)]
mod tests {
    use super::to_html;

    #[test]
    fn renders_markdown() {
        let h = to_html("# Hi\n\n*a* `b`\n\n| x |\n|---|\n| 1 |\n");
        assert!(h.contains("<h1>Hi</h1>"), "{h}");
        assert!(h.contains("<em>a</em> <code>b</code>"), "{h}");
        assert!(h.contains("<table>"), "{h}");
    }

    #[test]
    fn neutralises_html_and_script_links() {
        let h = to_html("<script>alert(1)</script>\n\nx <img src=x onerror=y>");
        assert!(!h.contains("<script"), "{h}");
        assert!(!h.contains("<img"), "{h}");
        assert!(h.contains("&lt;script&gt;"), "{h}");
        let h = to_html(
            "[a](javascript:alert(1)) [b](JaVaScript:x) [c](data:text/html,x) ![d](vbscript:x)",
        );
        assert!(!h.to_lowercase().contains("script:"), "{h}");
        assert!(!h.contains("data:"), "{h}");
        let h = to_html(
            "[a](https://x.example) [b](/repository/r/) [c](#top) [d](mailto:a@b) [e](docs/a:b)",
        );
        for url in [
            "https://x.example",
            "/repository/r/",
            "#top",
            "mailto:a@b",
            "docs/a:b",
        ] {
            assert!(h.contains(&format!("href=\"{url}\"")), "{url}: {h}");
        }
    }
}
