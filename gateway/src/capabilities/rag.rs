//! RAG capability contract.
//!
//! Any struct that implements [`RagCapability`] can serve as the Gateway's
//! memory retrieval and storage backend. The default implementation is
//! [`RagEngine`](crate::rag::RagEngine) (SQLite + BM25 + optional vector).

use crate::lifecycle::Readiness;
use kaguya_protocol::proto;

/// Gateway-internal retrieval hit retaining `id` and `score` alongside the
/// lean wire payload (`retriever`, `content`).
#[derive(Debug, Clone, PartialEq)]
pub struct RetrievedMemory {
    pub id: String,
    pub content: String,
    pub retriever: String,
    pub score: f32,
}

impl RetrievedMemory {
    pub fn to_proto(&self) -> proto::RetrievalResult {
        proto::RetrievalResult {
            retriever: self.retriever.clone(),
            content: self.content.clone(),
        }
    }
}

/// Retrieval-augmented generation — memory retrieval, storage, and export.
///
/// The executor calls `retrieve` (via the orchestrator's pre-fetch),
/// `evaluate_and_store`, and `export_memory_md` through this trait.
/// Implementations are free to use any storage backend or retrieval
/// strategy.
#[tonic::async_trait]
pub trait RagCapability: Send + Sync {
    /// Machine-readable identifier for logging and diagnostics.
    fn id(&self) -> &str;

    /// Retrieve memories relevant to a user query.
    async fn retrieve(&self, query: &str) -> Vec<RetrievedMemory>;

    /// Post-response memory evaluation. Decide what to extract and persist
    /// from the (user, assistant) exchange, linked via `memory_sources` to
    /// its authoritative `source_record_ids`.
    async fn evaluate_and_store(
        &self,
        user_input: &str,
        assistant_response: &str,
        source_record_ids: &[String],
    );

    /// Export the current memory state as markdown for the persona prefix.
    async fn export_memory_md(&self) -> String;

    /// Report provider readiness.
    fn readiness(&self) -> Readiness;
}
