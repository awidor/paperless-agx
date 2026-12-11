use std::{
    collections::HashMap,
    io,
    path::PathBuf,
    time::{Duration, UNIX_EPOCH},
};

use anyhow::{Context, Result};
use axum::{
    Json,
    body::Body,
    extract::{Multipart, Path, Query, State},
    http::{HeaderMap, StatusCode, header},
    response::{IntoResponse, Response},
};
use chrono::{DateTime, Utc};
use futures::TryStreamExt;
use paperless_models::{
    AgentSearchRequest, Document, DocumentPageResult, DocumentPatch, DocumentQuery, DocumentSort,
    HealthResponse, IngestionStatus, MediaType, MetadataSource, PageInfo, PassageKind,
    ScanProgress, ScanRequest, ScanResult, SearchHit, SearchPassage, SearchRequest, SearchResponse,
    UploadMetadata,
};
use paperless_search::{RankedChunk, collapse_to_documents, reciprocal_rank_fusion};
use paperless_storage::{ChunkMatch, SearchFilter, StoredObject, hash_hex};
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio_util::io::{ReaderStream, StreamReader};
use url::Url;

use crate::{AgentConfig, AppState};

/// Forwards agent searches to the search agent service and streams its events back.
#[derive(Clone)]
pub struct AgentProxy {
    client: reqwest::Client,
    endpoint: Url,
    health_endpoint: Url,
}

impl AgentProxy {
    pub fn new(config: &AgentConfig) -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .connect_timeout(Duration::from_secs(5))
                .build()
                .context("build search agent client")?,
            endpoint: config.url.join("search").context("search agent URL")?,
            health_endpoint: config
                .url
                .join("health")
                .context("search agent health URL")?,
        })
    }

    /// How long `/api/health` waits for the agent service before reporting it as unreachable.
    const HEALTH_TIMEOUT: Duration = Duration::from_secs(2);

    /// Whether the agent service answers its health check right now.
    async fn is_reachable(&self) -> bool {
        self.client
            .get(self.health_endpoint.clone())
            .timeout(Self::HEALTH_TIMEOUT)
            .send()
            .await
            .is_ok_and(|response| response.status().is_success())
    }
}

pub async fn health(State(state): State<AppState>) -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "ok",
        embedding_configured: state.embeddings.is_some(),
        embedding_model: state.embedding_model.clone(),
        scanner_configured: state.scanner.is_some(),
        agent_reachable: state.agent.is_reachable().await,
    })
}

pub async fn upload_document(
    State(state): State<AppState>,
    mut multipart: Multipart,
) -> Result<impl IntoResponse, AppError> {
    let mut filename = None;
    let mut title = None;
    let mut created_at = None;
    let mut stored = None;

    while let Some(field) = multipart
        .next_field()
        .await
        .map_err(|error| AppError::bad_request(error.into()))?
    {
        let name = field.name().unwrap_or_default().to_owned();
        match name.as_str() {
            "file" => {
                if stored.is_some() {
                    return Err(AppError::bad_request(anyhow::anyhow!(
                        "upload must contain exactly one file"
                    )));
                }
                filename = Some(field.file_name().unwrap_or("upload").to_owned());
                let stream = field.map_err(io::Error::other);
                let reader = StreamReader::new(stream);
                stored = Some(state.objects.store(reader).await?);
            }
            "title" => {
                title = nonempty(
                    field
                        .text()
                        .await
                        .map_err(|error| AppError::bad_request(error.into()))?,
                );
            }
            "created_at" => {
                let value = field
                    .text()
                    .await
                    .map_err(|error| AppError::bad_request(error.into()))?;
                created_at = nonempty(value)
                    .map(|value| {
                        DateTime::parse_from_rfc3339(&value).map(|value| value.with_timezone(&Utc))
                    })
                    .transpose()
                    .map_err(|error| AppError::bad_request(error.into()))?;
            }
            _ => {}
        }
    }

    let stored =
        stored.ok_or_else(|| AppError::bad_request(anyhow::anyhow!("missing file field")))?;
    let metadata = UploadMetadata {
        filename: filename.unwrap_or_else(|| "upload".into()),
        title,
        created_at,
    };
    let (status, document) = add_document(&state, stored, metadata).await?;
    Ok((status, Json(document)))
}

