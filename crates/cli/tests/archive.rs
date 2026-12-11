//! Runs agx against a real server with a stand-in agent service, so the CLI cannot drift from
//! the API unnoticed, and against stub servers for failures a healthy server never shows.

use std::{
    io::Cursor,
    path::Path,
    process::Command,
    sync::{Arc, Mutex},
    time::Duration,
};

use axum::{
    Json, Router,
    http::{StatusCode, header},
    response::IntoResponse,
    routing::{get, post},
};
use clap::Parser;
use image::{DynamicImage, ImageFormat};
use paperless_cli::{Cli, Failure, FailureKind};
use paperless_server::{AgentConfig, AppConfig, EmbeddingConfig, build_app};
use reqwest::Url;
use serde_json::{Value, json};

const PAGE_TEXT: &str =
    "Ihr Beitrag ab 01.06.2025 beträgt 212,50 Euro. Ihre Kundennummer lautet 4711.";
const HEADLINE: &str = "Beitragsbescheid 2025 · from IKK classic · dated 2025-05-14 · 1 page";
const SUMMARY: &str = "  summary: Bescheid über den Beitrag ab Juni 2025.";

async fn serve(app: Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    format!("http://{address}")
}

/// An address nothing listens on: the listener is dropped once it has picked a free port.
fn closed_address() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    format!("http://{}", listener.local_addr().unwrap())
}

fn event_stream(events: String) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/event-stream")], events)
}

/// The agent service: reads every page as PAGE_TEXT, embeds everything alike, and answers
/// every search with the first document. `searches` collects the search requests it gets.
fn agent_service(searches: Arc<Mutex<Vec<Value>>>) -> Router {
    Router::new()
        .route("/health", get(|| async { Json(json!({"status": "ok"})) }))
        .route(
            "/index",
            post(|| async {
                let result = json!({
                    "pages": [{
                        "page": 1,
                        "blocks": [{"label": "Text", "bbox": [0, 0, 1000, 1000], "html": format!("<p>{PAGE_TEXT}</p>")}]
                    }],
                    "title": "Beitragsbescheid 2025",
                    "sender": "IKK classic",
                    "created_at": "2025-05-14",
                    "summary": "Bescheid über den Beitrag ab Juni 2025."
                });
                event_stream(format!("event: result\ndata: {result}\n\n"))
            }),
        )
        .route(
            "/v1/embeddings",
            post(|| async {
                let values = vec![1.0_f32; paperless_models::EMBEDDING_DIMENSION];
                Json(json!({"object": "list", "data": [{"embedding": values, "index": 0}]}))
            }),
        )
        .route(
            "/search",
            post(move |Json(body): Json<Value>| async move {
                searches.lock().unwrap().push(body);
                let result = json!({
                    "answer": "Der Beitrag beträgt ab 01.06.2025 212,50 Euro.",
                    "citations": [0],
                    "results": [{
                        "document": {
                            "document_id": 1, "filename": "bescheid.png", "title": "Beitragsbescheid 2025",
                            "sender": "IKK classic", "created_at": "2025-05-14T00:00:00Z",
                            "page_count": 1, "status": "READY"
                        },
                        "reason": "Beitrag ab 01.06.2025",
                        "passage": {
                            "chunk_id": 0, "page": 1, "char_start": 0, "char_end": 46,
                            "snippet": "Ihr Beitrag ab 01.06.2025 beträgt 212,50 Euro.", "score": 0.0, "kind": "page"
                        }
                    }]
                });
                event_stream(format!(
                    "event: progress\ndata: {{\"kind\":\"search\",\"label\":\"Searching “Beitrag”\"}}\n\n: keep-alive\n\nevent: result\ndata: {result}\n\n"
                ))
            }),
        )
}

/// Starts Paperless AGX itself on a free port and returns its address.
async fn start_archive(data_dir: &Path, agent: &str, embeddings: bool) -> String {
    let agent = Url::parse(&format!("{agent}/")).unwrap();
    let config = AppConfig {
        data_dir: data_dir.to_path_buf(),
        listen_addr: "127.0.0.1:0".parse().unwrap(),
        queue_capacity: 4,
        render_concurrency: 2,
        eager_thumbnail_pages: 3,
        page_dpi: 120,
        embeddings: embeddings.then(|| EmbeddingConfig {
            base_url: agent.join("v1").unwrap(),
            model: "google/gemini-embedding-2".into(),
            // Any variable that is set works as the key; the stand-in does not check it.
            api_key_env: "PATH".into(),
            max_concurrency: 1,
        }),
        agent: AgentConfig { url: agent },
        scanner: None,
    };
    serve(build_app(config).await.unwrap()).await
}

