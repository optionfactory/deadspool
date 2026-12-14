use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use lol_html::errors::RewritingError;
use lol_html::{RewriteStrSettings, element, rewrite_str, text};
use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;

/// An inline MIME part referenced by `cid:` or `Content-Location` from an HTML email body.
#[derive(Debug, Clone)]
pub struct InlinePart {
    pub content_type: String,
    pub data: Vec<u8>,
}

impl InlinePart {
    pub fn to_data_uri(&self) -> String {
        format!("data:{};base64,{}", self.content_type, STANDARD.encode(&self.data))
    }
}

#[derive(Debug, Clone)]
pub struct PreparedHtml {
    pub html: String,
    pub has_remote_resources: bool,
}

/// Rewrites an HTML email body for sandboxed rendering:
/// - resolves `cid:` (and matching `Content-Location`) references into `data:` URIs
/// - strips `<base>` and `<meta http-equiv="refresh">`
/// - makes external links open in a new tab and drops unsafe `javascript:`/`vbscript:`/`data:` link targets
/// - reports whether the markup or CSS references external `http(s)` resources
pub fn prepare_html(
    raw_html: &str,
    inline_parts: &HashMap<String, InlinePart>,
) -> Result<PreparedHtml, RewritingError> {
    let has_remote = Rc::new(Cell::new(false));
    let remote_attr = Rc::clone(&has_remote);
    let remote_srcset = Rc::clone(&has_remote);
    let remote_link = Rc::clone(&has_remote);
    let remote_inline_style = Rc::clone(&has_remote);
    let remote_style_tag = Rc::clone(&has_remote);

    let settings = RewriteStrSettings::new()
        .append_element_content_handler(element!("base", |el| {
            el.remove();
            Ok(())
        }))
        .append_element_content_handler(element!("meta[http-equiv]", |el| {
            if el
                .get_attribute("http-equiv")
                .is_some_and(|v| v.trim().eq_ignore_ascii_case("refresh"))
            {
                el.remove();
            }
            Ok(())
        }))
        .append_element_content_handler(element!("a[href]", |el| {
            if let Some(href) = el.get_attribute("href") {
                let trimmed = href.trim();
                if is_unsafe_link_scheme(trimmed) {
                    el.remove_attribute("href");
                } else if !trimmed.starts_with('#') && !starts_with_ignore_ascii_case(trimmed, "mailto:") {
                    let _ = el.set_attribute("target", "_blank");
                    let _ = el.set_attribute("rel", "noopener noreferrer");
                }
            }
            Ok(())
        }))
        .append_element_content_handler(element!("[src], [background], [poster]", |el| {
            for attr in ["src", "background", "poster"] {
                if let Some(value) = el.get_attribute(attr) {
                    if let Some(data_uri) = resolve_inline_url(&value, inline_parts) {
                        let _ = el.set_attribute(attr, &data_uri);
                    } else if is_remote_url(&value) {
                        remote_attr.set(true);
                    }
                }
            }
            Ok(())
        }))
        .append_element_content_handler(element!("[srcset]", |el| {
            if let Some(srcset) = el.get_attribute("srcset") {
                let (rewritten, remote) = rewrite_srcset(&srcset, inline_parts);
                if remote {
                    remote_srcset.set(true);
                }
                if rewritten != srcset {
                    let _ = el.set_attribute("srcset", &rewritten);
                }
            }
            Ok(())
        }))
        .append_element_content_handler(element!("link[href]", |el| {
            if let Some(href) = el.get_attribute("href")
                && is_remote_url(&href)
            {
                remote_link.set(true);
            }
            Ok(())
        }))
        .append_element_content_handler(element!("[style]", |el| {
            if let Some(style) = el.get_attribute("style") {
                let (rewritten, remote) = rewrite_css_urls(&style, inline_parts);
                if remote {
                    remote_inline_style.set(true);
                }
                if rewritten != style {
                    let _ = el.set_attribute("style", &rewritten);
                }
            }
            Ok(())
        }))
        .append_element_content_handler(text!("style", |chunk| {
            let text = chunk.as_str();
            if !text.is_empty() {
                let (rewritten, remote) = rewrite_css_urls(text, inline_parts);
                if remote {
                    remote_style_tag.set(true);
                }
                if rewritten != text {
                    chunk.replace(&rewritten, lol_html::html_content::ContentType::Html);
                }
            }
            Ok(())
        }));

    let html = rewrite_str(raw_html, settings)?;

    Ok(PreparedHtml {
        html,
        has_remote_resources: has_remote.get(),
    })
}

fn resolve_inline_url(value: &str, inline_parts: &HashMap<String, InlinePart>) -> Option<String> {
    let trimmed = value.trim();
    if let Some(rest) = strip_prefix_ignore_ascii_case(trimmed, "cid:") {
        let key = rest.trim().trim_matches(|c| c == '<' || c == '>').to_ascii_lowercase();
        return inline_parts.get(&key).map(InlinePart::to_data_uri);
    }
    let key = trimmed.to_ascii_lowercase();
    inline_parts.get(&key).map(InlinePart::to_data_uri)
}