/// Adds a stored file to the library and queues it for reading. A file already in the library
/// is not added twice: the existing document comes back with `200 OK` instead of `201 Created`.
async fn add_document(
    state: &AppState,
    stored: StoredObject,
    metadata: UploadMetadata,
) -> Result<(StatusCode, Document), AppError> {
    if stored.file_size == 0 {
        remove_unreferenced_object(&stored).await;
        return Err(AppError::bad_request(anyhow::anyhow!(
            "uploaded file is empty"
        )));
    }
    let media_type = match detect_media_type(&stored.prefix) {
        Ok(media_type) => media_type,
        Err(error) => {
            remove_unreferenced_object(&stored).await;
            return Err(AppError::bad_request(error));
        }
    };

    let _commit = state.upload_commit.lock().await;
    if let Some(existing) = state.documents.find_by_hash(&stored.content_hash).await? {
        let merged = state
            .documents
            .merge_missing_upload_metadata(&existing, &metadata)
            .await?;
        return Ok((StatusCode::OK, merged));
    }

    let now = Utc::now();
    let document = Document {
        document_id: state.documents.allocate_id(),
        content_hash: stored.content_hash,
        media_type,
        filename: metadata.filename,
        title_source: metadata.title.as_ref().map(|_| MetadataSource::Manual),
        created_at_source: metadata.created_at.map(|_| MetadataSource::Manual),
        sender_source: None,
        title: metadata.title,
        sender: None,
        created_at: metadata.created_at,
        added_at: now,
        updated_at: now,
        page_count: 0,
        file_size: stored.file_size,
        status: IngestionStatus::Stored,
        last_error: None,
        retry_count: 0,
        deleted_at: None,
        summary: None,
    };
    state.documents.insert(&document).await?;
    state.ingestion.enqueue(document.document_id).await?;
    Ok((StatusCode::CREATED, document))
}

/// Scans from the configured printer and adds every page scanned as one PDF document.
/// Streams server-sent events: `progress` (ScanProgress) after each page, then one `result`
/// (ScanResult) or `error`. The scan runs to the end even if the client goes away, so a stack
/// in the feeder is never left half-scanned.
pub async fn scan(
    State(state): State<AppState>,
    Json(request): Json<ScanRequest>,
) -> Result<Response, AppError> {
    let scanner = state.scanner.clone().ok_or_else(|| {
        AppError::service_unavailable(anyhow::anyhow!("no scanner is configured"))
    })?;
    if !paperless_scanner::SUPPORTED_DPI.contains(&request.dpi) {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "dpi must be one of {:?}",
            paperless_scanner::SUPPORTED_DPI
        )));
    }
    let running = state
        .scan_running
        .clone()
        .try_lock_owned()
        .map_err(|_| AppError::conflict(anyhow::anyhow!("a scan is already running")))?;
    let (events, receiver) = tokio::sync::mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        let _running = running;
        let progress = events.clone();
        let outcome = scan_into_library(&state, &scanner, request, move |pages| {
            let _ = progress.send(server_event("progress", &ScanProgress { pages }));
        })
        .await;
        let event = match outcome {
            Ok(result) => {
                tracing::info!(
                    document_id = result.document.document_id,
                    pages = result.pages,
                    "scan added"
                );
                server_event("result", &result)
            }
            Err(ScanFailure::Scanner(error)) => {
                tracing::warn!(%error, "scan failed");
                server_event(
                    "error",
                    &serde_json::json!({ "message": error.to_string() }),
                )
            }
            Err(ScanFailure::Library(error)) => {
                tracing::error!(error = %format!("{error:#}"), "scanned pages could not be added");
                server_event(
                    "error",
                    &serde_json::json!({ "message": "The pages were scanned but could not be added to the library." }),
                )
            }
        };
        let _ = events.send(event);
    });
    let stream = futures::stream::unfold(receiver, |mut receiver| async move {
        receiver
            .recv()
            .await
            .map(|event| (Ok::<_, std::convert::Infallible>(event), receiver))
    });
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(stream))
        .context("build scan stream")
        .map_err(AppError::from)
}

