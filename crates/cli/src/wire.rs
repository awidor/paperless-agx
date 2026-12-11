//! The parts of the server's JSON that agx reads.
//!
//! Fields agx does not use are ignored and most others may be missing, so agx keeps working
//! with servers a little older or newer than itself.

use serde::Deserialize;

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct Document {
    pub(crate) document_id: u64,
    #[serde(default)]
    pub(crate) filename: String,
    #[serde(default)]
    pub(crate) title: Option<String>,
    #[serde(default)]
    pub(crate) sender: Option<String>,
    #[serde(default)]
    pub(crate) created_at: Option<String>,
    #[serde(default)]
    pub(crate) added_at: Option<String>,
    #[serde(default)]
    pub(crate) page_count: u32,
    #[serde(default)]
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) last_error: Option<String>,
    #[serde(default)]
    pub(crate) summary: Option<String>,
}

impl Document {
    /// The day the document was written, as `YYYY-MM-DD`.
    pub(crate) fn day(&self) -> Option<&str> {
        self.created_at.as_deref().and_then(|at| at.get(..10))
    }

    /// The day it was written or, when that is unknown, the day it was added.
    pub(crate) fn day_or_added(&self) -> Option<&str> {
        self.day()
            .or_else(|| self.added_at.as_deref().and_then(|at| at.get(..10)))
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct DocumentList {
    pub(crate) items: Vec<Document>,
    pub(crate) total: u64,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub(crate) struct Passage {
    #[serde(default)]
    pub(crate) page: u32,
    #[serde(default)]
    pub(crate) snippet: String,
    #[serde(default)]
    kind: String,
}

impl Passage {
    /// The document's summary is printed with the document, not as a page passage.
    pub(crate) fn is_summary(&self) -> bool {
        self.kind == "summary"
    }
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SearchHit {
    pub(crate) document: Document,
    #[serde(default)]
    pub(crate) passages: Vec<Passage>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct SearchResponse {
    pub(crate) items: Vec<SearchHit>,
    pub(crate) total: u64,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct PageInfo {
    pub(crate) page: u32,
    #[serde(default)]
    pub(crate) text: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct Health {
    #[serde(default)]
    pub(crate) embedding_configured: bool,
    #[serde(default)]
    pub(crate) embedding_model: String,
    /// Missing on servers that do not check the agent service yet.
    #[serde(default)]
    pub(crate) agent_reachable: Option<bool>,
}

#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AgentItem {
    pub(crate) document: Document,
    #[serde(default)]
    pub(crate) reason: String,
    #[serde(default)]
    pub(crate) passage: Passage,
}

/// The `result` event of an agent search.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AgentResult {
    #[serde(default)]
    pub(crate) answer: Option<String>,
    /// Indexes into `results` of the documents that state the answer.
    #[serde(default)]
    pub(crate) citations: Vec<usize>,
    #[serde(default)]
    pub(crate) results: Vec<AgentItem>,
}

/// A `progress` event: one lookup the agent makes.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AgentProgress {
    pub(crate) label: String,
}

/// An `error` event.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct AgentError {
    pub(crate) message: String,
}

/// The body of a refused request.
#[derive(Debug, Clone, Deserialize)]
pub(crate) struct ErrorBody {
    pub(crate) error: String,
}
