//! Reads the title, description and picture a web page offers for link previews.

use crate::{app::App, error::Result, media};
use url::Url;

#[derive(Debug, Default, PartialEq)]
pub struct Page {
    pub title: String,
    pub description: String,
    pub image: Option<String>,
}

pub async fn fetch(app: &App, link: &str) -> Result<Page> {
    let file = media::fetch(app, link, 5_000_000).await?;
    Ok(read(&String::from_utf8_lossy(&file.data), &Url::parse(link)?))
}

// shortcut: scans tags instead of building a page tree; use an HTML parser if odd pages matter.
fn read(html: &str, base: &Url) -> Page {
    let mut page = Page::default();
    let mut og = Page::default();
    for part in html.split('<').skip(1) {
        let Some((tag, text)) = part.split_once('>').filter(|(tag, _)| tag.len() < 10_000) else { continue };
        let name = tag.split(|c: char| c.is_whitespace() || c == '/').next().unwrap_or_default();
        if name.eq_ignore_ascii_case("title") && page.title.is_empty() {
            page.title = decode(text);
        }
        if !name.eq_ignore_ascii_case("meta") {
            continue;
        }
        let key = attribute(tag, "property").or_else(|| attribute(tag, "name")).unwrap_or_default().to_ascii_lowercase();
        let value = attribute(tag, "content").unwrap_or_default();
        let slot = match key.as_str() {
            "og:title" => &mut og.title,
            "og:description" => &mut og.description,
            "description" => &mut page.description,
            "og:image" => og.image.get_or_insert_default(),
            _ => continue,
        };
        if slot.is_empty() {
            *slot = value;
        }
    }
    let first = |a: String, b: String| if a.is_empty() { b } else { a };
    Page {
        title: first(og.title, page.title),
        description: first(og.description, page.description),
        image: og.image.filter(|i| !i.is_empty()).and_then(|i| base.join(&i).ok()).map(Into::into),
    }
}

fn attribute(tag: &str, name: &str) -> Option<String> {
    let mut rest = tag;
    while let Some(at) = rest.to_ascii_lowercase().find(name) {
        let (before, after) = (&rest[..at], &rest[at + name.len()..]);
        if before.ends_with(char::is_whitespace)
            && let Some(value) = after.trim_start().strip_prefix('=')
        {
            let value = value.trim_start();
            let raw = match value.chars().next() {
                Some(quote @ ('"' | '\'')) => value[1..].split(quote).next(),
                _ => value.split_whitespace().next(),
            };
            return raw.map(decode);
        }
        rest = after;
    }
    None
}

fn decode(raw: &str) -> String {
    let text = [("&lt;", "<"), ("&gt;", ">"), ("&quot;", "\""), ("&#39;", "'"), ("&#x27;", "'"), ("&nbsp;", " "), ("&amp;", "&")]
        .iter()
        .fold(raw.to_owned(), |text, (code, char)| text.replace(code, char));
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefers_social_tags_and_resolves_the_picture() {
        let html = "<html><head><TITLE>\n Plain </TITLE><meta name=description content='Short'>\
            <meta content=\"Tom &amp; Jerry\" property=\"og:title\"/><meta property='og:image' content='/a.png'></head>";
        let page = read(html, &Url::parse("https://x.test/b/c").unwrap());
        assert_eq!(
            page,
            Page { title: "Tom & Jerry".into(), description: "Short".into(), image: Some("https://x.test/a.png".into()) }
        );
        assert_eq!(read("no tags < here", &Url::parse("https://x.test").unwrap()), Page::default());
    }
}
