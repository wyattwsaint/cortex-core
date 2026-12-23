use uuid::Uuid;

use super::models::{CreateMemory, Memory, MemoryFilter, SupersedeMemory, UpdateMemory};
use super::repository;
use crate::auth::Claims;
use crate::error::AppError;
use crate::realm::{ReadRealms, Realm};
use crate::search::models::{SearchQuery, SearchResult};
use crate::sequester;
use crate::state::AppState;

pub(crate) const EMBED_PENDING_TAG: &str = "embed:pending";

/// Ensure the `embed:pending` tag is present. Idempotent — safe to call on
/// tags that already contain it.
pub(crate) fn ensure_embed_pending(tags: Option<Vec<String>>) -> Vec<String> {
    let mut tags = tags.unwrap_or_default();
    if !tags.iter().any(|t| t == EMBED_PENDING_TAG) {
        tags.push(EMBED_PENDING_TAG.to_string());
    }
    tags
}

/// Instant-store happy path: the insert returns immediately with
/// `embed:pending`; this spawned task calls Ollama and, on success, atomically
/// writes the embedding and strips the tag. On failure the tag stays and the
/// `cortex-enrich` worker retries via `/memories/:id/reembed`.
pub(crate) fn spawn_embed_backfill(state: AppState, id: Uuid, content: String) {
    tokio::spawn(async move {
        match state.embedding_client().embed(&content).await {
            Ok(vec) => {
                if let Err(e) = repository::set_embedding_clear_pending(state.pool(), id, vec).await
                {
                    tracing::warn!("Instant-store backfill UPDATE failed for {id}: {e}");
                }
            }
            Err(e) => {
                tracing::warn!(
                    "Instant-store embed failed for {id}, leaving {EMBED_PENDING_TAG} for enrich worker: {e}"
                );
            }
        }
    });
}

/// One caller's realm authority, established once at the boundary from the
/// credential and never from anything the caller sends.
///
/// It is a separate value from the store because the ingest path has to carry
/// it across a task boundary, long after the `Claims` are gone.
#[derive(Debug, Clone)]
pub struct CallerRealms {
    /// The realm stamped onto memories created with this authority.
    pub write: Option<Realm>,
    /// The realms readable with it. Non-empty by construction.
    pub read: ReadRealms,
}

impl CallerRealms {
    /// Derive from a validated token. The single place a credential carrying
    /// no realm is refused: it cannot produce a `ReadRealms`, so it cannot
    /// produce a `CallerRealms`, so it cannot produce a store.
    pub fn from_claims(claims: &Claims) -> Result<Self, AppError> {
        Ok(Self {
            write: claims.write_realm.clone(),
            read: ReadRealms::new(claims.read_realms.clone())?,
        })
    }

    /// The realm a mutation stamps, or a refusal.
    ///
    /// A credential with read realms and no write realm is refused rather than
    /// stamping nothing: an unstamped row reads as `private`, so a teammate
    /// writing without a write realm would produce memories it cannot itself
    /// read back — a silent write-only hole where a refusal belongs. Which
    /// realm to stamp is not this code's guess to make: deriving it from a
    /// single read realm would break the moment a credential reads two.
    pub fn writing(&self) -> Result<&Realm, AppError> {
        self.write.as_ref().ok_or_else(|| {
            AppError::Forbidden(
                "This credential carries no write realm and cannot write memories".to_string(),
            )
        })
    }
}

/// The single door to Memory data. It enforces two rules that must hold for
/// every path through it:
///
/// * the instant-store invariant on writes — mark `embed:pending`, insert the
///   row, spawn the background embed backfill;
/// * the Realm boundary on reads — nothing leaves here that the caller's read
///   realms do not admit.
///
/// It cannot be constructed without a [`CallerRealms`], and a `CallerRealms`
/// cannot be constructed without a non-empty read set. So a handler that has
/// not established who is calling cannot build a query at all, which is what
/// stops a future endpoint from shipping unfiltered: the omission is a compile
/// error rather than a review miss.
pub struct MemoryStore<'a> {
    state: &'a AppState,
    realms: CallerRealms,
}

impl<'a> MemoryStore<'a> {
    /// The store for an authenticated caller. Refuses a realm-less credential
    /// rather than defaulting it.
    pub fn for_caller(state: &'a AppState, claims: &Claims) -> Result<Self, AppError> {
        Ok(Self::for_realms(state, CallerRealms::from_claims(claims)?))
    }

    /// The store for realm authority already established elsewhere. Used where
    /// the caller's realms have been carried across a task boundary and the
    /// `Claims` are no longer in hand.
    pub fn for_realms(state: &'a AppState, realms: CallerRealms) -> Self {
        Self { state, realms }
    }

