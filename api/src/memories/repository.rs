use std::sync::LazyLock;

use pgvector::Vector;
use sqlx::PgPool;
use uuid::Uuid;

use super::models::*;
use crate::authored::authored_params;
use crate::common::Pagination;
use crate::error::AppError;
use crate::realm::{ReadRealms, Realm, UNCLASSIFIED_READS_AS};
use crate::search::models::{SearchMode, SearchQuery, SearchResult};
use crate::sequester::SEQUESTERED_TAG;

const MEMORY_COLUMNS: &str = r#"
    id, content, type, tags, confidence, realm,
    source, source_id, context_id, session_id, metadata,
    superseded_by, version, is_active,
    created_at, observed_at, expires_at, updated_at
"#;

/// Withholds Sequestered memories. *Whether* to apply it is decided at the
/// store seam, never here — this module is the SQL half and holds no read
/// policy of its own. Interpolated rather than bound because the tag is a
/// constant this crate owns, never caller input.
static SEQUESTERED_EXCLUSION: LazyLock<String> =
    LazyLock::new(|| format!("NOT ('{SEQUESTERED_TAG}' = ANY(tags))"));

/// The Realm predicate, in the one form every read query uses: an unclassified
/// row reads as `private`, and the caller's realms arrive as a bound `text[]`
/// so nothing about them can be spelled by a request.
fn realm_predicate(param: &str) -> String {
    format!("COALESCE(realm, '{UNCLASSIFIED_READS_AS}') = ANY({param}::text[])")
}

/// `realm` is a parameter rather than a field on `CreateMemory` by design: the
/// value comes from the caller's credential, so there is no path by which a
/// request body could reach this column.
pub async fn create(
    pool: &PgPool,
    mem: &CreateMemory,
    embedding: Option<Vec<f32>>,
    realm: Option<&Realm>,
) -> Result<Memory, AppError> {
    let id = Uuid::new_v4();
    let memory_type = mem.memory_type.clone().unwrap_or(MemoryType::Thought);
    let tags = mem.tags.clone().unwrap_or_default();
    let confidence = mem.confidence.unwrap_or(0.8);
    let embedding_vec = embedding.map(Vector::from);

    let sql = format!(
        "INSERT INTO memories (id, content, type, tags, confidence, source, source_id,
            context_id, session_id, metadata, observed_at, expires_at, embedding, realm)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14)
        RETURNING {MEMORY_COLUMNS}"
    );

    let row = sqlx::query_as::<_, Memory>(&sql)
        .bind(id)
        .bind(&mem.content)
        .bind(&memory_type)
        .bind(&tags)
        .bind(confidence)
        .bind(&mem.source)
        .bind(mem.source_id)
        .bind(mem.context_id)
        .bind(mem.session_id)
        .bind(&mem.metadata)
        .bind(mem.observed_at)
        .bind(mem.expires_at)
        .bind(embedding_vec)
        .bind(realm)
        .fetch_one(pool)
        .await?;

    Ok(row)
}

pub async fn get_by_id(pool: &PgPool, id: Uuid) -> Result<Memory, AppError> {
    let sql = format!("SELECT {MEMORY_COLUMNS} FROM memories WHERE id = $1");

    sqlx::query_as::<_, Memory>(&sql)
        .bind(id)
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Memory {id} not found")))
}

/// Bind the listing's `WHERE` parameters, in the order [`list`] pushes the
/// conditions that use them.
///
/// A macro rather than a function because the count and the page are different
/// sqlx builder types with no shared trait to name. It exists so the two
/// cannot drift: the listing's placeholders are positional, and keeping two
/// bind sequences in step by eye is how a filter comes to mean a different
/// column in the count than it does in the page.
macro_rules! bind_list_filters {
    ($query:expr, $is_active:expr, $realms:expr, $filter:expr) => {{
        let mut q = $query.bind($is_active).bind($realms);
        if let Some(ref t) = $filter.memory_type {
            q = q.bind(t);
        }
        if let Some(ref tag) = $filter.tag {
            q = q.bind(tag);
        }
        if let Some(ref source) = $filter.source {
            q = q.bind(source);
        }
        if let Some(context_id) = $filter.context_id {
            q = q.bind(context_id);
        }
        if let Some(session_id) = $filter.session_id {
            q = q.bind(session_id);
        }
        q
    }};
}