enum ScanFailure {
    Scanner(paperless_scanner::ScanError),
    Library(anyhow::Error),
}

impl From<anyhow::Error> for ScanFailure {
    fn from(error: anyhow::Error) -> Self {
        Self::Library(error)
    }
}

async fn scan_into_library(
    state: &AppState,
    scanner: &paperless_scanner::Scanner,
    request: ScanRequest,
    on_page: impl FnMut(u32) + Send,
) -> Result<ScanResult, ScanFailure> {
    let settings = paperless_scanner::ScanSettings {
        source: request.source,
        dpi: request.dpi,
        duplex: request.duplex,
    };
    let pages = scanner
        .scan(settings, on_page)
        .await
        .map_err(ScanFailure::Scanner)?;
    let count = pages.len() as u32;
    let pdf =
        tokio::task::spawn_blocking(move || paperless_scanner::render_pdf(&pages, request.mode))
            .await
            .context("render scanned pages")?
            .map_err(ScanFailure::Scanner)?;
    let stored = state.objects.store(pdf.as_slice()).await?;
    let metadata = UploadMetadata {
        filename: format!(
            "Scan {}.pdf",
            chrono::Local::now().format("%Y-%m-%d %H.%M.%S")
        ),
        title: None,
        created_at: None,
    };
    let (_, document) = add_document(state, stored, metadata)
        .await
        .map_err(|error| ScanFailure::Library(error.source))?;
    Ok(ScanResult {
        document,
        pages: count,
    })
}

fn server_event(event: &str, data: &impl serde::Serialize) -> String {
    let data = serde_json::to_string(data).expect("scan events serialize");
    format!("event: {event}\ndata: {data}\n\n")
}

pub async fn list_documents(
    State(state): State<AppState>,
    Query(query): Query<DocumentQuery>,
) -> Result<Json<DocumentPageResult>, AppError> {
    if query.page == 0 || !(1..=100).contains(&query.page_size) {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "page must start at one and page_size must be between 1 and 100"
        )));
    }
    let mut documents = state
        .documents
        .list_active()
        .await?
        .into_iter()
        .filter(|document| {
            query
                .query
                .as_deref()
                .is_none_or(|value| metadata_matches(document, value))
                && query
                    .sender
                    .as_ref()
                    .is_none_or(|value| document.sender.as_ref() == Some(value))
                && query
                    .created_from
                    .is_none_or(|date| document.created_at.is_some_and(|value| value >= date))
                && query
                    .created_to
                    .is_none_or(|date| document.created_at.is_some_and(|value| value <= date))
        })
        .collect::<Vec<_>>();
    sort_documents(&mut documents, query.sort);
    let total = documents.len() as u64;
    let start = ((query.page - 1) * query.page_size) as usize;
    let items = documents
        .into_iter()
        .skip(start)
        .take(query.page_size as usize)
        .collect();
    Ok(Json(DocumentPageResult {
        items,
        page: query.page,
        page_size: query.page_size,
        total,
    }))
}

pub async fn get_document(
    State(state): State<AppState>,
    Path(document_id): Path<u64>,
) -> Result<Json<Document>, AppError> {
    Ok(Json(active_document(&state, document_id).await?))
}

pub async fn patch_document(
    State(state): State<AppState>,
    Path(document_id): Path<u64>,
    Json(patch): Json<DocumentPatch>,
) -> Result<Json<Document>, AppError> {
    active_document(&state, document_id).await?;
    state
        .metadata
        .apply_manual(document_id, patch)
        .await
        .map(Json)
        .map_err(AppError::bad_request)
}

