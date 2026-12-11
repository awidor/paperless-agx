//! `agx`: a read-only command line client for a Paperless AGX archive, made for AI agents.
//!
//! It talks to the running server over its HTTP API and prints compact text shaped like the
//! lookups the archive's own search agent reads. [`run`] executes one parsed command line.

mod args;
mod client;
mod failure;
mod render;
mod wire;

use std::time::Duration;

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

pub use crate::{
    args::{
        AskArgs, Cli, Command, Day, Filters, ListArgs, Order, PageSelection, ReadArgs, SearchArgs,
    },
    failure::{Failure, FailureKind},
};
use crate::{
    client::Archive,
    render::{DEFAULT_PAGES, Overview},
    wire::{AgentResult, Document, DocumentList, Health, PageInfo, SearchResponse},
};

const REQUEST_IDLE_SECONDS: u64 = 30;
/// The agent's stream sends a keep-alive every 20 seconds and the server gives up on it
/// after 120, so a shorter wait here would cut off searches that are still running.
const ASK_IDLE_SECONDS: u64 = 120;
/// The server finds nothing for shorter exact text, without saying why.
const MIN_EXACT_CHARS: usize = 3;
const ASK_FALLBACK: &str = "agx search, agx list and agx read work without the agent.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Format {
    Text,
    Json,
}

/// Runs one command against the server and returns what belongs on stdout.
///
/// `on_progress` receives each lookup the search agent reports while `ask` runs.
///
/// # Errors
///
/// Fails when the server cannot be reached, refuses the request or does not answer like
/// Paperless AGX, and when the command names a sender or page the archive does not have.
pub async fn run(cli: &Cli, on_progress: &mut dyn FnMut(&str)) -> Result<String, Failure> {
    let idle = cli.timeout.unwrap_or(match cli.command {
        Command::Ask(_) => ASK_IDLE_SECONDS,
        _ => REQUEST_IDLE_SECONDS,
    });
    let archive = Archive::new(&cli.url, Duration::from_secs(idle))?;
    let format = if cli.json { Format::Json } else { Format::Text };
    match &cli.command {
        Command::Search(args) => search(&archive, args, format).await,
        Command::List(args) => list(&archive, args, format).await,
        Command::Read(args) => read(&archive, args, format).await,
        Command::Ask(args) => ask(&archive, args, format, on_progress).await,
        Command::Senders => senders(&archive, format).await,
        Command::Status => status(&archive, format).await,
    }
}

async fn search(archive: &Archive, args: &SearchArgs, format: Format) -> Result<String, Failure> {
    if args.exact && args.query.chars().count() < MIN_EXACT_CHARS {
        return Err(Failure::new(
            FailureKind::Usage,
            format!(
                "--exact needs at least {MIN_EXACT_CHARS} characters; got \"{}\"",
                args.query
            ),
        ));
    }
    check_filters(archive, &args.filters).await?;
    let body = json!({
        "query": args.query,
        "page": args.page,
        "page_size": args.limit,
        "sender": args.filters.sender,
        "created_from": args.filters.from.map(Day::start),
        "created_to": args.filters.to.map(Day::end),
        "exact": args.exact,
        "semantic": !args.keywords,
        "summaries": true,
    });
    let by_meaning = !args.exact && !args.keywords;
    let value = archive
        .post("/api/search", &body)
        .await
        .map_err(|failure| match failure.kind() {
            FailureKind::Http(503) if by_meaning => failure.with_hint(
                "Searching by meaning needs the embedding model. Add --keywords to search by keywords only.",
            ),
            _ => failure,
        })?;
    if format == Format::Json {
        return Ok(pretty(&value));
    }
    let response: SearchResponse = decode(&value)?;
    Ok(render::search(&response, args))
}

async fn list(archive: &Archive, args: &ListArgs, format: Format) -> Result<String, Failure> {
    check_filters(archive, &args.filters).await?;
    let mut query = vec![
        ("page", args.page.to_string()),
        ("page_size", args.limit.to_string()),
        ("sort", args.sort.api_name().to_owned()),
    ];
    if let Some(text) = &args.text {
        query.push(("query", text.clone()));
    }
    if let Some(sender) = &args.filters.sender {
        query.push(("sender", sender.clone()));
    }
    if let Some(from) = args.filters.from {
        query.push(("created_from", from.start()));
    }
    if let Some(to) = args.filters.to {
        query.push(("created_to", to.end()));
    }
    let value = archive.get("/api/documents", &query).await?;
    if format == Format::Json {
        return Ok(pretty(&value));
    }
    let response: DocumentList = decode(&value)?;
    Ok(render::list(&response, args))
}

