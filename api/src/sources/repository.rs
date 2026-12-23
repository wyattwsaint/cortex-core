use sqlx::PgPool;
use uuid::Uuid;

use super::models::*;
use crate::error::AppError;
use crate::realm::{ReadRealms, UNCLASSIFIED_READS_AS};

const SOURCE_COLUMNS: &str =
    "id, content, type, origin, media_url, duration_seconds, metadata, created_at";

/// The same columns, qualified, for the queries that join against `memories`.
const SOURCE_COLUMNS_S: &str = "s.id, s.content, s.type, s.origin, s.media_url,
    s.duration_seconds, s.metadata, s.created_at";

/// Whether a Source is readable, derived from the memories extracted out of it.
///
/// A Source has no Realm column and deliberately gains none: its content is the
/// raw text every linked Memory came from, so it discloses all of them at once.
/// Admissibility is therefore the *intersection* rule rather than "any one" —
/// a caller reads the Source only if it may read every Memory taken from it,
/// because a mixed-provenance source read by whoever holds one of its realms
/// would hand over the other realm's text verbatim.
///
/// A Source with no linked memories has an audience nobody has decided, and so
/// reads as [`UNCLASSIFIED_READS_AS`] — the same fail-closed rule an unstamped
/// Memory gets. State the consequence plainly, because it is a real cost and
/// not a transient one: a credential that cannot read `private` cannot read a
/// source with no memories attached. That means
///
/// * the window between `/ingest/text` returning and the background parse
///   inserting its memories, during which the poster's own source 403s;
/// * permanently, if every insert for that source failed;
/// * permanently, for `/ingest/audio`, whose source stays memory-less until the
///   bot service transcribes it and something writes memories back.
///
/// The alternative — admitting the credential that created the source — needs
/// the source to carry a realm of its own, and the two ways to do that without
/// a migration are both worse than the cost above: stashing a realm in the
/// `metadata` JSON creates a second, unvalidated home for a value ADR 0004
/// puts on the Memory row, and inferring one from the poster is exactly the
/// request-derived scope the boundary refuses. A Source seam with an explicit
/// realm column is the honest fix and is left to a follow-up; until then this
/// fails closed and says so.
///
/// Soft-deleted memories count: retiring a Memory does not unwrite the raw text
/// it was extracted from.
fn source_realm_gate(param: &str) -> String {
    format!(
        "NOT EXISTS (
            SELECT 1 FROM memories m
            WHERE m.source_id = s.id
              AND NOT (COALESCE(m.realm, '{UNCLASSIFIED_READS_AS}') = ANY({param}::text[]))
        )
        AND (
            EXISTS (SELECT 1 FROM memories m WHERE m.source_id = s.id)
            OR '{UNCLASSIFIED_READS_AS}' = ANY({param}::text[])
        )"
    )
}

pub async fn create(pool: &PgPool, req: &CreateSource) -> Result<Source, AppError> {
    let id = Uuid::new_v4();
    let sql = format!(
        "INSERT INTO sources (id, content, type, origin, media_url, duration_seconds, metadata)
        VALUES ($1, $2, $3, $4, $5, $6, $7)
        RETURNING {SOURCE_COLUMNS}"
    );

    let row = sqlx::query_as::<_, Source>(&sql)
        .bind(id)
        .bind(&req.content)
        .bind(&req.source_type)
        .bind(&req.origin)
        .bind(&req.media_url)
        .bind(req.duration_seconds)
        .bind(&req.metadata)
        .fetch_one(pool)
        .await?;
    Ok(row)
}

/// Fetch a source, refusing one the caller's realms do not admit.
///
/// Requiring `read` is the same compile-time guarantee the Memory seam gives:
/// there is no way to read a Source without having established who is asking.
/// Denial and absence stay distinguishable here exactly as they do for a
/// Memory fetched by id — 403 for a source that exists and is refused, 404 for
/// one that does not exist.
pub async fn get_by_id(pool: &PgPool, id: Uuid, read: &ReadRealms) -> Result<Source, AppError> {
    let gate = source_realm_gate("$2");
    let sql =
        format!("SELECT {SOURCE_COLUMNS_S}, ({gate}) AS admissible FROM sources s WHERE s.id = $1");

    /// The row plus the gate's verdict, so absence and denial are told apart
    /// in one round trip.
    #[derive(sqlx::FromRow)]
    struct Gated {
        #[sqlx(flatten)]
        source: Source,
        admissible: bool,
    }

    let row = sqlx::query_as::<_, Gated>(&sql)
        .bind(id)
        .bind(read.as_params())
        .fetch_optional(pool)
        .await?
        .ok_or_else(|| AppError::NotFound(format!("Source {id} not found")))?;

    if !row.admissible {
        return Err(AppError::Forbidden(format!(
            "Source {id} is outside this credential's realms"
        )));
    }
    Ok(row.source)
}

pub async fn list(
    pool: &PgPool,
    limit: i64,
    offset: i64,
    read: &ReadRealms,
) -> Result<(Vec<Source>, i64), AppError> {
    let gate = source_realm_gate("$1");
    let realms = read.as_params();

    let total =
        sqlx::query_scalar::<_, i64>(&format!("SELECT COUNT(*) FROM sources s WHERE {gate}"))
            .bind(&realms)
            .fetch_one(pool)
            .await?;

    let sql = format!(
        "SELECT {SOURCE_COLUMNS_S} FROM sources s
         WHERE {gate}
         ORDER BY s.created_at DESC LIMIT $2 OFFSET $3"
    );

    let rows = sqlx::query_as::<_, Source>(&sql)
        .bind(&realms)
        .bind(limit)
        .bind(offset)
        .fetch_all(pool)
        .await?;
    Ok((rows, total))
}

#[allow(dead_code)]
pub async fn delete(pool: &PgPool, id: Uuid) -> Result<(), AppError> {
    let result = sqlx::query("DELETE FROM sources WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    if result.rows_affected() == 0 {
        return Err(AppError::NotFound(format!("Source {id} not found")));
    }
    Ok(())
}