pub async fn delete_document(
    State(state): State<AppState>,
    Path(document_id): Path<u64>,
) -> Result<StatusCode, AppError> {
    active_document(&state, document_id).await?;
    state.documents.soft_delete(document_id).await?;
    state.cleanup.enqueue(document_id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn senders(State(state): State<AppState>) -> Result<Json<Vec<String>>, AppError> {
    Ok(Json(state.documents.senders().await?))
}

pub async fn search(
    State(state): State<AppState>,
    Json(request): Json<SearchRequest>,
) -> Result<Json<SearchResponse>, AppError> {
    if request.query.trim().is_empty() {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "search query must not be empty"
        )));
    }
    if request.page == 0 || !(1..=100).contains(&request.page_size) {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "page must start at one and page_size must be between 1 and 100"
        )));
    }
    let filter = search_filter(&request);
    let (lexical, vector) = if request.exact {
        let exact = state
            .chunks
            .exact_candidates(&request.query, filter, 100)
            .await?;
        (exact, Vec::new())
    } else if !request.semantic {
        let lexical = state
            .chunks
            .lexical_candidates(&request.query, filter, 50)
            .await?;
        (lexical, Vec::new())
    } else {
        let embeddings = state.embeddings.as_ref().ok_or_else(|| {
            AppError::service_unavailable(anyhow::anyhow!("embedding model is not configured"))
        })?;
        let query_embedding = embeddings
            .embed_query(request.query.trim().to_owned())
            .await?;
        let lexical = state
            .chunks
            .lexical_candidates(&request.query, filter.clone(), 50)
            .await?;
        let vector = state
            .chunks
            .vector_candidates(&query_embedding, filter, 50)
            .await?;
        (lexical, vector)
    };
    let (lexical, vector) = if request.summaries {
        (lexical, vector)
    } else {
        let pages_only = |matches: Vec<ChunkMatch>| {
            matches
                .into_iter()
                .filter(|candidate| !candidate.chunk.is_summary())
                .collect::<Vec<_>>()
        };
        (pages_only(lexical), pages_only(vector))
    };
    let ranked = |matches: Vec<ChunkMatch>| {
        matches
            .into_iter()
            .map(|candidate| RankedChunk {
                chunk_id: candidate.chunk.chunk_id,
                document_id: candidate.chunk.document_id,
                rank: candidate.rank,
                score: candidate.score,
            })
            .collect::<Vec<_>>()
    };
    let fused = reciprocal_rank_fusion(&ranked(lexical), &ranked(vector), 60.0);
    let ranked_documents = collapse_to_documents(&fused);
    let mut passage_hits: HashMap<u64, Vec<(u64, f32)>> = HashMap::new();
    for hit in &fused {
        let passages = passage_hits.entry(hit.document_id).or_default();
        if passages.len() < 3 {
            passages.push((hit.chunk_id, hit.score));
        }
    }
    let mut documents = Vec::with_capacity(ranked_documents.len());
    for hit in ranked_documents {
        let Some(document) = state.documents.get(hit.document_id).await? else {
            continue;
        };
        if document.deleted_at.is_none() {
            documents.push((hit, document));
        }
    }
    let total = documents.len() as u64;
    let start = ((request.page - 1) * request.page_size) as usize;
    let mut items = Vec::new();
    for (hit, document) in documents
        .into_iter()
        .skip(start)
        .take(request.page_size as usize)
    {
        let mut passages = Vec::new();
        for &(chunk_id, score) in passage_hits.get(&hit.document_id).into_iter().flatten() {
            let Some(chunk) = state.chunks.get(chunk_id).await? else {
                continue;
            };
            passages.push(SearchPassage {
                chunk_id,
                page: chunk.page_start,
                char_start: chunk.char_start,
                char_end: chunk.char_end,
                kind: if chunk.is_summary() {
                    PassageKind::Summary
                } else {
                    PassageKind::Page
                },
                snippet: chunk.text,
                score,
            });
        }
        let Some(best) = passages.first() else {
            continue;
        };
        items.push(SearchHit {
            document,
            best_chunk_id: best.chunk_id,
            page: best.page,
            snippet: best.snippet.clone(),
            score: best.score,
            passages,
        });
    }
    Ok(Json(SearchResponse {
        items,
        page: request.page,
        page_size: request.page_size,
        total,
    }))
}

