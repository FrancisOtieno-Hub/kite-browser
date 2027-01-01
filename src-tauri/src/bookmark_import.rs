// Reading bookmarks from other browsers: Chromium-family "Bookmarks" JSON
// (Chrome, Edge, Brave, Vivaldi, Chromium) and the exported bookmarks HTML
// file that every major browser, Firefox included, can produce. Parsing is
// kept free of Tauri so it can be tested on any platform.
//
// Kite has no bookmark folders, so folder structure is flattened. Only
// http(s) addresses are kept - never javascript:, data: or a browser's own
// internal pages.

use serde_json::Value;
use std::path::Path;

// Anything larger than this is not a plausible bookmarks file.
const MAX_FILE_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, PartialEq)]
pub struct Imported {
    pub url: String,
    pub title: String,
}

pub fn read_text(path: &Path) -> Result<String, String> {
    let len = std::fs::metadata(path).map_err(|e| e.to_string())?.len();
    if len > MAX_FILE_BYTES {
        return Err("that file is too large to be a bookmarks file".to_string());
    }
    let bytes = std::fs::read(path).map_err(|e| e.to_string())?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

fn push(out: &mut Vec<Imported>, url: &str, title: &str) {
    let url = url.trim();
    let lower = url.to_ascii_lowercase();
    if !(lower.starts_with("http://") || lower.starts_with("https://")) {
        return;
    }
    let title = title.trim();
    out.push(Imported {
        url: url.to_string(),
        title: if title.is_empty() { url.to_string() } else { title.to_string() },
    });
}

pub fn parse_chromium(json: &str) -> Result<Vec<Imported>, String> {
    let root: Value = serde_json::from_str(json.trim_start_matches('\u{feff}'))
        .map_err(|e| format!("unreadable bookmarks file: {e}"))?;
    let roots = root
        .get("roots")
        .and_then(Value::as_object)
        .ok_or("not a Chrome or Edge bookmarks file")?;
    let mut out = Vec::new();
    // Bookmarks bar first, so it leads Kite's own bar too.
    for key in ["bookmark_bar", "other", "synced"] {
        if let Some(node) = roots.get(key) {
            walk(node, &mut out);
        }
    }
    Ok(out)
}

// serde_json refuses input nested deeper than 128 levels, which bounds this
// recursion.
fn walk(node: &Value, out: &mut Vec<Imported>) {
    let text = |k: &str| node.get(k).and_then(Value::as_str).unwrap_or("");
    if text("type") == "url" {
        push(out, text("url"), text("name"));
    }
    if let Some(children) = node.get("children").and_then(Value::as_array) {
        for child in children {
            walk(child, out);
        }
    }
}

// The exported format is a loose "Netscape bookmark file": all that matters
// here is each <A HREF="...">title</A>.
pub fn parse_html(html: &str) -> Vec<Imported> {
    // ASCII lowercasing keeps every byte offset valid for `html`.
    let lower = html.to_ascii_lowercase();
    let bytes = lower.as_bytes();
    let mut out = Vec::new();
    let mut pos = 0;
    while let Some(found) = lower[pos..].find("<a") {
        let start = pos + found + 2;
        pos = start;
        if !bytes.get(start).is_some_and(u8::is_ascii_whitespace) {
            continue;
        }
        let Some((tag_end, href)) = read_attributes(html, start) else {
            break;
        };
        let text_start = tag_end + 1;
        let text_end = lower[text_start..].find("</a").map_or(html.len(), |i| text_start + i);
        if let Some(href) = href {
            push(&mut out, &unescape(href), &unescape(&html[text_start..text_end]));
        }
        pos = text_end;
    }
    out
}

// Walks a tag's attributes from `i`, respecting quotes (an icon or title
// attribute may contain ">"). Returns the index of the closing ">" and the
// raw href value, if there was one.
fn read_attributes(html: &str, mut i: usize) -> Option<(usize, Option<&str>)> {
    let bytes = html.as_bytes();
    let mut href = None;
    loop {
        while bytes.get(i).is_some_and(|b| b.is_ascii_whitespace() || *b == b'/') {
            i += 1;
        }
        if *bytes.get(i)? == b'>' {
            return Some((i, href));
        }
        let name_start = i;
        i += 1;
        while bytes.get(i).is_some_and(|b| !b.is_ascii_whitespace() && !matches!(b, b'=' | b'>' | b'/')) {
            i += 1;
        }
        let name = &bytes[name_start..i];
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        if bytes.get(i) != Some(&b'=') {
            continue;
        }
        i += 1;
        while bytes.get(i).is_some_and(u8::is_ascii_whitespace) {
            i += 1;
        }
        let (value_start, value_end) = match *bytes.get(i)? {
            quote @ (b'"' | b'\'') => {
                let start = i + 1;
                let end = start + bytes[start..].iter().position(|b| *b == quote)?;
                i = end + 1;
                (start, end)
            }
            _ => {
                let start = i;
                while bytes.get(i).is_some_and(|b| !b.is_ascii_whitespace() && *b != b'>') {
                    i += 1;
                }
                (start, i)
            }
        };
        if name.eq_ignore_ascii_case(b"href") {
            href = Some(&html[value_start..value_end]);
        }
    }
}

fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(amp) = rest.find('&') {
        out.push_str(&rest[..amp]);
        rest = &rest[amp..];
        // An entity is short; a lone "&" in a URL is left as it is.
        let decoded = rest
            .bytes()
            .take(12)
            .position(|b| b == b';')
            .and_then(|end| Some((decode_entity(&rest[1..end])?, end)));
        match decoded {
            Some((ch, end)) => {
                out.push(ch);
                rest = &rest[end + 1..];
            }
            None => {
                out.push('&');
                rest = &rest[1..];
            }
        }
    }
    out.push_str(rest);
    out
}