/// Uploads a one-page image and waits until the archive has indexed it.
async fn upload(archive: &str) -> u64 {
    let mut image = Cursor::new(Vec::new());
    DynamicImage::new_rgb8(16, 12)
        .write_to(&mut image, ImageFormat::Png)
        .unwrap();
    let boundary = "agx-test-boundary";
    let mut body = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"bescheid.png\"\r\nContent-Type: image/png\r\n\r\n"
    )
    .into_bytes();
    body.extend_from_slice(image.get_ref());
    body.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());

    let http = reqwest::Client::new();
    let response = http
        .post(format!("{archive}/api/documents"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(body)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), 201, "upload");
    let id = response.json::<Value>().await.unwrap()["document_id"]
        .as_u64()
        .unwrap();
    for _ in 0..1_200 {
        let document: Value = http
            .get(format!("{archive}/api/documents/{id}"))
            .send()
            .await
            .unwrap()
            .json()
            .await
            .unwrap();
        match document["status"].as_str() {
            Some("READY") => return id,
            Some("FAILED") => panic!("indexing failed: {}", document["last_error"]),
            _ => tokio::time::sleep(Duration::from_millis(25)).await,
        }
    }
    panic!("document {id} was not indexed in time");
}

/// Runs one agx command line against the server at `url`.
async fn agx(url: &str, arguments: &[&str]) -> Result<String, Failure> {
    let line = ["agx", "--url", url]
        .into_iter()
        .chain(arguments.iter().copied());
    let cli = Cli::try_parse_from(line).expect("the command line parses");
    paperless_cli::run(&cli, &mut |_| {}).await
}

