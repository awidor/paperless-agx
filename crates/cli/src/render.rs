//! Turns the server's answers into the compact text agx prints.
//!
//! The shapes follow what the archive's own search agent reads from its tools, which its
//! evaluations have tuned: one line per document with its id up front, then indented details.

use crate::{
    args::{ListArgs, ReadArgs, SearchArgs},
    wire::{AgentResult, Document, DocumentList, Health, PageInfo, Passage, SearchResponse},
};

/// A passage is shown as a window of this many characters around the first query word.
const EXCERPT_CHARS: usize = 700;
const SUMMARY_CHARS: usize = 400;
/// Enough for a dense page; longer text is nearly always a table or a scan artifact.
const PAGE_CHARS: usize = 8_000;
/// Pages `read` prints when none are named, so a long document cannot flood the caller.
pub(crate) const DEFAULT_PAGES: u32 = 4;

/// The size and span of the archive, for `status`.
#[derive(Debug)]
pub(crate) struct Overview<'a> {
    pub(crate) url: &'a str,
    pub(crate) health: &'a Health,
    pub(crate) documents: u64,
    pub(crate) oldest: Option<&'a str>,
    pub(crate) newest: Option<&'a str>,
}

pub(crate) fn search(response: &SearchResponse, args: &SearchArgs) -> String {
    let shown = response.items.len();
    let Some(mut lines) = opening(shown, response.total, args.page, "matching document") else {
        return "No matching documents.".to_owned();
    };
    for hit in &response.items {
        lines.push(String::new());
        lines.push(headline(&hit.document));
        lines.extend(summary(&hit.document, args.full));
        for passage in hit.passages.iter().filter(|passage| !passage.is_summary()) {
            lines.push(evidence(passage, &args.query, args.full));
        }
    }
    lines.extend(more(shown, response.total, args.page, args.limit));
    lines.join("\n")
}

pub(crate) fn list(response: &DocumentList, args: &ListArgs) -> String {
    let shown = response.items.len();
    let Some(mut lines) = opening(shown, response.total, args.page, "document") else {
        return "No documents match.".to_owned();
    };
    for document in &response.items {
        lines.push(String::new());
        lines.push(headline(document));
        lines.extend(summary(document, args.full));
    }
    lines.extend(more(shown, response.total, args.page, args.limit));
    lines.join("\n")
}

/// `selection` holds the pages to print, all of them within the document.
pub(crate) fn read(
    document: &Document,
    pages: &[PageInfo],
    selection: &[u32],
    args: &ReadArgs,
) -> String {
    let mut lines = vec![headline(document)];
    lines.extend(summary(document, args.full));
    for &number in selection {
        let text = pages
            .iter()
            .find(|page| page.page == number)
            .and_then(|page| page.text.as_deref())
            .map(str::trim)
            .filter(|text| !text.is_empty());
        lines.push(String::new());
        lines.push(format!("--- page {number} ---"));
        match text {
            None => lines.push("(no recognized text)".to_owned()),
            Some(text) => match clip(text, PAGE_CHARS).filter(|_| !args.full) {
                None => lines.push(text.to_owned()),
                Some(start) => {
                    lines.push(format!("{start}…"));
                    lines.push(format!(
                        "(page {number} cut at {PAGE_CHARS} of {} characters; --full prints all)",
                        text.chars().count()
                    ));
                }
            },
        }
    }
    if args.pages.is_none() && document.page_count > DEFAULT_PAGES {
        let next_last = (DEFAULT_PAGES * 2).min(document.page_count);
        lines.push(String::new());
        lines.push(format!(
            "Pages 1-{DEFAULT_PAGES} of {} shown. Read others with --pages, such as --pages {}-{next_last}.",
            document.page_count,
            DEFAULT_PAGES + 1
        ));
    }
    lines.join("\n")
}

pub(crate) fn answer(result: &AgentResult, question: &str) -> String {
    if result.results.is_empty() {
        return "No matching documents.".to_owned();
    }
    let mut lines = Vec::new();
    match result
        .answer
        .as_deref()
        .map(str::trim)
        .filter(|answer| !answer.is_empty())
    {
        Some(answer) => {
            let cited: Vec<String> = result
                .citations
                .iter()
                .filter_map(|&index| result.results.get(index))
                .map(|item| item.document.document_id.to_string())
                .collect();
            let source = match cited.len() {
                0 => String::new(),
                1 => format!(" (stated by document {})", cited[0]),
                _ => format!(" (stated by documents {})", cited.join(", ")),
            };
            lines.push(format!("Answer: {answer}{source}"));
        }
        None => lines.push("No direct answer.".to_owned()),
    }
    lines.push(String::new());
    lines.push("Documents, best first:".to_owned());
    for item in &result.results {
        lines.push(headline(&item.document));
        lines.push(evidence(&item.passage, question, false));
        let reason = item.reason.trim();
        if !reason.is_empty() {
            lines.push(format!("  why: {reason}"));
        }
    }
    lines.join("\n")
}