fn decode_entity(name: &str) -> Option<char> {
    match name {
        "amp" => Some('&'),
        "lt" => Some('<'),
        "gt" => Some('>'),
        "quot" => Some('"'),
        "apos" => Some('\''),
        _ => {
            let number = name.strip_prefix('#')?;
            let code = match number.strip_prefix(['x', 'X']) {
                Some(hex) => u32::from_str_radix(hex, 16).ok()?,
                None => number.parse().ok()?,
            };
            char::from_u32(code)
        }
    }
}

// Every profile's bookmarks under one browser's "User Data" folder.
pub fn chromium_profile_files(user_data: &Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(user_data) else {
        return Vec::new();
    };
    let mut files: Vec<_> = entries
        .flatten()
        .filter(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            name == "Default" || name.starts_with("Profile ")
        })
        .map(|e| e.path().join("Bookmarks"))
        .filter(|p| p.is_file())
        .collect();
    files.sort();
    files
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bookmark(url: &str, title: &str) -> Imported {
        Imported { url: url.into(), title: title.into() }
    }

    #[test]
    fn chromium_folders_are_flattened_bar_first() {
        let json = r#"{"roots":{
            "other":{"type":"folder","children":[{"type":"url","name":"Later","url":"https://later.example/"}]},
            "bookmark_bar":{"type":"folder","children":[
                {"type":"folder","name":"Work","children":[{"type":"url","name":"Docs","url":"https://docs.example/"}]},
                {"type":"url","name":"","url":"http://untitled.example/"},
                {"type":"url","name":"Script","url":"javascript:alert(1)"},
                {"type":"url","name":"Internal","url":"chrome://settings/"}]}}}"#;
        assert_eq!(
            parse_chromium(json).unwrap(),
            vec![
                bookmark("https://docs.example/", "Docs"),
                bookmark("http://untitled.example/", "http://untitled.example/"),
                bookmark("https://later.example/", "Later"),
            ]
        );
    }

    #[test]
    fn chromium_rejects_other_json() {
        assert!(parse_chromium("{}").is_err());
        assert!(parse_chromium("not json").is_err());
    }

    #[test]
    fn html_export_is_read() {
        let html = r#"<!DOCTYPE NETSCAPE-Bookmark-file-1>
<DL><p>
  <DT><H3>Folder</H3>
  <DL><p>
    <DT><A HREF="https://a.example/?x=1&amp;y=2" ADD_DATE="1" ICON="data:image/png;base64,AA>A">Tom &amp; Jerry&#39;s &#x2713;</A>
    <DT><a href='https://b.example/' title="a > b">Café — B</a>
    <DT><A ADD_DATE="2" HREF="place:sort=8">Firefox query</A>
    <DT><A HREF="https://c.example/?a&b"></A>
  </DL><p>
</DL>"#;
        assert_eq!(
            parse_html(html),
            vec![
                bookmark("https://a.example/?x=1&y=2", "Tom & Jerry's ✓"),
                bookmark("https://b.example/", "Café — B"),
                bookmark("https://c.example/?a&b", "https://c.example/?a&b"),
            ]
        );
    }

    #[test]
    fn broken_html_does_not_panic() {
        for html in ["<a", "<a ", "<a href=", "<a href=\"x", "<a href='https://x.example/'>", "<abbr>é</abbr>", "&", "<a é=é>é"] {
            parse_html(html);
        }
        assert_eq!(unescape("a & b &bogus; é&é;"), "a & b &bogus; é&é;");
    }

    #[test]
    fn profile_files_are_found() {
        let dir = std::env::temp_dir().join(format!("kite-bm-{}", std::process::id()));
        for name in ["Default", "Profile 1", "Guest Profile"] {
            std::fs::create_dir_all(dir.join(name)).unwrap();
            std::fs::write(dir.join(name).join("Bookmarks"), "{}").unwrap();
        }
        let found = chromium_profile_files(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(found, vec![dir.join("Default/Bookmarks"), dir.join("Profile 1/Bookmarks")]);
    }
}