    /// Refuse a Memory the caller may not read. Distinct from `NotFound`, so
    /// that a teammate asking for a Memory outside its Realm learns access was
    /// refused rather than that the Memory does not exist.
    ///
    /// The distinction is only ever drawn on a fetch by id, where the caller
    /// already holds the id and learns nothing from it. Listing and search
    /// never say "and n more you may not see": there, an inadmissible Memory
    /// is simply absent, because a count or a gap is itself disclosure.
    fn admit(&self, memory: Memory) -> Result<Memory, AppError> {
        if self.realms.read.admits(memory.realm.as_ref()) {
            Ok(memory)
        } else {
            Err(AppError::Forbidden(format!(
                "Memory {} is outside this credential's realms",
                memory.id
            )))
        }
    }

    /// Fetch a single memory by id.
    pub async fn get(&self, id: Uuid) -> Result<Memory, AppError> {
        let memory = repository::get_by_id(self.state.pool(), id).await?;
        self.admit(memory)
    }

    /// List memories matching `filter`, returning the page and the total count
    /// (`None` when the caller asked to skip counting).
    ///
    /// One case of this listing — the bare, unfiltered one — is still offered
    /// unprompted (the `cortex_recent` shim reads it), and Sequestered memories
    /// are withheld from that case alone. A listing carrying any filter is a
    /// question the caller asked, and answers it in full; so does `search`.
    ///
    /// The session injection is no longer one of its callers: it has its own
    /// read, [`unprompted_recall`](Self::unprompted_recall), precisely because
    /// the conditional exclusion below is not a thing a selective read may
    /// depend on.
    ///
    /// That decision is taken here rather than in the repository, which was
    /// a review finding: read policy belongs at the seam, and the query
    /// below is handed a plain boolean it does not get to reinterpret. The
    /// Realm predicate travels the same way, and unlike Sequestering it has no
    /// exceptions at all.
    pub async fn list(
        &self,
        filter: &MemoryFilter,
    ) -> Result<(Vec<Memory>, Option<i64>), AppError> {
        repository::list(
            self.state.pool(),
            filter,
            &self.realms.read,
            filter.is_unfiltered(),
        )
        .await
    }

    /// Unprompted recall: the newest authored memories the caller may read,
    /// never Sequestered, always Realm-filtered.
    ///
    /// This is the read the SessionStart hook performs — memories pushed at a
    /// reader who asked for nothing. It is a named concept rather than a
    /// parameter on [`list`](Self::list) because all three of its rules must
    /// hold together and none of them may be composable:
    ///
    /// * *authored* is the selector, not a filter. `list` selects by recency
    ///   over the whole corpus; this selects over authored provenance only,
    ///   which is a different question, and one no caller may re-ask.
    /// * *Sequestered never appears.* On `list` that exclusion is conditional —
    ///   it applies to the bare listing and steps aside for a filtered one, so
    ///   that the background workers can still find their backlog. Reaching
    ///   this read through `list` would therefore have made it a *filtered*
    ///   listing, and Sequestered rows would have walked straight back into the
    ///   injection path. Here the exclusion has no conditional form to defeat.
    /// * *the Realm predicate*, as on every other read.
    ///
    /// `limit` is the only thing a caller supplies, and it shapes the page
    /// rather than what is eligible for it.
    pub async fn unprompted_recall(&self, limit: i64) -> Result<Vec<Memory>, AppError> {
        repository::list_authored(self.state.pool(), &self.realms.read, limit).await
    }

    /// The memories attached to one source. A read path like any other, and
    /// behind the seam for the same reason: it used to spell its own SELECT.
    pub async fn list_for_source(&self, source_id: Uuid) -> Result<Vec<Memory>, AppError> {
        repository::list_by_source(self.state.pool(), source_id, &self.realms.read).await
    }

    /// Every version of one memory the caller may read.
    ///
    /// The head is admitted first, so asking about a Memory outside the
    /// caller's realms is refused rather than answered with an empty list; the
    /// chain behind it is then filtered row by row, because the Realm backfill
    /// classified rows individually and an old chain can be mixed.
    pub async fn history(&self, id: Uuid) -> Result<Vec<Memory>, AppError> {
        self.get(id).await?;
        repository::get_history(self.state.pool(), id, &self.realms.read).await
    }

    /// Run a search. Retrieval is the one read path that used to carry its
    /// own hand-written query, with the caller's filter written out once per
    /// query arm. Behind the seam the three retrieval queries share a single
    /// filter fragment, so their arms cannot drift apart — which is what makes
    /// one Realm predicate cover both the semantic and full-text legs.
    ///
    /// The realms are the store's, not the query's: `SearchQuery` is built
    /// from a request body, and no field on it can widen anything.
    pub async fn search(&self, query: &SearchQuery) -> Result<Vec<SearchResult>, AppError> {
        repository::search(self.state.pool(), query, &self.realms.read).await
    }