#[tokio::test]
async fn searches_lists_reads_and_asks_a_real_archive() {
    let temporary = tempfile::tempdir().unwrap();
    let searches = Arc::new(Mutex::new(Vec::new()));
    let agent = serve(agent_service(Arc::clone(&searches))).await;
    let archive = start_archive(temporary.path(), &agent, true).await;
    let id = upload(&archive).await;
    let document = format!("[document {id}] {HEADLINE}");

    let found = agx(&archive, &["search", "Beitrag Kundennummer", "--keywords"])
        .await
        .unwrap();
    assert_eq!(
        found,
        format!("1 of 1 matching document.\n\n{document}\n{SUMMARY}\n  page 1: {PAGE_TEXT}")
    );
    // Nothing in the text contains this word, so only the embeddings can find the document.
    let by_meaning = agx(&archive, &["search", "Krankenversicherung"])
        .await
        .unwrap();
    assert!(by_meaning.contains(&document), "{by_meaning}");
    let exact = agx(&archive, &["search", "--exact", "212,50 euro"])
        .await
        .unwrap();
    assert!(exact.contains(&document), "{exact}");
    assert_eq!(
        agx(&archive, &["search", "--exact", "999,99 Euro"])
            .await
            .unwrap(),
        "No matching documents."
    );
    let too_short = agx(&archive, &["search", "--exact", "ab"])
        .await
        .unwrap_err();
    assert_eq!(
        (too_short.kind(), too_short.exit_code()),
        (FailureKind::Usage, 2)
    );

    let year = [
        "list",
        "--sender",
        "IKK classic",
        "--from",
        "2025-01-01",
        "--to",
        "2025-12-31",
    ];
    assert_eq!(
        agx(&archive, &year).await.unwrap(),
        format!("1 of 1 document.\n\n{document}\n{SUMMARY}")
    );
    assert_eq!(
        agx(&archive, &["list", "--from", "2026-01-01"])
            .await
            .unwrap(),
        "No documents match."
    );
    let misspelled = agx(&archive, &["list", "--sender", "ikk"])
        .await
        .unwrap_err();
    assert_eq!(misspelled.kind(), FailureKind::NotInArchive);
    assert_eq!(misspelled.message(), "no sender is spelled \"ikk\"");
    assert_eq!(
        misspelled.hint(),
        Some("Similar: \"IKK classic\". Run agx senders for all of them.")
    );
    let reversed = agx(
        &archive,
        &["list", "--from", "2025-06-01", "--to", "2025-05-01"],
    )
    .await
    .unwrap_err();
    assert_eq!(reversed.kind(), FailureKind::Usage);

    let id_text = id.to_string();
    assert_eq!(
        agx(&archive, &["read", &id_text]).await.unwrap(),
        format!("{document}\n{SUMMARY}\n\n--- page 1 ---\n{PAGE_TEXT}")
    );
    let read: Value =
        serde_json::from_str(&agx(&archive, &["read", &id_text, "--json"]).await.unwrap()).unwrap();
    assert_eq!(read["document"]["document_id"], id);
    assert_eq!(read["pages"], json!([{"page": 1, "text": PAGE_TEXT}]));
    let no_such_page = agx(&archive, &["read", &id_text, "--pages", "1-3"])
        .await
        .unwrap_err();
    assert_eq!(
        no_such_page.message(),
        format!("document {id} has 1 page; pages 2, 3 do not exist")
    );
    let no_such_document = agx(&archive, &["read", "999"]).await.unwrap_err();
    assert_eq!(no_such_document.kind(), FailureKind::Http(404));
    assert!(
        no_such_document.message().contains("999"),
        "{no_such_document}"
    );
    assert!(no_such_document.hint().is_some());

    assert_eq!(agx(&archive, &["senders"]).await.unwrap(), "IKK classic");
    assert_eq!(
        agx(&archive, &["status"]).await.unwrap(),
        format!(
            "server: ok at {archive}\n\
             archive: 1 document, dated 2025-05-14 to 2025-05-14\n\
             search: by keywords and by meaning (google/gemini-embedding-2)\n\
             ask: available"
        )
    );

    let question = [
        "agx",
        "--url",
        &archive,
        "ask",
        "Wie hoch ist mein Beitrag?",
        "--to",
        "2025-12-31",
    ];
    let mut lookups = Vec::new();
    let answer = paperless_cli::run(&Cli::try_parse_from(question).unwrap(), &mut |label| {
        lookups.push(label.to_owned());
    })
    .await
    .unwrap();
    assert_eq!(lookups, ["Searching “Beitrag”"]);
    assert_eq!(
        answer,
        "Answer: Der Beitrag beträgt ab 01.06.2025 212,50 Euro. (stated by document 1)\n\
         \n\
         Documents, best first:\n\
         [document 1] Beitragsbescheid 2025 · from IKK classic · dated 2025-05-14 · 1 page\n\
         \x20 page 1: Ihr Beitrag ab 01.06.2025 beträgt 212,50 Euro.\n\
         \x20 why: Beitrag ab 01.06.2025"
    );
    let asked = searches.lock().unwrap().clone();
    assert_eq!(asked.len(), 1);
    assert_eq!(asked[0]["query"], "Wie hoch ist mein Beitrag?");
    assert_eq!(asked[0]["created_to"], "2025-12-31T23:59:59.999Z");
    assert_eq!(asked[0]["sender"], Value::Null);
}

#[tokio::test]
async fn says_what_to_do_when_a_part_of_the_archive_is_off() {
    let temporary = tempfile::tempdir().unwrap();
    let archive = start_archive(temporary.path(), &closed_address(), false).await;

    let by_meaning = agx(&archive, &["search", "Beitrag"]).await.unwrap_err();
    assert_eq!(by_meaning.kind(), FailureKind::Http(503));
    assert_eq!(by_meaning.message(), "embedding model is not configured");
    assert!(by_meaning.hint().unwrap().contains("--keywords"));
    assert_eq!(
        agx(&archive, &["search", "Beitrag", "--keywords"])
            .await
            .unwrap(),
        "No matching documents."
    );

    let ask = agx(&archive, &["ask", "Wie hoch ist mein Beitrag?"])
        .await
        .unwrap_err();
    assert_eq!(ask.kind(), FailureKind::Http(503));
    assert_eq!(ask.message(), "the search agent service is not reachable");
    assert_eq!(
        ask.hint(),
        Some("agx search, agx list and agx read work without the agent.")
    );

    assert_eq!(
        agx(&archive, &["status"]).await.unwrap(),
        format!(
            "server: ok at {archive}\n\
             archive: no documents yet\n\
             search: by keywords only; add --keywords (no embedding model is configured)\n\
             ask: unavailable, the search agent service does not answer"
        )
    );
    assert_eq!(
        agx(&archive, &["senders"]).await.unwrap(),
        "No document has a sender yet."
    );
}