/// List a page of memories. `read` and `exclude_sequestered` are decided by the
/// caller's credential and by the store seam respectively; neither is derived
/// from `filter`, which is request input.
pub async fn list(
    pool: &PgPool,
    filter: &MemoryFilter,
    read: &ReadRealms,
    exclude_sequestered: bool,
) -> Result<(Vec<Memory>, Option<i64>), AppError> {
    let pagination = Pagination {
        page: filter.page,
        per_page: filter.per_page,
    };
    let is_active = filter.is_active.unwrap_or(true);
    let realms = read.as_params();

    // $1 is_active, $2 the caller's realms; the optional filters follow, in
    // the order they are pushed here and bound below.
    let mut conditions = vec!["is_active = $1".to_string(), realm_predicate("$2")];
    let mut param_idx = 3u32;

    if filter.memory_type.is_some() {
        conditions.push(format!("type = ${param_idx}"));
        param_idx += 1;
    }
    if filter.tag.is_some() {
        conditions.push(format!("${param_idx} = ANY(tags)"));
        param_idx += 1;
    }
    if filter.source.is_some() {
        conditions.push(format!("source = ${param_idx}"));
        param_idx += 1;
    }
    if filter.context_id.is_some() {
        conditions.push(format!("context_id = ${param_idx}"));
        param_idx += 1;
    }
    if filter.session_id.is_some() {
        conditions.push(format!("session_id = ${param_idx}"));
        param_idx += 1;
    }
    if filter.missing_embedding == Some(true) {
        conditions.push("embedding IS NULL".to_string());
    }
    if exclude_sequestered {
        conditions.push(SEQUESTERED_EXCLUSION.to_string());
    }

    let where_clause = conditions.join(" AND ");
    let list_sql = format!(
        "SELECT {MEMORY_COLUMNS}
        FROM memories WHERE {where_clause}
        ORDER BY created_at DESC
        LIMIT ${param_idx} OFFSET ${}",
        param_idx + 1
    );

    let total: Option<i64> = if filter.skip_count == Some(true) {
        None
    } else {
        let count_sql = format!("SELECT COUNT(*) FROM memories WHERE {where_clause}");
        let count_query = bind_list_filters!(
            sqlx::query_scalar::<_, i64>(&count_sql),
            is_active,
            &realms,
            filter
        );
        Some(count_query.fetch_one(pool).await?)
    };

    let list_query = bind_list_filters!(
        sqlx::query_as::<_, Memory>(&list_sql),
        is_active,
        &realms,
        filter
    )
    .bind(pagination.limit())
    .bind(pagination.offset());

    let memories = list_query.fetch_all(pool).await?;

    Ok((memories, total))
}

/// Unprompted recall: the newest *authored* memories the caller may read.
///
/// A dedicated query rather than a case of [`list`], deliberately. Every rule
/// it must obey is spelled here and none of them is composed from caller input:
/// the authored selector, the Realm predicate and the Sequestered exclusion are
/// all unconditional. There is nothing to pass that would switch one of them
/// off — `limit` shapes the page and nothing else.
///
/// That is the whole difference from `list`, where the Sequestered exclusion is
/// conditional on the listing being bare. Expressing this read as a filter on
/// `list` would have made it a filtered listing, which is precisely the case
/// that stops excluding Sequestered rows — reopening the leak the exclusion
/// exists to close.
pub async fn list_authored(
    pool: &PgPool,
    read: &ReadRealms,
    limit: i64,
) -> Result<Vec<Memory>, AppError> {
    let realm = realm_predicate("$1");
    let sequestered = &*SEQUESTERED_EXCLUSION;
    let sql = format!(
        "SELECT {MEMORY_COLUMNS}
        FROM memories
        WHERE is_active = true
            AND source = ANY($2::text[])
            AND {realm}
            AND {sequestered}
        ORDER BY created_at DESC
        LIMIT $3"
    );

    Ok(sqlx::query_as::<_, Memory>(&sql)
        .bind(read.as_params())
        .bind(authored_params())
        .bind(limit)
        .fetch_all(pool)
        .await?)
}

/// The active memories attached to one source, oldest first.
pub async fn list_by_source(
    pool: &PgPool,
    source_id: Uuid,
    read: &ReadRealms,
) -> Result<Vec<Memory>, AppError> {
    let realm = realm_predicate("$2");
    let sql = format!(
        "SELECT {MEMORY_COLUMNS}
        FROM memories WHERE source_id = $1 AND is_active = true AND {realm}
        ORDER BY created_at ASC"
    );

    Ok(sqlx::query_as::<_, Memory>(&sql)
        .bind(source_id)
        .bind(read.as_params())
        .fetch_all(pool)
        .await?)
}

