// Ranking for the address bar's suggestions, drawn only from what's already
// on this machine (bookmarks and history) - nothing typed is sent anywhere.
// Free of Tauri so it can be tested on any platform.

use std::collections::HashMap;

#[derive(Debug, PartialEq)]
pub struct Suggestion {
    pub url: String,
    pub title: String,
    pub bookmarked: bool,
}

// What people type: no scheme, no "www.".
fn bare(address: &str) -> &str {
    let rest = address
        .strip_prefix("https://")
        .or_else(|| address.strip_prefix("http://"))
        .unwrap_or(address);
    rest.strip_prefix("www.").unwrap_or(rest)
}

struct Page<'a> {
    title: &'a str,
    bookmarked: bool,
    visits: u32,
    last_visit: i64,
}

// `history` is (url, title, visited_at), `bookmarks` is (url, title). Every
// word typed must appear in a page's address or title. Pages whose address
// starts with what was typed come first, then bookmarks, then the most
// visited, then the most recent.
pub fn rank<'a>(
    history: impl IntoIterator<Item = (&'a str, &'a str, i64)>,
    bookmarks: impl IntoIterator<Item = (&'a str, &'a str)>,
    query: &str,
    limit: usize,
) -> Vec<Suggestion> {
    let query = query.trim().to_lowercase();
    let query = bare(&query);
    let terms: Vec<&str> = query.split_whitespace().collect();
    if terms.is_empty() {
        return Vec::new();
    }

    let mut pages: HashMap<&str, Page> = HashMap::new();
    for (url, title, visited_at) in history {
        let page = pages.entry(url).or_insert(Page { title, bookmarked: false, visits: 0, last_visit: visited_at });
        page.visits += 1;
        if visited_at >= page.last_visit {
            page.last_visit = visited_at;
            page.title = title;
        }
    }
    for (url, title) in bookmarks {
        let page = pages.entry(url).or_insert(Page { title, bookmarked: true, visits: 0, last_visit: 0 });
        page.bookmarked = true;
        page.title = title;
    }

    let mut matches: Vec<_> = pages
        .into_iter()
        .filter(|(url, _)| url.starts_with("http://") || url.starts_with("https://"))
        .filter_map(|(url, page)| {
            let lower = url.to_lowercase();
            let address = bare(&lower);
            let title = page.title.to_lowercase();
            terms
                .iter()
                .all(|t| address.contains(t) || title.contains(t))
                .then(|| (address.starts_with(query), url, page))
        })
        .collect();

    matches.sort_by(|(a_prefix, a_url, a), (b_prefix, b_url, b)| {
        (b_prefix, b.bookmarked, b.visits, b.last_visit)
            .cmp(&(a_prefix, a.bookmarked, a.visits, a.last_visit))
            // Ties: the shorter address (a site's front page) first.
            .then_with(|| a_url.len().cmp(&b_url.len()))
            .then_with(|| a_url.cmp(b_url))
    });

    matches
        .into_iter()
        .take(limit)
        .map(|(_, url, page)| Suggestion {
            url: url.to_string(),
            title: page.title.to_string(),
            bookmarked: page.bookmarked,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn urls(found: Vec<Suggestion>) -> Vec<String> {
        found.into_iter().map(|s| s.url).collect()
    }

    const HISTORY: [(&str, &str, i64); 5] = [
        ("https://news.example/rust", "Rust news", 10),
        ("https://www.github.com/", "GitHub", 20),
        ("https://www.github.com/", "GitHub", 30),
        ("https://blog.example/github-tips", "Tips", 40),
        ("kite://home", "New Tab", 50),
    ];

    #[test]
    fn address_prefix_beats_a_mention_elsewhere() {
        assert_eq!(
            urls(rank(HISTORY, [], "git", 6)),
            ["https://www.github.com/", "https://blog.example/github-tips"]
        );
        assert_eq!(urls(rank(HISTORY, [], "https://www.GitH", 1)), ["https://www.github.com/"]);
    }

    #[test]
    fn every_word_must_match_title_or_address() {
        assert_eq!(urls(rank(HISTORY, [], "rust news", 6)), ["https://news.example/rust"]);
        assert!(rank(HISTORY, [], "rust github", 6).is_empty());
    }

    #[test]
    fn bookmarks_are_included_and_rank_above_history() {
        let found = rank(HISTORY, [("https://docs.example/rust", "Rust book")], "rust", 6);
        assert!(found[0].bookmarked);
        assert_eq!(urls(found), ["https://docs.example/rust", "https://news.example/rust"]);
    }

    #[test]
    fn nothing_for_an_empty_query_or_internal_pages() {
        assert!(rank(HISTORY, [], "  ", 6).is_empty());
        assert!(rank(HISTORY, [], "https://", 6).is_empty());
        assert!(rank(HISTORY, [], "kite", 6).is_empty());
    }
}