async fn read(archive: &Archive, args: &ReadArgs, format: Format) -> Result<String, Failure> {
    let id = args.id;
    let document_value = archive
        .get(&format!("/api/documents/{id}"), &[])
        .await
        .map_err(|failure| match failure.kind() {
            FailureKind::Http(404) => failure
                .with_hint("Use the N of a [document N] that agx search or agx list printed."),
            _ => failure,
        })?;
    let document: Document = decode(&document_value)?;
    let selection: Vec<u32> = match &args.pages {
        Some(selection) => selection.pages().to_vec(),
        None => (1..=document.page_count.min(DEFAULT_PAGES)).collect(),
    };
    let missing: Vec<String> = selection
        .iter()
        .filter(|page| **page > document.page_count)
        .map(u32::to_string)
        .collect();
    if !missing.is_empty() {
        let has = match document.page_count {
            0 => "no pages yet".to_owned(),
            1 => "1 page".to_owned(),
            count => format!("pages 1 to {count}"),
        };
        let lacks = match missing.as_slice() {
            [page] => format!("page {page} does not exist"),
            pages => format!("pages {} do not exist", pages.join(", ")),
        };
        return Err(Failure::new(
            FailureKind::NotInArchive,
            format!("document {id} has {has}; {lacks}"),
        ));
    }
    let pages_value = archive
        .get(&format!("/api/documents/{id}/pages"), &[])
        .await?;
    let pages: Vec<PageInfo> = decode(&pages_value)?;
    if format == Format::Json {
        // The server's page list also carries layout blocks and HTML for every page; the text
        // of the pages asked for is what a reader wants.
        let pages: Vec<Value> = selection
            .iter()
            .map(|&number| {
                let text = pages
                    .iter()
                    .find(|page| page.page == number)
                    .and_then(|page| page.text.as_deref());
                json!({ "page": number, "text": text })
            })
            .collect();
        return Ok(pretty(
            &json!({ "document": document_value, "pages": pages }),
        ));
    }
    Ok(render::read(&document, &pages, &selection, args))
}

async fn ask(
    archive: &Archive,
    args: &AskArgs,
    format: Format,
    on_progress: &mut dyn FnMut(&str),
) -> Result<String, Failure> {
    // An unknown sender is caught here, before the agent spends tokens finding nothing.
    check_filters(archive, &args.filters).await?;
    let body = json!({
        "query": args.question,
        "sender": args.filters.sender,
        "created_from": args.filters.from.map(Day::start),
        "created_to": args.filters.to.map(Day::end),
    });
    let value = archive
        .ask(&body, on_progress)
        .await
        .map_err(|failure| match failure.kind() {
            FailureKind::Http(503) | FailureKind::Agent => failure.with_hint(ASK_FALLBACK),
            _ => failure,
        })?;
    if format == Format::Json {
        return Ok(pretty(&value));
    }
    let result: AgentResult = decode(&value)?;
    Ok(render::answer(&result, &args.question))
}

async fn senders(archive: &Archive, format: Format) -> Result<String, Failure> {
    let value = archive.get("/api/senders", &[]).await?;
    if format == Format::Json {
        return Ok(pretty(&value));
    }
    let senders: Vec<String> = decode(&value)?;
    if senders.is_empty() {
        return Ok("No document has a sender yet.".to_owned());
    }
    Ok(senders.join("\n"))
}

async fn status(archive: &Archive, format: Format) -> Result<String, Failure> {
    let health_value = archive.get("/api/health", &[]).await?;
    let health: Health = decode(&health_value)?;
    let (newest, oldest) =
        tokio::try_join!(edge(archive, Order::Newest), edge(archive, Order::Oldest))?;
    let day = |list: &DocumentList| {
        list.items
            .first()
            .and_then(Document::day_or_added)
            .map(str::to_owned)
    };
    let (oldest, newest_day) = (day(&oldest), day(&newest));
    if format == Format::Json {
        return Ok(pretty(&json!({
            "url": archive.url(),
            "health": health_value,
            "documents": newest.total,
            "oldest": oldest,
            "newest": newest_day,
        })));
    }
    Ok(render::status(&Overview {
        url: archive.url(),
        health: &health,
        documents: newest.total,
        oldest: oldest.as_deref(),
        newest: newest_day.as_deref(),
    }))
}

/// The first document in the given order, with the total count.
async fn edge(archive: &Archive, order: Order) -> Result<DocumentList, Failure> {
    let query = [
        ("page", "1".to_owned()),
        ("page_size", "1".to_owned()),
        ("sort", order.api_name().to_owned()),
    ];
    decode(&archive.get("/api/documents", &query).await?)
}

/// Rejects filters that could only ever find nothing: a reversed date range, or a sender
/// that is not spelled as the archive has it (the server matches senders exactly).
async fn check_filters(archive: &Archive, filters: &Filters) -> Result<(), Failure> {
    if let (Some(from), Some(to)) = (filters.from, filters.to)
        && from > to
    {
        return Err(Failure::new(
            FailureKind::Usage,
            "--from is later than --to".to_owned(),
        ));
    }
    let Some(wanted) = filters.sender.as_deref() else {
        return Ok(());
    };
    let senders: Vec<String> = decode(&archive.get("/api/senders", &[]).await?)?;
    if senders.iter().any(|sender| sender == wanted) {
        return Ok(());
    }
    let needle = wanted.to_lowercase();
    let similar: Vec<String> = senders
        .iter()
        .filter(|sender| {
            let sender = sender.to_lowercase();
            sender.contains(&needle) || needle.contains(&sender)
        })
        .take(5)
        .map(|sender| format!("\"{sender}\""))
        .collect();
    let hint = if similar.is_empty() {
        "Run agx senders for the exact spellings.".to_owned()
    } else {
        format!(
            "Similar: {}. Run agx senders for all of them.",
            similar.join(", ")
        )
    };
    Err(Failure::new(
        FailureKind::NotInArchive,
        format!("no sender is spelled \"{wanted}\""),
    )
    .with_hint(&hint))
}

fn decode<T: DeserializeOwned>(value: &Value) -> Result<T, Failure> {
    T::deserialize(value).map_err(|error| {
        Failure::new(
            FailureKind::Protocol,
            format!("the server's answer is not what agx expects: {error}"),
        )
        .with_hint("Check that --url points at Paperless AGX and that agx is as new as the server.")
    })
}

fn pretty(value: &Value) -> String {
    format!("{value:#}")
}