pub async fn update(
    pool: &PgPool,
    id: Uuid,
    upd: &UpdateMemory,
    new_embedding: Option<Vec<f32>>,
) -> Result<Memory, AppError> {
    let current = get_by_id(pool, id).await?;

    let content = upd.content.as_deref().unwrap_or(&current.content);
    let memory_type = upd.memory_type.clone().unwrap_or(current.memory_type);
    let tags = upd.tags.clone().unwrap_or(current.tags);
    let confidence = upd.confidence.unwrap_or(current.confidence);
    let source = upd.source.clone().or(current.source);
    let context_id = upd.context_id.or(current.context_id);
    let metadata = upd.metadata.clone().or(current.metadata);
    let expires_at = upd.expires_at.or(current.expires_at);
    let embedding_vec = new_embedding.map(Vector::from);

    let sql = format!(
        "UPDATE memories SET
            content = $2, type = $3, tags = $4, confidence = $5,
            source = $6, context_id = $7, metadata = $8, expires_at = $9,
            embedding = COALESCE($10, embedding),
            updated_at = NOW()
        WHERE id = $1
        RETURNING {MEMORY_COLUMNS}"
    );

    let row = sqlx::query_as::<_, Memory>(&sql)
        .bind(id)
        .bind(content)
        .bind(&memory_type)
        .bind(&tags)
        .bind(confidence)
        .bind(&source)
        .bind(context_id)
        .bind(&metadata)
        .bind(expires_at)
        .bind(embedding_vec)
        .fetch_one(pool)
        .await?;

    Ok(row)
}

/// Atomically set the embedding and strip the `embed:pending` tag. Used by
/// both the instant-store background backfill (fire-and-forget) and the
/// `/memories/:id/reembed` handler so the "embed done, tag cleared" invariant
/// lives in a single UPDATE.
pub async fn set_embedding_clear_pending(
    pool: &PgPool,
    id: Uuid,
    embedding: Vec<f32>,
) -> Result<Memory, AppError> {
    let sql = format!(
        "UPDATE memories
         SET embedding = $2,
             tags = array_remove(tags, 'embed:pending'),
             updated_at = NOW()
         WHERE id = $1
         RETURNING {MEMORY_COLUMNS}"
    );
    let row = sqlx::query_as::<_, Memory>(&sql)
        .bind(id)
        .bind(Vector::from(embedding))
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Memory {id} not found")))?;
    Ok(row)
}

pub async fn soft_delete(pool: &PgPool, id: Uuid) -> Result<(), AppError> {
    let result = sqlx::query(
        "UPDATE memories SET is_active = false, updated_at = NOW() WHERE id = $1 AND is_active = true"
    )
    .bind(id)
    .execute(pool)
    .await?;

    if result.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Memory {id} not found")));
    }
    Ok(())
}

pub async fn supersede(
    pool: &PgPool,
    original_id: Uuid,
    req: &SupersedeMemory,
    embedding: Option<Vec<f32>>,
) -> Result<Memory, AppError> {
    let original = get_by_id(pool, original_id).await?;
    if !original.is_active {
        return Err(AppError::BadRequest(
            "Cannot supersede inactive memory".to_string(),
        ));
    }

    let new_id = Uuid::new_v4();
    let memory_type = req.memory_type.clone().unwrap_or(original.memory_type);
    // The new version inherits the original's realm rather than taking the
    // superseding caller's. A memory's disclosure scope is a property of the
    // knowledge, not of whoever last edited it — restamping here would let a
    // credential relabel someone else's memory into its own realm.
    let realm = original.realm;
    let tags = req.tags.clone().unwrap_or(original.tags);
    let confidence = req.confidence.unwrap_or(original.confidence);
    let embedding_vec = embedding.map(Vector::from);

    let sql = format!(
        "INSERT INTO memories (id, content, type, tags, confidence, source, source_id,
            context_id, session_id, metadata, observed_at, expires_at, embedding, version, realm)
        VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12, $13, $14, $15)
        RETURNING {MEMORY_COLUMNS}"
    );

    let new_mem = sqlx::query_as::<_, Memory>(&sql)
        .bind(new_id)
        .bind(&req.content)
        .bind(&memory_type)
        .bind(&tags)
        .bind(confidence)
        .bind(&original.source)
        .bind(original.source_id)
        .bind(original.context_id)
        .bind(original.session_id)
        .bind(&req.metadata)
        .bind(original.observed_at)
        .bind(original.expires_at)
        .bind(embedding_vec)
        .bind(original.version + 1)
        .bind(realm)
        .fetch_one(pool)
        .await?;

    sqlx::query(
        "UPDATE memories SET superseded_by = $2, is_active = false, updated_at = NOW() WHERE id = $1"
    )
    .bind(original_id)
    .bind(new_id)
    .execute(pool)
    .await?;

    Ok(new_mem)
}