pub(crate) fn status(overview: &Overview<'_>) -> String {
    let archive = match (overview.documents, overview.oldest, overview.newest) {
        (0, ..) => "no documents yet".to_owned(),
        (count, Some(oldest), Some(newest)) => {
            format!("{}, dated {oldest} to {newest}", counted(count, "document"))
        }
        (count, ..) => counted(count, "document"),
    };
    let health = overview.health;
    let search = if health.embedding_configured {
        format!("by keywords and by meaning ({})", health.embedding_model)
    } else {
        "by keywords only; add --keywords (no embedding model is configured)".to_owned()
    };
    let ask = match health.agent_reachable {
        Some(true) => "available",
        Some(false) => "unavailable, the search agent service does not answer",
        None => "unknown, this server does not report it",
    };
    [
        format!("server: ok at {}", overview.url),
        format!("archive: {archive}"),
        format!("search: {search}"),
        format!("ask: {ask}"),
    ]
    .join("\n")
}

/// One line that identifies a document: its id, title, sender, date and length.
fn headline(document: &Document) -> String {
    let named = |value: &Option<String>| {
        value
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    let title = named(&document.title).unwrap_or_else(|| document.filename.clone());
    let mut parts = vec![format!("[document {}] {title}", document.document_id)];
    if let Some(sender) = named(&document.sender) {
        parts.push(format!("from {sender}"));
    }
    if let Some(day) = document.day() {
        parts.push(format!("dated {day}"));
    }
    parts.push(counted(u64::from(document.page_count), "page"));
    // Text is missing or partial until indexing is done, so say why instead of looking empty.
    match document.status.as_str() {
        "READY" | "" => {}
        "FAILED" => parts.push(match named(&document.last_error) {
            Some(error) => format!("indexing failed: {error}"),
            None => "indexing failed".to_owned(),
        }),
        status => parts.push(format!("still being indexed ({status})")),
    }
    parts.join(" · ")
}

fn summary(document: &Document, full: bool) -> Option<String> {
    let summary = flatten(document.summary.as_deref()?);
    if summary.is_empty() {
        return None;
    }
    Some(match clip(&summary, SUMMARY_CHARS).filter(|_| !full) {
        Some(start) => format!("  summary: {start}…"),
        None => format!("  summary: {summary}"),
    })
}

/// The page a passage is on and, when the archive holds text for it, that text.
fn evidence(passage: &Passage, query: &str, full: bool) -> String {
    let text = if full {
        flatten(&passage.snippet)
    } else {
        excerpt(&passage.snippet, query, EXCERPT_CHARS)
    };
    if text.is_empty() {
        format!("  page {}", passage.page)
    } else {
        format!("  page {}: {text}", passage.page)
    }
}

/// The first line of a result list, or `None` when nothing matches at all.
fn opening(shown: usize, total: u64, page: u32, noun: &str) -> Option<Vec<String>> {
    if total == 0 {
        return None;
    }
    let line = if shown == 0 {
        format!(
            "Page {page} is past the end; {} in all.",
            counted(total, noun)
        )
    } else if page > 1 {
        format!("{shown} of {}, page {page}.", counted(total, noun))
    } else {
        format!("{shown} of {}.", counted(total, noun))
    };
    Some(vec![line])
}

/// A closing line that says how to get the results after this page, when there are any.
fn more(shown: usize, total: u64, page: u32, limit: u32) -> Vec<String> {
    let seen = u64::from(page.saturating_sub(1)) * u64::from(limit) + shown as u64;
    if shown == 0 || seen >= total {
        return Vec::new();
    }
    vec![
        String::new(),
        format!("{} more: add --page {}.", total - seen, page + 1),
    ]
}

/// "1 page", "3 pages".
fn counted(count: u64, noun: &str) -> String {
    if count == 1 {
        format!("1 {noun}")
    } else {
        format!("{count} {noun}s")
    }
}

/// The text on one line, with every run of whitespace as a single space.
fn flatten(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// The first `max_chars` characters of a longer text, or `None` when it already fits.
fn clip(text: &str, max_chars: usize) -> Option<&str> {
    text.char_indices()
        .nth(max_chars)
        .map(|(index, _)| &text[..index])
}

/// A window of the text around the first query word it contains.
fn excerpt(text: &str, query: &str, max_chars: usize) -> String {
    let flat = flatten(text);
    let total = flat.chars().count();
    if total <= max_chars {
        return flat;
    }
    let lower = flat.to_lowercase();
    let hit = query
        .to_lowercase()
        .split_whitespace()
        .map(|word| word.trim_matches(|letter: char| !letter.is_alphanumeric()))
        .filter(|word| word.chars().count() >= 2)
        .filter_map(|word| lower.find(word))
        .min()
        // Lowercasing can shift a few characters; the window only needs to be near the hit.
        .map(|byte| lower[..byte].chars().count());
    let start = hit.map_or(0, |hit| {
        hit.saturating_sub(max_chars / 3).min(total - max_chars)
    });
    let window: String = flat.chars().skip(start).take(max_chars).collect();
    let before = if start > 0 { "…" } else { "" };
    let after = if start + max_chars < total { "…" } else { "" };
    format!("{before}{window}{after}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn document() -> Document {
        Document {
            document_id: 41,
            filename: "scan-0041.pdf".to_owned(),
            title: Some("Beitragsbescheid 2025".to_owned()),
            sender: Some("IKK classic".to_owned()),
            created_at: Some("2025-05-14T00:00:00Z".to_owned()),
            page_count: 2,
            status: "READY".to_owned(),
            ..Document::default()
        }
    }

    #[test]
    fn a_headline_names_the_document_and_says_when_its_text_is_not_ready() {
        assert_eq!(
            headline(&document()),
            "[document 41] Beitragsbescheid 2025 · from IKK classic · dated 2025-05-14 · 2 pages"
        );
        let untitled = Document {
            title: Some("  ".to_owned()),
            sender: None,
            created_at: None,
            page_count: 1,
            status: "OCR".to_owned(),
            ..document()
        };
        assert_eq!(
            headline(&untitled),
            "[document 41] scan-0041.pdf · 1 page · still being indexed (OCR)"
        );
        let failed = Document {
            status: "FAILED".to_owned(),
            last_error: Some("the model failed".to_owned()),
            ..document()
        };
        assert!(headline(&failed).ends_with("· indexing failed: the model failed"));
    }

    #[test]
    fn an_excerpt_is_a_window_around_the_first_query_word() {
        let text = format!(
            "{} Ihr Beitrag beträgt 212,50 Euro. {}",
            "vorne ".repeat(60),
            "hinten ".repeat(60)
        );
        let window = excerpt(&text, "\"BEITRAG\" x", 80);
        assert!(window.starts_with('…') && window.ends_with('…'), "{window}");
        assert!(
            window.contains("Ihr Beitrag beträgt 212,50 Euro."),
            "{window}"
        );
        assert_eq!(window.chars().count(), 82);
        assert_eq!(excerpt("kurz  und\nknapp", "nichts", 80), "kurz und knapp");
        assert!(excerpt(&text, "fehlt", 80).starts_with("vorne vorne"));
    }

    #[test]
    fn clipping_counts_characters_not_bytes() {
        assert_eq!(clip("äöüß", 2), Some("äö"));
        assert_eq!(clip("äöüß", 4), None);
    }

    #[test]
    fn result_lists_say_how_to_get_the_rest() {
        assert_eq!(opening(0, 0, 1, "document"), None);
        assert_eq!(
            opening(8, 23, 2, "matching document").unwrap(),
            ["8 of 23 matching documents, page 2."]
        );
        assert_eq!(more(8, 23, 2, 8), ["", "7 more: add --page 3."]);
        assert!(more(7, 23, 3, 8).is_empty());
        assert_eq!(
            opening(0, 23, 9, "document").unwrap(),
            ["Page 9 is past the end; 23 documents in all."]
        );
    }

    #[test]
    fn an_answer_names_the_documents_that_state_it() {
        let result: AgentResult = serde_json::from_value(serde_json::json!({
            "answer": "Der Beitrag beträgt 212,50 €.",
            "citations": [0, 7],
            "results": [
                {
                    "document": {"document_id": 41, "filename": "a.pdf", "title": "Beitragsbescheid 2025", "page_count": 2, "status": "READY"},
                    "reason": "Beitrag steigt ab 01.06.2025",
                    "passage": {"chunk_id": 0, "page": 1, "snippet": "Ihr Beitrag beträgt 212,50 Euro.", "kind": "page"}
                },
                {
                    "document": {"document_id": 57, "filename": "b.pdf", "page_count": 1, "status": "READY"},
                    "reason": "",
                    "passage": {"chunk_id": 0, "page": 1, "snippet": "", "kind": "page"}
                }
            ]
        }))
        .unwrap();
        assert_eq!(
            answer(&result, "Wie hoch ist der Beitrag?"),
            "Answer: Der Beitrag beträgt 212,50 €. (stated by document 41)\n\
             \n\
             Documents, best first:\n\
             [document 41] Beitragsbescheid 2025 · 2 pages\n\
             \x20 page 1: Ihr Beitrag beträgt 212,50 Euro.\n\
             \x20 why: Beitrag steigt ab 01.06.2025\n\
             [document 57] b.pdf · 1 page\n\
             \x20 page 1"
        );
    }
}