/// A server from before agx: it hides why a part is unavailable and does not report the agent.
fn older_server() -> Router {
    Router::new()
        .route(
            "/api/health",
            get(|| async {
                Json(json!({
                    "status": "ok", "embedding_configured": true,
                    "embedding_model": "google/gemini-embedding-2", "scanner_configured": false
                }))
            }),
        )
        .route(
            "/api/documents",
            get(|| async { Json(json!({"items": [], "page": 1, "page_size": 1, "total": 0})) }),
        )
        .route(
            "/api/search",
            post(|| async {
                (
                    StatusCode::SERVICE_UNAVAILABLE,
                    Json(json!({"error": "internal server error"})),
                )
            }),
        )
        .route(
            "/api/search/agent",
            post(|Json(body): Json<Value>| async move {
                let planning = "event: progress\ndata: {\"kind\":\"thinking\",\"label\":\"Planning the search\"}\n\n";
                let failure = "event: error\ndata: {\"message\":\"the search agent ran out of time after 90 seconds\"}\n\n";
                event_stream(match body["query"].as_str() {
                    Some("fails") => format!("{planning}{failure}"),
                    _ => planning.to_owned(),
                })
            }),
        )
        .route(
            "/api/senders",
            get(|| async {
                tokio::time::sleep(Duration::from_secs(30)).await;
                Json(json!([]))
            }),
        )
}

#[tokio::test]
async fn copes_with_older_servers_failing_agents_and_wrong_addresses() {
    let older = serve(older_server()).await;
    let status = agx(&older, &["status"]).await.unwrap();
    assert!(
        status.ends_with("ask: unknown, this server does not report it"),
        "{status}"
    );
    let hidden = agx(&older, &["search", "Beitrag"]).await.unwrap_err();
    assert_eq!(hidden.message(), "internal server error");
    assert!(hidden.hint().unwrap().contains("--keywords"));

    let failed = agx(&older, &["ask", "fails"]).await.unwrap_err();
    assert_eq!(failed.kind(), FailureKind::Agent);
    assert_eq!(
        failed.message(),
        "the search agent ran out of time after 90 seconds"
    );
    assert!(failed.hint().is_some());
    let silent = agx(&older, &["ask", "stops"]).await.unwrap_err();
    assert_eq!(silent.kind(), FailureKind::Agent);
    assert_eq!(
        silent.message(),
        "the search agent closed its stream without a result"
    );

    let stalled = agx(&older, &["senders", "--timeout", "1"])
        .await
        .unwrap_err();
    assert_eq!(stalled.kind(), FailureKind::TimedOut);

    let website = serve(Router::new().fallback(|| async { "<html>not Paperless</html>" })).await;
    let foreign = agx(&website, &["status"]).await.unwrap_err();
    assert_eq!(foreign.kind(), FailureKind::Protocol);

    let nobody = agx(&closed_address(), &["status"]).await.unwrap_err();
    assert_eq!(
        (nobody.kind(), nobody.exit_code()),
        (FailureKind::Unreachable, 1)
    );
    assert!(nobody.hint().unwrap().contains("PAPERLESS_URL"));

    let not_http = agx("ftp://archive", &["status"]).await.unwrap_err();
    assert_eq!(
        (not_http.kind(), not_http.exit_code()),
        (FailureKind::Usage, 2)
    );
}

#[test]
fn the_binary_keeps_results_and_errors_apart() {
    let agx = env!("CARGO_BIN_EXE_agx");
    let unreachable = Command::new(agx)
        .args(["--url", &closed_address(), "search", "Beitrag"])
        .env_remove("PAPERLESS_URL")
        .output()
        .unwrap();
    assert_eq!(unreachable.status.code(), Some(1));
    assert!(
        unreachable.stdout.is_empty(),
        "nothing on stdout when it fails"
    );
    let stderr = String::from_utf8(unreachable.stderr).unwrap();
    assert!(
        stderr.starts_with("error: no Paperless AGX server answers at http://127.0.0.1:"),
        "{stderr}"
    );
    assert!(stderr.contains("--url or PAPERLESS_URL"), "{stderr}");

    let usage = Command::new(agx).args(["read", "abc"]).output().unwrap();
    assert_eq!(usage.status.code(), Some(2));

    let help = Command::new(agx).arg("--help").output().unwrap();
    assert_eq!(help.status.code(), Some(0));
    let help = String::from_utf8(help.stdout).unwrap();
    for part in [
        "search",
        "list",
        "read",
        "ask",
        "senders",
        "status",
        "Which command to use:",
    ] {
        assert!(help.contains(part), "--help mentions {part}");
    }
}