/// Every version of one memory, oldest first.
///
/// Realm is inherited across a supersede chain today, but the Realm backfill
/// classified row by row, so an older chain can be genuinely mixed. The
/// predicate is applied per row rather than to the head: a version the caller
/// may not read is simply absent from the history.
pub async fn get_history(
    pool: &PgPool,
    id: Uuid,
    read: &ReadRealms,
) -> Result<Vec<Memory>, AppError> {
    let realm = realm_predicate("$2");
    let sql = format!(
        "WITH RECURSIVE chain AS (
            SELECT m.id, m.superseded_by FROM memories m WHERE m.id = $1
            UNION ALL
            SELECT m.id, m.superseded_by FROM memories m
            JOIN chain c ON m.superseded_by = c.id
        )
        SELECT m.id, m.content, m.type, m.tags, m.confidence, m.realm,
            m.source, m.source_id, m.context_id, m.session_id, m.metadata,
            m.superseded_by, m.version, m.is_active,
            m.created_at, m.observed_at, m.expires_at, m.updated_at
        FROM memories m
        JOIN chain c ON m.id = c.id
        WHERE {realm}
        ORDER BY m.version ASC"
    );

    let memories = sqlx::query_as::<_, Memory>(&sql)
        .bind(id)
        .bind(read.as_params())
        .fetch_all(pool)
        .await?;

    Ok(memories)
}

// ---------------------------------------------------------------------------
// Search retrieval
//
// The three retrieval SQLs share one filter predicate, one pair of CTE bodies
// and one parameter layout. Before, each SQL numbered its own parameters and
// the hybrid query spelled the predicate out twice — once per arm — which is
// exactly how a predicate added to one arm comes to be missing from the other.
//
// Every mode binds the same first six parameters ($1 memory_type, $2
// context_id, $3 tag, $4 limit, $5 rrf_k, $6 the caller's read realms), so a
// fragment means the same thing wherever it appears. Only the arm-specific
// parameters ($7 onward) vary, and each CTE takes its placeholder as an
// argument rather than hard-coding one.
// ---------------------------------------------------------------------------

/// The caller-supplied filter, written once and interpolated into every arm of
/// every retrieval query. Add a predicate here and both arms get it.
///
/// It is a fragment rather than a whole clause because each arm has its own
/// arm-specific conditions to sit alongside it; it always follows a
/// `WHERE is_active = true`, so it opens with `AND`.
/// The caller's realms are `$6`, alongside it, for the same reason: a Realm
/// predicate that reached one arm and not the other would let the fused FULL
/// OUTER JOIN admit exactly the rows this boundary exists to withhold.
static SEARCH_FILTER: LazyLock<String> = LazyLock::new(|| {
    let realm = realm_predicate("$6");
    format!(
        "AND ($1::memory_type IS NULL OR type = $1)
                AND ($2::uuid IS NULL OR context_id = $2)
                AND ($3::text IS NULL OR $3 = ANY(tags))
                AND {realm}"
    )
});

/// The semantic arm: candidate ids ranked by pgvector cosine distance to the
/// query embedding bound at `embedding`. Over-fetches past `$4` so the fused
/// join and the caller's dedup both have candidates to work with.
fn semantic_cte(embedding: &str) -> String {
    let filter = &*SEARCH_FILTER;
    format!(
        r#"semantic AS (
            SELECT id, ROW_NUMBER() OVER (ORDER BY embedding <=> {embedding}) as rank
            FROM memories
            WHERE is_active = true
                AND embedding IS NOT NULL
                AND (expires_at IS NULL OR expires_at > NOW())
                {filter}
            LIMIT $4 * 3
        )"#
    )
}