/// Streams the search agent's server-sent events: `progress` while it looks things up, then
/// one `result` or `error`.
pub async fn agent_search(
    State(state): State<AppState>,
    Json(request): Json<AgentSearchRequest>,
) -> Result<Response, AppError> {
    let agent = &state.agent;
    if request.query.trim().is_empty() {
        return Err(AppError::bad_request(anyhow::anyhow!(
            "search query must not be empty"
        )));
    }
    let response = agent
        .client
        .post(agent.endpoint.clone())
        .json(&request)
        .send()
        .await
        .map_err(|error| {
            AppError::service_unavailable(
                anyhow::Error::from(error).context("the search agent service is not reachable"),
            )
        })?;
    let status = response.status();
    if !status.is_success() {
        let body = response.text().await.unwrap_or_default();
        return Err(AppError::service_unavailable(anyhow::anyhow!(
            "search agent failed with {status}: {body}"
        )));
    }
    Response::builder()
        .header(header::CONTENT_TYPE, "text/event-stream")
        .header(header::CACHE_CONTROL, "no-cache")
        .header("x-accel-buffering", "no")
        .body(Body::from_stream(response.bytes_stream()))
        .context("build search agent stream")
        .map_err(AppError::from)
}

pub async fn openapi() -> Json<serde_json::Value> {
    Json(
        serde_json::from_str(include_str!("../../../openapi.json"))
            .expect("committed OpenAPI schema must be valid JSON"),
    )
}

pub async fn get_file(
    State(state): State<AppState>,
    Path(document_id): Path<u64>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let document = active_document(&state, document_id).await?;
    stream_file(
        state.objects.path(&document.content_hash),
        FileAsset::Original(&document),
        &headers,
    )
    .await
}

pub async fn get_pages(
    State(state): State<AppState>,
    Path(document_id): Path<u64>,
) -> Result<Json<Vec<PageInfo>>, AppError> {
    let document = active_document(&state, document_id).await?;
    let stored_pages: std::collections::HashMap<_, _> = state
        .pages
        .list(document_id)
        .await?
        .into_iter()
        .map(|page| (page.page, page))
        .collect();
    let pages = (1..=document.page_count)
        .map(|page| PageInfo {
            page,
            thumbnail_ready: state
                .layout
                .thumbnail_path(document.document_id, page)
                .is_file(),
            text: stored_pages.get(&page).map(|stored| stored.text.clone()),
            blocks: stored_pages
                .get(&page)
                .map(|stored| stored.blocks.clone())
                .unwrap_or_default(),
            html: stored_pages
                .get(&page)
                .and_then(|stored| stored.html.clone()),
        })
        .collect();
    Ok(Json(pages))
}

pub async fn get_thumbnail(
    State(state): State<AppState>,
    Path((document_id, page)): Path<(u64, u32)>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let document = active_document(&state, document_id).await?;
    let path = state
        .previews
        .ensure_thumbnail(&document, page)
        .await
        .map_err(AppError::bad_request)?;
    stream_file(path, FileAsset::Preview, &headers).await
}

pub async fn get_page_image(
    State(state): State<AppState>,
    Path((document_id, page)): Path<(u64, u32)>,
    headers: HeaderMap,
) -> Result<Response, AppError> {
    let document = active_document(&state, document_id).await?;
    let path = state
        .previews
        .ensure_page_image(&document, page)
        .await
        .map_err(AppError::bad_request)?;
    stream_file(path, FileAsset::Preview, &headers).await
}

pub async fn retry_document(
    State(state): State<AppState>,
    Path(document_id): Path<u64>,
) -> Result<Json<Document>, AppError> {
    active_document(&state, document_id).await?;
    state
        .ingestion
        .retry(document_id)
        .await
        .map_err(AppError::bad_request)?;
    let document = state
        .documents
        .get(document_id)
        .await?
        .context("document disappeared after retry")?;
    Ok(Json(document))
}