    /// Soft-delete. A write, but one that names a Memory it did not supply, so
    /// it is admitted first: a credential cannot retire another Realm's memory.
    ///
    /// `reembed` is the one mutation with no write-realm requirement: it
    /// regenerates a vector from content already stored, changes nothing a
    /// reader can see, and is the maintenance retry path the enrichment worker
    /// drives.
    pub async fn delete(&self, id: Uuid) -> Result<(), AppError> {
        self.realms.writing()?;
        self.get(id).await?;
        repository::soft_delete(self.state.pool(), id).await
    }

    /// The reserved `sequestered` tag is applied here, on creation, rather
    /// than at each entry point, so a Memory whose content has an obvious
    /// credential shape is Sequestered whichever door created it.
    ///
    /// Creation only, deliberately: `update` and `supersede` do not re-run the
    /// rule, because a rule that reapplied itself on every write would make an
    /// unsequestered credential impossible to keep unsequestered, and the tag
    /// is meant to be removable by the caller who decides the match was wrong.
    pub async fn create(&self, mut req: CreateMemory) -> Result<Memory, AppError> {
        req.tags = Some(sequester::sequester_if_credential(
            &req.content,
            ensure_embed_pending(req.tags),
        ));
        let realm = self.realms.writing()?;
        let content = req.content.clone();
        let memory = repository::create(self.state.pool(), &req, None, Some(realm)).await?;
        spawn_embed_backfill(self.state.clone(), memory.id, content);
        Ok(memory)
    }

    /// If the request changes content, mark the row `embed:pending` and spawn
    /// a background re-embed. If only tags/metadata change, the embedding is
    /// unchanged and no backfill is spawned.
    ///
    /// The target is admitted first, unconditionally: an update answers with
    /// the whole Memory, so a write path that skipped the check would be a
    /// read path around the boundary.
    pub async fn update(&self, id: Uuid, mut req: UpdateMemory) -> Result<Memory, AppError> {
        self.realms.writing()?;
        let current = self.get(id).await?;
        let reembed_content = req.content.clone();
        if reembed_content.is_some() {
            let base = match req.tags.take() {
                Some(t) => t,
                None => current.tags,
            };
            req.tags = Some(ensure_embed_pending(Some(base)));
        }

        let memory = repository::update(self.state.pool(), id, &req, None).await?;
        if let Some(content) = reembed_content {
            spawn_embed_backfill(self.state.clone(), memory.id, content);
        }
        Ok(memory)
    }

    pub async fn supersede(&self, id: Uuid, mut req: SupersedeMemory) -> Result<Memory, AppError> {
        self.realms.writing()?;
        let current = self.get(id).await?;
        let base = match req.tags.take() {
            Some(t) => t,
            None => current.tags,
        };
        req.tags = Some(ensure_embed_pending(Some(base)));
        let content = req.content.clone();
        let memory = repository::supersede(self.state.pool(), id, &req, None).await?;
        spawn_embed_backfill(self.state.clone(), memory.id, content);
        Ok(memory)
    }

    /// Regenerate the embedding from the memory's current content and
    /// atomically strip the `embed:pending` tag in a single UPDATE. Called by
    /// `POST /memories/:id/reembed` — the retry path the enrichment worker
    /// uses when the instant-store background embed failed.
    pub async fn reembed(&self, id: Uuid) -> Result<Memory, AppError> {
        let memory = self.get(id).await?;
        let embedding = self.state.embedding_client().embed(&memory.content).await?;
        repository::set_embedding_clear_pending(self.state.pool(), id, embedding).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ensure_embed_pending_adds_tag_when_absent() {
        let out = ensure_embed_pending(Some(vec!["a".into(), "b".into()]));
        assert_eq!(out, vec!["a", "b", EMBED_PENDING_TAG]);
    }

    #[test]
    fn ensure_embed_pending_is_idempotent() {
        let already = vec!["a".into(), EMBED_PENDING_TAG.into()];
        let out = ensure_embed_pending(Some(already.clone()));
        assert_eq!(out, already);
    }

    #[test]
    fn ensure_embed_pending_treats_none_as_empty() {
        let out = ensure_embed_pending(None);
        assert_eq!(out, vec![EMBED_PENDING_TAG.to_string()]);
    }

    #[test]
    fn ensure_embed_pending_treats_empty_as_none() {
        let out = ensure_embed_pending(Some(vec![]));
        assert_eq!(out, vec![EMBED_PENDING_TAG.to_string()]);
    }
}