/// The full-text arm: candidate ids ranked by `ts_rank` against the query text
/// bound at `query`.
fn fulltext_cte(query: &str) -> String {
    let filter = &*SEARCH_FILTER;
    format!(
        r#"fulltext AS (
            SELECT id, ROW_NUMBER() OVER (ORDER BY ts_rank(search_vector, websearch_to_tsquery('english', {query})) DESC) as rank
            FROM memories
            WHERE is_active = true
                AND search_vector @@ websearch_to_tsquery('english', {query})
                AND (expires_at IS NULL OR expires_at > NOW())
                {filter}
            LIMIT $4 * 3
        )"#
    )
}

/// Columns every retrieval query projects, ahead of the arm-specific `score`.
const SEARCH_COLUMNS: &str = "m.id, m.content, m.type, m.tags, m.confidence,
            m.source";

/// Hybrid (RRF-fused) retrieval: $7 embedding, $8 query, $9 semantic weight,
/// $10 text weight.
static HYBRID_SQL: LazyLock<String> = LazyLock::new(|| {
    let (semantic, fulltext) = (semantic_cte("$7"), fulltext_cte("$8"));
    format!(
        r#"
        WITH {semantic},
        {fulltext},
        fused AS (
            SELECT
                COALESCE(s.id, f.id) as id,
                COALESCE($9 * (1.0 / ($5 + s.rank)), 0) +
                COALESCE($10 * (1.0 / ($5 + f.rank)), 0) as rrf_score
            FROM semantic s
            FULL OUTER JOIN fulltext f ON s.id = f.id
        )
        SELECT
            {SEARCH_COLUMNS}, f.rrf_score as score, m.created_at, m.updated_at,
            m.embedding
        FROM fused f
        JOIN memories m ON m.id = f.id
        ORDER BY f.rrf_score DESC
        LIMIT $4
        "#
    )
});

/// Semantic-arm-only retrieval: $7 embedding.
static VECTOR_SQL: LazyLock<String> = LazyLock::new(|| {
    let semantic = semantic_cte("$7");
    format!(
        r#"
        WITH {semantic}
        SELECT
            {SEARCH_COLUMNS}, (1.0 / ($5 + s.rank)) as score, m.created_at, m.updated_at,
            m.embedding
        FROM semantic s
        JOIN memories m ON m.id = s.id
        ORDER BY s.rank
        LIMIT $4
        "#
    )
});

/// Full-text-arm-only retrieval: $7 query.
static FULLTEXT_SQL: LazyLock<String> = LazyLock::new(|| {
    let fulltext = fulltext_cte("$7");
    format!(
        r#"
        WITH {fulltext}
        SELECT
            {SEARCH_COLUMNS}, (1.0 / ($5 + f.rank)) as score, m.created_at, m.updated_at,
            m.embedding
        FROM fulltext f
        JOIN memories m ON m.id = f.id
        ORDER BY f.rank
        LIMIT $4
        "#
    )
});

/// Run one retrieval arm (or the fused pair) and return the raw, un-reranked
/// rows. Ranking, the recency bonus and dedup stay with the caller — this is
/// the SQL half only.
///
/// `read` comes from the caller's credential, not from `q`: a search request is
/// caller input, and nothing in it may widen what the query can see.
pub async fn search(
    pool: &PgPool,
    q: &SearchQuery,
    read: &ReadRealms,
) -> Result<Vec<SearchResult>, AppError> {
    let sql: &str = match q.mode {
        SearchMode::Hybrid => &HYBRID_SQL,
        SearchMode::Vector => &VECTOR_SQL,
        SearchMode::Fulltext => &FULLTEXT_SQL,
    };

    let query = sqlx::query_as::<_, SearchResult>(sql)
        .bind(&q.memory_type)
        .bind(q.context_id)
        .bind(&q.tag)
        .bind(q.limit)
        .bind(q.rrf_k)
        .bind(read.as_params());

    let query = match q.mode {
        SearchMode::Hybrid => query
            .bind(q.embedding.clone().expect("hybrid mode embeds the query"))
            .bind(&q.query)
            .bind(q.semantic_weight)
            .bind(q.text_weight),
        SearchMode::Vector => {
            query.bind(q.embedding.clone().expect("vector mode embeds the query"))
        }
        SearchMode::Fulltext => query.bind(&q.query),
    };

    Ok(query.fetch_all(pool).await?)
}