fn sort_documents(documents: &mut [Document], sort: DocumentSort) {
    documents.sort_by(|left, right| match sort {
        DocumentSort::DocumentDateDesc => right
            .created_at
            .unwrap_or(right.added_at)
            .cmp(&left.created_at.unwrap_or(left.added_at))
            .then_with(|| right.document_id.cmp(&left.document_id)),
        DocumentSort::DocumentDateAsc => left
            .created_at
            .unwrap_or(left.added_at)
            .cmp(&right.created_at.unwrap_or(right.added_at))
            .then_with(|| left.document_id.cmp(&right.document_id)),
        DocumentSort::AddedDateDesc => right
            .added_at
            .cmp(&left.added_at)
            .then_with(|| right.document_id.cmp(&left.document_id)),
        DocumentSort::AddedDateAsc => left
            .added_at
            .cmp(&right.added_at)
            .then_with(|| left.document_id.cmp(&right.document_id)),
        DocumentSort::TitleAsc => left
            .title
            .as_deref()
            .unwrap_or("")
            .cmp(right.title.as_deref().unwrap_or(""))
            .then_with(|| left.document_id.cmp(&right.document_id)),
        DocumentSort::TitleDesc => right
            .title
            .as_deref()
            .unwrap_or("")
            .cmp(left.title.as_deref().unwrap_or(""))
            .then_with(|| right.document_id.cmp(&left.document_id)),
        DocumentSort::SenderAsc => left
            .sender
            .as_deref()
            .unwrap_or("")
            .cmp(right.sender.as_deref().unwrap_or(""))
            .then_with(|| left.document_id.cmp(&right.document_id)),
        DocumentSort::SenderDesc => right
            .sender
            .as_deref()
            .unwrap_or("")
            .cmp(left.sender.as_deref().unwrap_or(""))
            .then_with(|| right.document_id.cmp(&left.document_id)),
        DocumentSort::FileSizeAsc => left
            .file_size
            .cmp(&right.file_size)
            .then_with(|| left.document_id.cmp(&right.document_id)),
        DocumentSort::FileSizeDesc => right
            .file_size
            .cmp(&left.file_size)
            .then_with(|| right.document_id.cmp(&left.document_id)),
    });
}

fn metadata_matches(document: &Document, query: &str) -> bool {
    let terms = query
        .split_whitespace()
        .map(str::to_lowercase)
        .collect::<Vec<_>>();
    terms.is_empty()
        || terms.iter().all(|term| {
            [
                Some(document.filename.as_str()),
                document.title.as_deref(),
                document.sender.as_deref(),
            ]
            .into_iter()
            .flatten()
            .any(|value| value.to_lowercase().contains(term))
        })
}

fn search_filter(request: &SearchRequest) -> SearchFilter {
    SearchFilter {
        sender: request.sender.clone(),
        created_from: request.created_from,
        created_to: request.created_to,
    }
}

async fn active_document(state: &AppState, document_id: u64) -> Result<Document, AppError> {
    state
        .documents
        .get(document_id)
        .await?
        .filter(|document| document.deleted_at.is_none())
        .ok_or_else(|| {
            AppError::not_found(anyhow::anyhow!("document {document_id} does not exist"))
        })
}

enum FileAsset<'a> {
    Original(&'a Document),
    Preview,
}

fn matches_if_none_match(headers: &HeaderMap, etag: Option<&str>) -> bool {
    fn opaque_tag(tag: &[u8]) -> &[u8] {
        tag.strip_prefix(b"W/").unwrap_or(tag)
    }
    let expected = etag.map(|tag| opaque_tag(tag.as_bytes()));
    headers.get_all(header::IF_NONE_MATCH).iter().any(|value| {
        let value = value.as_bytes().trim_ascii();
        if value == b"*" {
            return true;
        }
        // Commas delimit tags only outside the quoted opaque value.
        let mut quoted = false;
        value
            .split(|&byte| {
                if byte == b'"' {
                    quoted = !quoted;
                }
                byte == b',' && !quoted
            })
            .any(|tag| Some(opaque_tag(tag.trim_ascii())) == expected)
    })
}