fn rewrite_srcset(srcset: &str, inline_parts: &HashMap<String, InlinePart>) -> (String, bool) {
    let mut remote = false;
    let parts: Vec<String> = srcset
        .split(',')
        .map(|entry| {
            let trimmed = entry.trim();
            if trimmed.is_empty() {
                return String::new();
            }
            let mut tokens = trimmed.split_whitespace();
            let Some(url) = tokens.next() else {
                return String::new();
            };
            let descriptor: Vec<&str> = tokens.collect();
            let new_url = if let Some(data_uri) = resolve_inline_url(url, inline_parts) {
                data_uri
            } else {
                if is_remote_url(url) {
                    remote = true;
                }
                url.to_string()
            };
            if descriptor.is_empty() {
                new_url
            } else {
                format!("{new_url} {}", descriptor.join(" "))
            }
        })
        .collect();
    (parts.join(", "), remote)
}

fn rewrite_css_urls(css: &str, inline_parts: &HashMap<String, InlinePart>) -> (String, bool) {
    let mut out = String::with_capacity(css.len());
    let mut remote = css.to_ascii_lowercase().contains("@import");
    let bytes = css.as_bytes();
    let mut pos = 0;

    while pos < bytes.len() {
        if pos + 4 <= bytes.len() && css[pos..pos + 4].eq_ignore_ascii_case("url(") {
            let after_open = pos + 4;
            if let Some(rel_close) = css[after_open..].find(')') {
                let close = after_open + rel_close;
                let inner = css[after_open..close].trim();
                let unquoted = inner
                    .strip_prefix('"')
                    .and_then(|s| s.strip_suffix('"'))
                    .or_else(|| inner.strip_prefix('\'').and_then(|s| s.strip_suffix('\'')))
                    .unwrap_or(inner)
                    .trim();

                if let Some(data_uri) = resolve_inline_url(unquoted, inline_parts) {
                    out.push_str("url(\"");
                    out.push_str(&data_uri);
                    out.push_str("\")");
                    pos = close + 1;
                    continue;
                }
                if is_remote_url(unquoted) {
                    remote = true;
                }
                out.push_str(&css[pos..=close]);
                pos = close + 1;
                continue;
            }
        }
        let ch = css[pos..].chars().next().unwrap();
        out.push(ch);
        pos += ch.len_utf8();
    }

    (out, remote)
}

fn is_remote_url(url: &str) -> bool {
    let trimmed = url.trim();
    starts_with_ignore_ascii_case(trimmed, "http://")
        || starts_with_ignore_ascii_case(trimmed, "https://")
        || trimmed.starts_with("//")
}

fn is_unsafe_link_scheme(url: &str) -> bool {
    // Strip ASCII control characters and whitespace browsers ignore inside schemes.
    let cleaned: String = url
        .chars()
        .filter(|c| !c.is_ascii_control() && !c.is_ascii_whitespace())
        .collect();
    starts_with_ignore_ascii_case(&cleaned, "javascript:")
        || starts_with_ignore_ascii_case(&cleaned, "vbscript:")
        || starts_with_ignore_ascii_case(&cleaned, "data:")
}

fn starts_with_ignore_ascii_case(value: &str, prefix: &str) -> bool {
    strip_prefix_ignore_ascii_case(value, prefix).is_some()
}

fn strip_prefix_ignore_ascii_case<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    value
        .get(..prefix.len())
        .filter(|head| head.eq_ignore_ascii_case(prefix))
        .map(|_| &value[prefix.len()..])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rewrites_cid_images_strips_refresh_and_base_and_marks_external_links() {
        let mut parts = HashMap::new();
        parts.insert(
            "logo@example.com".to_string(),
            InlinePart {
                content_type: "image/png".to_string(),
                data: vec![1, 2, 3],
            },
        );
        let html = r##"<html><head>
            <base href="https://evil.example/">
            <meta http-equiv="Refresh" content="0;url=https://evil.example">
            <style>td > p { margin: 0 } .hero { background-image: url(cid:logo@example.com); }</style>
        </head><body>
            <img src="cid:logo@example.com">
            <img src="https://cdn.example.com/pixel.png">
            <a href="https://example.com/docs">Docs</a>
            <a href="#top">Top</a>
            <a href="javascript:alert(1)">Bad</a>
        </body></html>"##;

        let prepared = prepare_html(html, &parts).unwrap();

        assert!(prepared.has_remote_resources);
        assert!(!prepared.html.contains("<base"));
        assert!(!prepared.html.contains("http-equiv=\"Refresh\""));
        assert!(prepared.html.contains("data:image/png;base64,AQID"));
        assert!(prepared.html.contains("url(\"data:image/png;base64,AQID\")"));
        assert!(prepared.html.contains("td > p { margin: 0 }"));
        assert!(
            prepared
                .html
                .contains(r#"href="https://example.com/docs" target="_blank" rel="noopener noreferrer""#)
        );
        assert!(prepared.html.contains(r##"<a href="#top">Top</a>"##));
        assert!(!prepared.html.contains("javascript:"));
    }

    #[test]
    fn email_with_only_inline_cid_images_reports_no_remote_resources() {
        let mut parts = HashMap::new();
        parts.insert(
            "img1".to_string(),
            InlinePart {
                content_type: "image/gif".to_string(),
                data: vec![71, 73, 70],
            },
        );
        let prepared = prepare_html(r#"<img src="cid:img1"><p style="color:red">hi</p>"#, &parts).unwrap();
        assert!(!prepared.has_remote_resources);
        assert!(prepared.html.contains("data:image/gif;base64,"));
    }
}