async fn stream_file(
    path: PathBuf,
    asset: FileAsset<'_>,
    headers: &HeaderMap,
) -> Result<Response, AppError> {
    let mut file = tokio::fs::File::open(&path)
        .await
        .with_context(|| format!("open file {}", path.display()))?;
    let metadata = file.metadata().await?;
    let length = metadata.len();
    let etag = match asset {
        FileAsset::Original(document) => Some(format!("\"{}\"", hash_hex(&document.content_hash))),
        // A preview can be regenerated with another renderer or DPI.
        FileAsset::Preview => metadata
            .modified()
            .ok()
            .and_then(|modified| modified.duration_since(UNIX_EPOCH).ok())
            .map(|modified| format!("W/\"{:x}-{length:x}\"", modified.as_nanos())),
    };

    // Revalidate even fresh copies so a deletion is checked by active_document.
    let mut response = Response::builder().header(header::CACHE_CONTROL, "private, no-cache");
    if let Some(etag) = &etag {
        response = response.header(header::ETAG, etag);
    }
    let response = if matches_if_none_match(headers, etag.as_deref()) {
        response
            .status(StatusCode::NOT_MODIFIED)
            .body(Body::empty())
    } else {
        let content_type = match asset {
            FileAsset::Original(document) if document.media_type == MediaType::Pdf => {
                "application/pdf"
            }
            FileAsset::Original(_) => image_mime(&mut file).await?,
            FileAsset::Preview => "image/webp",
        };
        response
            .header(header::CONTENT_TYPE, content_type)
            .header(header::CONTENT_LENGTH, length)
            .body(Body::from_stream(ReaderStream::new(file)))
    };
    response
        .context("build file response")
        .map_err(AppError::internal)
}

fn detect_media_type(prefix: &[u8]) -> Result<MediaType> {
    let kind = infer::get(prefix).context("file type is not recognized")?;
    match kind.mime_type() {
        "application/pdf" => Ok(MediaType::Pdf),
        "image/png" | "image/jpeg" | "image/tiff" | "image/webp" => Ok(MediaType::Image),
        mime => anyhow::bail!("unsupported file type: {mime}"),
    }
}

async fn image_mime(file: &mut tokio::fs::File) -> Result<&'static str, AppError> {
    let mut prefix = [0_u8; 512];
    let read = file.read(&mut prefix).await?;
    file.rewind().await?;
    let kind = infer::get(&prefix[..read]).ok_or_else(|| {
        AppError::internal(anyhow::anyhow!("stored image type is not recognized"))
    })?;
    match kind.mime_type() {
        mime @ ("image/png" | "image/jpeg" | "image/tiff" | "image/webp") => Ok(mime),
        mime => Err(AppError::internal(anyhow::anyhow!(
            "unsupported stored image format: {mime}"
        ))),
    }
}

async fn remove_unreferenced_object(stored: &StoredObject) {
    if !stored.existed {
        let _ = tokio::fs::remove_file(&stored.path).await;
    }
}

fn nonempty(value: String) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

#[derive(Debug)]
pub struct AppError {
    status: StatusCode,
    source: anyhow::Error,
}

impl AppError {
    fn bad_request(source: anyhow::Error) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            source,
        }
    }

    fn not_found(source: anyhow::Error) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            source,
        }
    }

    fn conflict(source: anyhow::Error) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            source,
        }
    }

    fn service_unavailable(source: anyhow::Error) -> Self {
        Self {
            status: StatusCode::SERVICE_UNAVAILABLE,
            source,
        }
    }

    fn internal(source: anyhow::Error) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            source,
        }
    }
}

impl<E> From<E> for AppError
where
    E: Into<anyhow::Error>,
{
    fn from(error: E) -> Self {
        Self::internal(error.into())
    }
}

impl IntoResponse for AppError {
    fn into_response(self) -> Response {
        if self.status.is_server_error() {
            tracing::error!(error = %self.source, "request failed");
        }
        // A part that is switched off or not answering (embeddings, the agent, the scanner)
        // says so, because the caller can act on it. Unexpected failures stay opaque.
        let message = if self.status == StatusCode::INTERNAL_SERVER_ERROR {
            "internal server error".to_owned()
        } else {
            self.source.to_string()
        };
        (self.status, Json(serde_json::json!({ "error": message }))).into_response()
    }
}
