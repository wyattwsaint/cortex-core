//! Integration tests for the instant-store invariants.
//!
//! Each test spins up a fresh Postgres database (`sqlx::test` with
//! `migrations = "./migrations"`) and a `wiremock` server that stands in for
//! Ollama. Tests drive the axum router via `tower::ServiceExt::oneshot`, so
//! they exercise the real handler, repository, and spawn logic — only the
//! outbound Ollama HTTP calls are faked.
//!
//! Run with:
//!   DATABASE_URL=postgres://user:pass@host/db cargo test
//! The user must have CREATEDB; sqlx provisions a temp db per test.
//!
//! Covers the data-loss invariants that have bitten us before:
//!   * every /ingest/text call produces >=1 memory tied to the source
//!     (the 2026-04-22 fix)
//!   * instant-store writes always end up with embeddings backfilled
//!     on the happy path, or leave `embed:pending` for enrich when the
//!     embedder fails

use axum::body::Body;
use axum::http::{Method, Request, StatusCode};
use axum::Router;
use http_body_util::BodyExt;
use serde_json::{json, Value};
use sqlx::PgPool;
use std::time::{Duration, Instant};
use tower::ServiceExt;
use uuid::Uuid;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

use crate::auth::jwt::create_token;
use crate::config::Config;
use crate::realm::{Realm, RealmAccess};
use crate::state::AppState;

const EMBED_DIM: usize = 768;

/// A stub delay no correct handler ever waits out. A test that asserts "the
/// response does not wait for this call" mounts it and never lets it answer,
/// so the assertion holds no matter how starved the machine is — the failure
/// mode it catches (a handler that awaits the call) takes at least this long,
/// and every passing path takes none of it.
const NEVER_ANSWERS: Duration = Duration::from_secs(600);

/// How long such a test waits for the response before calling the handler
/// blocked. Far below `NEVER_ANSWERS`, far above any plausible starvation.
const NON_BLOCKING_RESPONSE_BUDGET: Duration = Duration::from_secs(60);

/// How long the async-completion helpers wait before giving up. This is a
/// give-up bound, not an assertion — a test asserts on what it finds, never on
/// how quickly it appeared. Generous, because CI may run on a slow, CPU-capped
/// runner shared with other work.
const POLL_TIMEOUT: Duration = Duration::from_secs(15);

struct Harness {
    router: Router,
    /// The owner's token: writes `private`, reads every realm. The default for
    /// tests that are not about Realm, because since enforcement landed a
    /// realm-less credential can no longer read anything at all.
    token: String,
    pool: PgPool,
    jwt_secret: String,
}

impl Harness {
    /// Mint a token for a credential issued into `write`, able to read
    /// `read`. Goes through the same `create_token` production uses, so the
    /// claims under test are the claims that ship.
    fn token_for(&self, write: Option<&str>, read: &[&str]) -> String {
        let realms = RealmAccess {
            write: write.map(|r| Realm::parse(r).unwrap()),
            read: read.iter().map(|r| Realm::parse(r).unwrap()).collect(),
        };
        create_token(
            Uuid::new_v4(),
            "integration-test",
            &["all".to_string()],
            &realms,
            &self.jwt_secret,
            1,
        )
        .unwrap()
    }
}

async fn setup(pool: PgPool, ollama_url: String) -> Harness {
    let config = Config::for_tests("integration-test-secret", &ollama_url);
    let state = AppState::new(pool.clone(), config.clone()).expect("AppState::new should succeed");
    let router = Router::new()
        .merge(crate::auth::router())
        .merge(crate::memories::router())
        .merge(crate::contexts::router())
        .merge(crate::sessions::router())
        .merge(crate::sources::router())
        .merge(crate::ingest::router())
        .merge(crate::search::router())
        .with_state(state);
    let token = create_token(
        Uuid::new_v4(),
        "integration-test",
        &["all".to_string()],
        &RealmAccess {
            write: Some(Realm::parse("private").unwrap()),
            read: vec![
                Realm::parse("aa").unwrap(),
                Realm::parse("private").unwrap(),
            ],
        },
        &config.jwt_secret,
        1,
    )
    .unwrap();
    Harness {
        router,
        token,
        pool,
        jwt_secret: config.jwt_secret.clone(),
    }
}

async fn post(router: &Router, uri: &str, token: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, parsed)
}

async fn put(router: &Router, uri: &str, token: &str, body: Value) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::PUT)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from(body.to_string()))
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, parsed)
}

async fn get(router: &Router, uri: &str, token: &str) -> (StatusCode, Value) {
    let req = Request::builder()
        .method(Method::GET)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .body(Body::empty())
        .unwrap();
    let resp = router.clone().oneshot(req).await.unwrap();
    let status = resp.status();
    let bytes = resp.into_body().collect().await.unwrap().to_bytes();
    let parsed: Value = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, parsed)
}

/// Bulk-insert `n` synthetic active thoughts so read-path perf tests exercise
/// table-scan and COUNT cost the way production data does. Embeddings are
/// NULL — read-path tests for list/recent shouldn't care.
///
/// ANALYZE after the bulk insert so the planner has the same statistics it
/// has against the real 77k-row DB; without it the first query on the fresh
/// test DB falls back to a default-cost plan and the latency assertion measures
/// planner regression, not production speed.
async fn seed_memories(pool: &PgPool, n: i64) {
    sqlx::query(
        "INSERT INTO memories (content, type, is_active)
         SELECT 'seed memory ' || gs, 'thought'::memory_type, true
         FROM generate_series(1, $1) AS gs",
    )
    .bind(n)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE memories").execute(pool).await.unwrap();
}

async fn mount_embed_ok(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path("/api/embed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "embeddings": [vec![0.1f32; EMBED_DIM]]
        })))
        .mount(server)
        .await;
}

async fn mount_llm_response(server: &MockServer, body: &str) {
    mount_llm_response_after(server, body, Duration::ZERO).await;
}

/// Mount the LLM stub so it does not answer for `delay`. Lets a test prove the
/// request path does not wait on Ollama by comparing the response time against
/// a delay the test itself chose, rather than against a wall-clock budget.
async fn mount_llm_response_after(server: &MockServer, body: &str, delay: Duration) {
    Mock::given(method("POST"))
        .and(path("/api/generate"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(delay)
                .set_body_json(json!({ "response": body })),
        )
        .mount(server)
        .await;
}

async fn poll_memory_count_for_source(pool: &PgPool, source_id: Uuid, at_least: i64) -> i64 {
    let start = Instant::now();
    loop {
        let n: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM memories WHERE source_id = $1")
            .bind(source_id)
            .fetch_one(pool)
            .await
            .unwrap();
        if n >= at_least || start.elapsed() > POLL_TIMEOUT {
            return n;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn poll_pending_cleared(pool: &PgPool, memory_id: Uuid) -> Vec<String> {
    let start = Instant::now();
    loop {
        let tags: Vec<String> = sqlx::query_scalar("SELECT tags FROM memories WHERE id = $1")
            .bind(memory_id)
            .fetch_one(pool)
            .await
            .unwrap();
        if !tags.iter().any(|t| t == "embed:pending") || start.elapsed() > POLL_TIMEOUT {
            return tags;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
}

async fn first_memory_for_source(
    pool: &PgPool,
    source_id: Uuid,
) -> (Uuid, String, String, Vec<String>) {
    sqlx::query_as::<_, (Uuid, String, String, Vec<String>)>(
        "SELECT id, type::text, content, tags FROM memories WHERE source_id = $1 ORDER BY created_at LIMIT 1",
    )
    .bind(source_id)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The request path must not wait on Ollama: /ingest/text answers `queued`
/// while the parse is still outstanding.
///
/// Asserted by leaving the stubbed LLM unanswered rather than by a wall-clock
/// budget. CI may run on a slow, CPU-capped runner shared with other work,
/// where a millisecond budget measures how loaded the box is;
/// this measures whether the handler awaited the call, which is the only thing
/// the test is for. Same reasoning that moved `recent_with_skip_count_...` off
/// an absolute budget.
#[sqlx::test(migrations = "./migrations")]
async fn ingest_text_returns_while_the_parse_is_still_outstanding(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_llm_response_after(&ollama, "[]", NEVER_ANSWERS).await;
    mount_embed_ok(&ollama).await;

    let h = setup(pool, ollama.uri()).await;
    let responded = tokio::time::timeout(
        NON_BLOCKING_RESPONSE_BUDGET,
        post(
            &h.router,
            "/ingest/text",
            &h.token,
            json!({"content": "the greenhouse was 75F this morning", "origin": "test"}),
        ),
    )
    .await;

    let (status, body) = responded.expect(
        "the request path awaited the LLM: no response while the stub was still unanswered",
    );
    assert_eq!(status, StatusCode::OK);
    assert_eq!(body["status"], "queued");
    assert!(
        body["memories_created"].is_null(),
        "the count is not known yet at response time, got {body:?}"
    );
}

/// The spawned task then parses the text, stores each extracted memory, and
/// backfills its embedding. Timing is the sibling test's job; this one only
/// cares that the work lands.
#[sqlx::test(migrations = "./migrations")]
async fn ingest_text_happy_path(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_llm_response(
        &ollama,
        r#"[{"content":"greenhouse was 75F","type":"observation","tags":["greenhouse"],"confidence":0.9}]"#,
    )
    .await;
    mount_embed_ok(&ollama).await;

    let h = setup(pool, ollama.uri()).await;
    let (status, body) = post(
        &h.router,
        "/ingest/text",
        &h.token,
        json!({"content": "the greenhouse was 75F this morning", "origin": "test"}),
    )
    .await;

    assert_eq!(status, StatusCode::OK);
    let source_id: Uuid = serde_json::from_value(body["source_id"].clone()).unwrap();

    let count = poll_memory_count_for_source(&h.pool, source_id, 1).await;
    assert_eq!(count, 1, "expected 1 memory for source");

    let (mid, mtype, content, _tags) = first_memory_for_source(&h.pool, source_id).await;
    assert_eq!(mtype, "observation");
    assert_eq!(content, "greenhouse was 75F");

    let tags = poll_pending_cleared(&h.pool, mid).await;
    assert!(
        !tags.iter().any(|t| t == "embed:pending"),
        "embed:pending not cleared, tags = {tags:?}"
    );
}

/// The 2026-04-22 invariant: when the LLM returns an empty array, the raw source
/// text must still land as a single thought memory. Regressing this silently
/// dropped 3373 memories in March 2026.
#[sqlx::test(migrations = "./migrations")]
async fn ingest_text_empty_parse_falls_back_to_single_thought(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_llm_response(&ollama, "[]").await;
    mount_embed_ok(&ollama).await;

    let h = setup(pool, ollama.uri()).await;
    let raw = "markdown-heavy notes the LLM refuses to parse";
    let (status, body) = post(
        &h.router,
        "/ingest/text",
        &h.token,
        json!({"content": raw, "origin": "test"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let source_id: Uuid = serde_json::from_value(body["source_id"].clone()).unwrap();

    let count = poll_memory_count_for_source(&h.pool, source_id, 1).await;
    assert_eq!(
        count, 1,
        "empty LLM array must still produce one fallback thought"
    );

    let (_, mtype, content, _) = first_memory_for_source(&h.pool, source_id).await;
    assert_eq!(mtype, "thought");
    assert_eq!(
        content, raw,
        "fallback must preserve the raw ingest content"
    );
}

/// Same invariant, malformed-JSON branch: the LLM returns non-array/non-wrapper
/// JSON (we saw this live during the instant-store smoke test). The parser
/// errors, the fallback fires, the raw text is preserved.
#[sqlx::test(migrations = "./migrations")]
async fn ingest_text_malformed_parse_falls_back_to_single_thought(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_llm_response(&ollama, r#"{"nonsense": true}"#).await;
    mount_embed_ok(&ollama).await;

    let h = setup(pool, ollama.uri()).await;
    let raw = "content the stub LLM returns garbage for";
    let (status, body) = post(
        &h.router,
        "/ingest/text",
        &h.token,
        json!({"content": raw, "origin": "test"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let source_id: Uuid = serde_json::from_value(body["source_id"].clone()).unwrap();

    let count = poll_memory_count_for_source(&h.pool, source_id, 1).await;
    assert_eq!(count, 1);
    let (_, mtype, content, _) = first_memory_for_source(&h.pool, source_id).await;
    assert_eq!(mtype, "thought");
    assert_eq!(content, raw);
}

/// POST /memories returns before the embed finishes: even if the mock embedder
/// sleeps 500ms, the HTTP response is fast and comes back tagged
/// `embed:pending`. The backfill then clears the tag once the spawned task's
/// embed call resolves.
#[sqlx::test(migrations = "./migrations")]
async fn create_memory_returns_before_embed_completes(pool: PgPool) {
    let ollama = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/api/embed"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_delay(NEVER_ANSWERS)
                .set_body_json(json!({"embeddings": [vec![0.2f32; EMBED_DIM]]})),
        )
        .mount(&ollama)
        .await;

    let h = setup(pool, ollama.uri()).await;
    let responded = tokio::time::timeout(
        NON_BLOCKING_RESPONSE_BUDGET,
        post(
            &h.router,
            "/memories",
            &h.token,
            json!({"content": "instant-store unit test", "type": "thought", "source": "test"}),
        ),
    )
    .await;

    let (status, body) = responded
        .expect("the write awaited the embed: no response while the stub was still unanswered");
    assert_eq!(status, StatusCode::CREATED);
    let tags: Vec<String> = serde_json::from_value(body["tags"].clone()).unwrap();
    assert!(
        tags.iter().any(|t| t == "embed:pending"),
        "response body must carry embed:pending, got {tags:?}"
    );
}

/// The other half of instant-store: once the embed call does return, the
/// background backfill writes the vector and strips the bookkeeping tag.
#[sqlx::test(migrations = "./migrations")]
async fn create_memory_backfills_the_embedding_in_the_background(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let (status, body) = post(
        &h.router,
        "/memories",
        &h.token,
        json!({"content": "instant-store unit test", "type": "thought", "source": "test"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let memory_id: Uuid = serde_json::from_value(body["id"].clone()).unwrap();
    let tags_after = poll_pending_cleared(&h.pool, memory_id).await;
    assert!(
        !tags_after.iter().any(|t| t == "embed:pending"),
        "backfill should strip embed:pending, tags after = {tags_after:?}"
    );

    let embedded: bool =
        sqlx::query_scalar("SELECT embedding IS NOT NULL FROM memories WHERE id = $1")
            .bind(memory_id)
            .fetch_one(&h.pool)
            .await
            .unwrap();
    assert!(embedded, "the backfill must actually write the vector");
}

/// `cortex_recent` hot path. GET /memories?skip_count=true must return data
/// without paying the full-table COUNT(*) — the MCP shim throws `total` away,
/// so making it optional saves an O(N) scan per call.
///
/// This asserts the *relative* win rather than an absolute millisecond budget.
/// CI may run on a slow, CPU-capped ARM runner where the
/// same query takes ~6x what it does on a hosted x86 runner, so an absolute
/// budget measures the hardware rather than the query plan. The invariant we
/// actually care about — skipping the count is materially cheaper than paying
/// it — holds on any hardware.
#[sqlx::test(migrations = "./migrations")]
async fn recent_with_skip_count_beats_paying_the_count_at_10k_rows(pool: PgPool) {
    const WITH_SKIP: &str = "/memories?per_page=10&page=1&skip_count=true";
    const WITHOUT_SKIP: &str = "/memories?per_page=10&page=1";

    // Best-of-N rather than a single sample: on a shared, CPU-capped runner any
    // individual request can be descheduled, but the minimum is stable.
    async fn best_of(h: &Harness, uri: &str, n: u32) -> Duration {
        let mut best = Duration::MAX;
        for _ in 0..n {
            let start = Instant::now();
            let (status, _) = get(&h.router, uri, &h.token).await;
            let elapsed = start.elapsed();
            assert_eq!(status, StatusCode::OK);
            best = best.min(elapsed);
        }
        best
    }

    seed_memories(&pool, 10_000).await;
    let ollama = MockServer::start().await;
    let h = setup(pool, ollama.uri()).await;

    // Warm up both paths first so neither pays cold-cache costs the other avoids.
    best_of(&h, WITHOUT_SKIP, 1).await;
    best_of(&h, WITH_SKIP, 1).await;

    let with_skip = best_of(&h, WITH_SKIP, 5).await;
    let without_skip = best_of(&h, WITHOUT_SKIP, 5).await;

    // The COUNT(*) is the dominant cost at 10k rows, so skipping it should be a
    // large win. Requiring only a 25% saving leaves generous headroom for noise
    // while still failing loudly if the skip stops taking effect at all.
    assert!(
        with_skip.mul_f32(4.0) < without_skip.mul_f32(3.0),
        "skip_count=true ({with_skip:?}) must be materially faster than paying \n         the count ({without_skip:?}) on 10k rows"
    );

    // Shape of the two responses: skip_count=true omits `total`, and the
    // default path still reports it. Without this, the timing assertion above
    // would also pass if `skip_count` silently did nothing on both paths.
    let (status, body) = get(&h.router, WITH_SKIP, &h.token).await;
    assert_eq!(status, StatusCode::OK);
    let data = body["data"]
        .as_array()
        .unwrap_or_else(|| panic!("expected data array, got {body:?}"));
    assert_eq!(data.len(), 10, "expected 10 items, got {}", data.len());
    assert!(
        body["total"].is_null(),
        "with skip_count=true total must be null, got {:?}",
        body["total"]
    );

    let (status, body) = get(&h.router, WITHOUT_SKIP, &h.token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body["total"].as_i64(),
        Some(10_000),
        "without skip_count the full count must still be reported, got {:?}",
        body["total"]
    );
}

/// Supersede with NO tags must INHERIT the original memory's tags. Regression
/// guard: the handler used to convert `None` into `["embed:pending"]`, which
/// pre-empted the repository's `unwrap_or(original.tags)` and silently dropped
/// the original tags on the new version (observed live on a real memory).
#[sqlx::test(migrations = "./migrations")]
async fn supersede_without_tags_inherits_original_tags(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    // Create an original carrying meaningful tags.
    let (status, body) = post(
        &h.router,
        "/memories",
        &h.token,
        json!({"content": "original", "type": "thought", "source": "test",
               "tags": ["greenhouse", "sensor"]}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let original_id: Uuid = serde_json::from_value(body["id"].clone()).unwrap();

    // Supersede WITHOUT tags.
    let (status, body) = post(
        &h.router,
        &format!("/memories/{original_id}/supersede"),
        &h.token,
        json!({"content": "superseding version"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let tags: Vec<String> = serde_json::from_value(body["tags"].clone()).unwrap();
    assert!(
        tags.iter().any(|t| t == "greenhouse") && tags.iter().any(|t| t == "sensor"),
        "supersede w/o tags must inherit original tags, got {tags:?}"
    );
}

/// Supersede WITH tags must use the passed tags as-is (no merge/append of the
/// original's tags), plus the embed:pending bookkeeping tag.
#[sqlx::test(migrations = "./migrations")]
async fn supersede_with_tags_uses_passed_tags_as_is(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let (status, body) = post(
        &h.router,
        "/memories",
        &h.token,
        json!({"content": "original", "type": "thought", "source": "test",
               "tags": ["greenhouse", "sensor"]}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let original_id: Uuid = serde_json::from_value(body["id"].clone()).unwrap();

    let (status, body) = post(
        &h.router,
        &format!("/memories/{original_id}/supersede"),
        &h.token,
        json!({"content": "superseding version", "tags": ["replacement"]}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);

    let tags: Vec<String> = serde_json::from_value(body["tags"].clone()).unwrap();
    assert!(
        tags.iter().any(|t| t == "replacement"),
        "passed tag must be present, got {tags:?}"
    );
    assert!(
        !tags.iter().any(|t| t == "greenhouse") && !tags.iter().any(|t| t == "sensor"),
        "original tags must NOT be merged when tags are passed, got {tags:?}"
    );
}

/// Build a 768-dim embedding with only the first two components set, the rest
/// zero. Cosine direction is fully determined by (x0, x1), so we can dial in a
/// precise, predictable similarity ordering against the query vector.
fn embed_vec(x0: f32, x1: f32) -> Vec<f32> {
    let mut v = vec![0.0f32; EMBED_DIM];
    v[0] = x0;
    v[1] = x1;
    v
}

/// Mock the embed endpoint to always return `embedding` regardless of the query
/// text, so the search test controls the semantic query vector exactly.
async fn mount_embed_fixed(server: &MockServer, embedding: Vec<f32>) {
    Mock::given(method("POST"))
        .and(path("/api/embed"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "embeddings": [embedding]
        })))
        .mount(server)
        .await;
}

/// Insert one active memory with an explicit, non-NULL embedding. Content drives
/// the fulltext arm (via the search_vector trigger); the embedding drives the
/// semantic arm. Keeping them independent lets us make the two arms disagree.
async fn seed_search_memory(pool: &PgPool, content: &str, embedding: Vec<f32>) -> Uuid {
    seed_tagged_search_memory(pool, content, embedding, &[]).await
}

/// Ordered list of result ids from a /search response body.
fn result_ids(body: &Value) -> Vec<Uuid> {
    body.as_array()
        .unwrap_or_else(|| panic!("expected /search array, got {body:?}"))
        .iter()
        .map(|r| serde_json::from_value(r["id"].clone()).unwrap())
        .collect()
}

/// The `mode` param must actually gate which retrieval arm runs:
///   * `vector`   → rank purely by embedding cosine distance
///   * `fulltext` → rank purely by ts_rank (lexical)
///   * absent     → hybrid fused default (today's behavior)
///
/// Seeded so the two single arms produce OPPOSITE orders:
///   embedding similarity to q=[1,0,..]:  a(1.0) > b(0.8) > c(0.6)   -> [a,b,c]
///   ts_rank by "signal" term frequency:  c(3x)  > b(2x)  > a(1x)    -> [c,b,a]
/// so a mode that is silently ignored (falls through to fused) can't satisfy
/// both single-arm assertions at once.
#[sqlx::test(migrations = "./migrations")]
async fn search_mode_selects_retrieval_arm(pool: PgPool) {
    let ollama = MockServer::start().await;
    // Query vector: unit along dim 0.
    mount_embed_fixed(&ollama, embed_vec(1.0, 0.0)).await;
    let h = setup(pool, ollama.uri()).await;

    let a = seed_search_memory(&h.pool, "signal", embed_vec(1.0, 0.0)).await;
    let b = seed_search_memory(&h.pool, "signal signal", embed_vec(0.8, 0.6)).await;
    let c = seed_search_memory(&h.pool, "signal signal signal", embed_vec(0.6, 0.8)).await;

    // (a) vector mode -> semantic-distance order.
    let (status, body) = post(
        &h.router,
        "/search",
        &h.token,
        json!({"query": "signal", "mode": "vector", "rerank": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "vector search failed: {body:?}");
    let vector_order = result_ids(&body);
    assert_eq!(
        vector_order,
        vec![a, b, c],
        "vector mode must rank by embedding cosine distance"
    );

    // (b) fulltext mode -> lexical (ts_rank) order.
    let (status, body) = post(
        &h.router,
        "/search",
        &h.token,
        json!({"query": "signal", "mode": "fulltext", "rerank": false}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "fulltext search failed: {body:?}");
    let fulltext_order = result_ids(&body);
    assert_eq!(
        fulltext_order,
        vec![c, b, a],
        "fulltext mode must rank by websearch_to_tsquery ts_rank"
    );

    // (c) the two arms must disagree — proves neither is silently the fused default.
    assert_ne!(
        vector_order, fulltext_order,
        "vector and fulltext arms must produce different orders"
    );

    // (d) omitting `mode` must behave exactly like explicit hybrid.
    let (status, body_default) = post(
        &h.router,
        "/search",
        &h.token,
        json!({"query": "signal", "rerank": false}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "default search failed: {body_default:?}"
    );
    let (status, body_hybrid) = post(
        &h.router,
        "/search",
        &h.token,
        json!({"query": "signal", "mode": "hybrid", "rerank": false}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "hybrid search failed: {body_hybrid:?}"
    );
    assert_eq!(
        result_ids(&body_default),
        result_ids(&body_hybrid),
        "absent mode must default to hybrid (fused) behavior"
    );
}

/// Insert one active memory carrying `tags`, so a filter has something to
/// discriminate on.
async fn seed_tagged_search_memory(
    pool: &PgPool,
    content: &str,
    embedding: Vec<f32>,
    tags: &[&str],
) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO memories (content, type, embedding, is_active, confidence, tags)
         VALUES ($1, 'thought'::memory_type, $2, true, 0.8, $3) RETURNING id",
    )
    .bind(content)
    .bind(pgvector::Vector::from(embedding))
    .bind(tags.iter().map(|t| t.to_string()).collect::<Vec<_>>())
    .fetch_one(pool)
    .await
    .unwrap()
}

/// The caller's filter must hold on every retrieval arm — including *both*
/// arms of the fused hybrid query, where the predicate used to be written out
/// twice. `hybrid` is the case that matters: a predicate applied to only one
/// arm still lets the other arm's rows through the FULL OUTER JOIN.
///
/// Both seeded rows match the query on both arms; only the tag separates them.
#[sqlx::test(migrations = "./migrations")]
async fn a_search_filter_holds_on_every_arm(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_fixed(&ollama, embed_vec(1.0, 0.0)).await;
    let h = setup(pool, ollama.uri()).await;

    let kept = seed_tagged_search_memory(&h.pool, "signal", embed_vec(1.0, 0.0), &["keep"]).await;
    // Ranks ahead of `kept` on the fulltext arm and behind it on the semantic
    // arm, so a arm that ignores the tag surfaces it in either mode.
    let _dropped =
        seed_tagged_search_memory(&h.pool, "signal signal", embed_vec(0.6, 0.8), &["other"]).await;

    for mode in ["hybrid", "vector", "fulltext"] {
        let (status, body) = post(
            &h.router,
            "/search",
            &h.token,
            json!({"query": "signal", "mode": mode, "tag": "keep", "rerank": false}),
        )
        .await;
        assert_eq!(status, StatusCode::OK, "{mode} search failed: {body:?}");
        assert_eq!(
            result_ids(&body),
            vec![kept],
            "{mode} mode must apply the tag filter to every arm"
        );
    }
}

// ---------------------------------------------------------------------------
// Realm — the expand half. A Realm can be carried by a credential
// and stamped onto a Memory; nothing is denied and nothing is hidden yet.
//
// These assert what a caller observes over HTTP: they mint a credential for a
// realm, issue a real request, and read the response. Nothing here asserts a
// column name, a predicate, or a function call, so the enforcement ticket can
// move the seam without rewriting them.
// ---------------------------------------------------------------------------

/// The realm stored on a row, read straight from the database rather than from
/// a response body, so the assertion survives any change to serialization.
async fn stored_realm(pool: &PgPool, id: Uuid) -> Option<String> {
    sqlx::query_scalar::<_, Option<String>>("SELECT realm FROM memories WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Register an api_clients row with a known API key, so the token exchange can
/// be driven end to end. The salt is fixed: this is a throwaway database and a
/// deterministic hash keeps the test off the RNG.
async fn register_client(
    pool: &PgPool,
    name: &str,
    api_key: &str,
    write_realm: Option<&str>,
    read_realms: &[&str],
) {
    use argon2::password_hash::{PasswordHasher, SaltString};
    use argon2::Argon2;

    let salt = SaltString::encode_b64(b"cortex-realm-it").unwrap();
    let hash = Argon2::default()
        .hash_password(api_key.as_bytes(), &salt)
        .unwrap()
        .to_string();

    sqlx::query(
        "INSERT INTO api_clients (name, key_hash, write_realm, read_realms)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(name)
    .bind(hash)
    .bind(write_realm)
    .bind(
        read_realms
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>(),
    )
    .execute(pool)
    .await
    .unwrap();
}

/// A caller using a credential issued for `aa` creates a Memory and can see
/// that Memory carrying `aa`.
#[sqlx::test(migrations = "./migrations")]
async fn a_new_memory_is_stamped_with_the_callers_write_realm(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;
    let aa = h.token_for(Some("aa"), &["aa"]);

    let (status, body) = post(
        &h.router,
        "/memories",
        &aa,
        json!({"content": "the gateway shipped", "type": "fact"}),
    )
    .await;

    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        body["realm"], "aa",
        "the created memory must come back carrying the caller's realm, got {body:?}"
    );

    let id: Uuid = serde_json::from_value(body["id"].clone()).unwrap();
    assert_eq!(stored_realm(&h.pool, id).await.as_deref(), Some("aa"));
}

/// Two credentials, two realms, two memories — each stamped with the realm of
/// whoever wrote it, and neither able to influence the other's.
#[sqlx::test(migrations = "./migrations")]
async fn distinct_credentials_stamp_distinct_realms(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let teammate = h.token_for(Some("aa"), &["aa"]);
    let owner = h.token_for(Some("private"), &["aa", "private"]);

    let (_, aa_memory) = post(
        &h.router,
        "/memories",
        &teammate,
        json!({"content": "customer gateway is on firmware 4.2"}),
    )
    .await;
    let (_, private_memory) = post(
        &h.router,
        "/memories",
        &owner,
        json!({"content": "dentist on thursday"}),
    )
    .await;

    assert_eq!(aa_memory["realm"], "aa");
    assert_eq!(private_memory["realm"], "private");
}

/// A realm supplied in a request body is ignored and never affects the stored
/// value. `realm` is not a field on `CreateMemory` at all, so this asserts the
/// consequence a caller can observe: asking nicely does not widen anything.
#[sqlx::test(migrations = "./migrations")]
async fn a_realm_in_the_request_body_is_ignored(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;
    let owner = h.token_for(Some("private"), &["aa", "private"]);

    let (status, body) = post(
        &h.router,
        "/memories",
        &owner,
        json!({"content": "asks to be filed into the aa realm", "realm": "aa"}),
    )
    .await;

    assert_eq!(
        status,
        StatusCode::CREATED,
        "an unknown body field must be ignored, not rejected: {body:?}"
    );
    assert_eq!(
        body["realm"], "private",
        "the body's realm must lose to the credential's, got {body:?}"
    );
    let id: Uuid = serde_json::from_value(body["id"].clone()).unwrap();
    assert_eq!(stored_realm(&h.pool, id).await.as_deref(), Some("private"));
}

/// Superseding does not relabel. The new version inherits the original's
/// realm rather than taking the superseding caller's, so an `aa` credential
/// cannot pull a `private` memory into the `aa` corpus by rewriting it.
///
/// The rewriting credential reads both realms, because since enforcement
/// landed one that could not read the original could not reach it at all —
/// which is a different guarantee, asserted separately below.
#[sqlx::test(migrations = "./migrations")]
async fn supersede_inherits_the_originals_realm(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let owner = h.token_for(Some("private"), &["aa", "private"]);
    let (_, original) = post(
        &h.router,
        "/memories",
        &owner,
        json!({"content": "original, privately held"}),
    )
    .await;
    let original_id: Uuid = serde_json::from_value(original["id"].clone()).unwrap();

    let teammate = h.token_for(Some("aa"), &["aa", "private"]);
    let (status, body) = post(
        &h.router,
        &format!("/memories/{original_id}/supersede"),
        &teammate,
        json!({"content": "rewritten by an aa credential", "realm": "aa"}),
    )
    .await;

    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(
        body["realm"], "private",
        "supersede must inherit the original's realm, got {body:?}"
    );
}

/// Memories created by the background ingest task carry the realm of whoever
/// posted the source text, even though the request is long gone by the time
/// the row is inserted.
#[sqlx::test(migrations = "./migrations")]
async fn ingested_memories_carry_the_posting_credentials_realm(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_llm_response(
        &ollama,
        r#"[{"content":"vendor quoted 6 weeks","type":"fact","tags":[],"confidence":0.9}]"#,
    )
    .await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;
    let teammate = h.token_for(Some("aa"), &["aa"]);

    let (status, body) = post(
        &h.router,
        "/ingest/text",
        &teammate,
        json!({"content": "the vendor quoted six weeks", "origin": "test"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let source_id: Uuid = serde_json::from_value(body["source_id"].clone()).unwrap();

    assert_eq!(poll_memory_count_for_source(&h.pool, source_id, 1).await, 1);
    let (id, _, _, _) = first_memory_for_source(&h.pool, source_id).await;
    assert_eq!(stored_realm(&h.pool, id).await.as_deref(), Some("aa"));
}

/// Issued tokens carry both realms. Driven through the real `/auth/token`
/// exchange against a real `api_clients` row, then spent on a write, so the
/// assertion covers the whole path from stored credential to stamped memory.
#[sqlx::test(migrations = "./migrations")]
async fn an_issued_token_carries_the_clients_realms(pool: PgPool) {
    const API_KEY: &str = "realm-integration-test-key";

    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    register_client(&pool, "aa-teammate", API_KEY, Some("aa"), &["aa"]).await;
    let h = setup(pool, ollama.uri()).await;

    let (status, body) = post(&h.router, "/auth/token", "", json!({"api_key": API_KEY})).await;
    assert_eq!(status, StatusCode::OK, "token exchange failed: {body:?}");
    let issued = body["token"].as_str().unwrap().to_string();

    let claims = crate::auth::jwt::validate_token(&issued, &h.jwt_secret).unwrap();
    assert_eq!(
        claims.write_realm.map(|r| r.to_string()),
        Some("aa".to_string())
    );
    assert_eq!(
        claims
            .read_realms
            .iter()
            .map(|r| r.to_string())
            .collect::<Vec<_>>(),
        vec!["aa".to_string()]
    );

    let (status, body) = post(
        &h.router,
        "/memories",
        &issued,
        json!({"content": "written with an exchanged token"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    assert_eq!(body["realm"], "aa");
}

/// A client registered before Realm existed is refused a token outright.
/// Grandfathering was rejected: a pre-Realm credential is one
/// whose audience nobody has decided, and deciding it silently is the leak.
///
/// The refusal is 403, not 401 — the API key is genuine, and presenting it
/// again will never help. The row has to be reissued with a Realm.
#[sqlx::test(migrations = "./migrations")]
async fn a_client_registered_before_realm_is_refused_a_token(pool: PgPool) {
    const API_KEY: &str = "pre-realm-integration-test-key";

    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    register_client(&pool, "sms-bridge", API_KEY, None, &[]).await;
    let h = setup(pool, ollama.uri()).await;

    let (status, body) = post(&h.router, "/auth/token", "", json!({"api_key": API_KEY})).await;

    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unrotated client must not be issued a token at all, got {body:?}"
    );
    assert!(
        body["token"].is_null(),
        "no token may be handed back with the refusal: {body:?}"
    );
}

/// A write realm over an empty read set is realm-less: the credential could
/// stamp a row and then not read it back, and every route touching Memory
/// data would refuse it downstream. It is refused a token instead.
///
/// Its mirror is not: a read-only row — no write realm, a non-empty read set —
/// is a coherent credential and is minted one. "Nothing to stamp" is not "no
/// realm"; the write refusal belongs on the write, and
/// `a_credential_with_no_write_realm_is_refused_every_write` is where it lands.
#[sqlx::test(migrations = "./migrations")]
async fn a_write_realm_over_an_empty_read_set_is_refused_a_token(pool: PgPool) {
    const WRITE_ONLY_KEY: &str = "write-only-integration-test-key";
    const READ_ONLY_KEY: &str = "read-only-integration-test-key";

    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    register_client(
        &pool,
        "writes-but-reads-nothing",
        WRITE_ONLY_KEY,
        Some("aa"),
        &[],
    )
    .await;
    register_client(
        &pool,
        "reads-but-writes-nothing",
        READ_ONLY_KEY,
        None,
        &["aa"],
    )
    .await;
    let h = setup(pool, ollama.uri()).await;

    let (status, body) = post(
        &h.router,
        "/auth/token",
        "",
        json!({"api_key": WRITE_ONLY_KEY}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a client that can read nothing must be refused a token, got {body:?}"
    );
    assert!(
        body["token"].is_null(),
        "no token may be handed back with the refusal: {body:?}"
    );

    let (status, body) = post(
        &h.router,
        "/auth/token",
        "",
        json!({"api_key": READ_ONLY_KEY}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a read-only client must still be minted a token, got {body:?}"
    );
    assert!(body["token"].is_string(), "no token issued: {body:?}");
}

/// The extractor door, over HTTP. Exchange can no longer mint a realm-less
/// token, so this presents one built directly with `create_token` — the shape
/// an operator's older token, or any other issuance path, could still carry —
/// to real routes through the real router.
///
/// A unit test on the extractor cannot show what the caller observes; this
/// asserts the status code that reaches the wire, on a read and on a write.
#[sqlx::test(migrations = "./migrations")]
async fn a_realm_less_token_is_refused_403_on_every_route(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    // Something to ask for, written by a credential that does carry realms.
    let existing = create_as(&h, &h.token, "stored before the realm-less call").await;

    let realmless = h.token_for(None, &[]);

    let (status, body) = post(
        &h.router,
        "/memories",
        &realmless,
        json!({"content": "written by a credential with no realm"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a realm-less token must be refused on write, got {body:?}"
    );

    let (status, body) = get(&h.router, &format!("/memories/{existing}"), &realmless).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a realm-less token must be refused on read, got {body:?}"
    );

    let (status, body) = get(&h.router, "/memories", &realmless).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a realm-less token must be refused on list, got {body:?}"
    );
}

/// The shape the two doors used to disagree about: a write realm with an empty
/// read set. Exchange refuses to mint it; presented anyway, the extractor
/// refuses it as realm-less — 403 at the auth seam, not a 403 further in from
/// the store seam on some routes and a success on others.
#[sqlx::test(migrations = "./migrations")]
async fn a_write_realm_over_an_empty_read_set_is_refused_403_at_the_door(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let existing = create_as(&h, &h.token, "stored before the write-only call").await;
    let writes_nothing_readable = h.token_for(Some("aa"), &[]);

    let (status, body) = post(
        &h.router,
        "/memories",
        &writes_nothing_readable,
        json!({"content": "a write nobody holding this could read back"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a write-only credential must be refused on write, got {body:?}"
    );

    let (status, body) = get(
        &h.router,
        &format!("/memories/{existing}"),
        &writes_nothing_readable,
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a write-only credential must be refused on read, got {body:?}"
    );
}

/// The other half of the same door: a read-only token — no write realm, a
/// non-empty read set — authenticates and reads over HTTP. Refusing it here
/// would break the owner-side read-only shape the store seam is built to
/// serve.
#[sqlx::test(migrations = "./migrations")]
async fn a_read_only_token_still_reads_over_http(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let existing = create_as(&h, &h.token, "readable by a read-only credential").await;
    let read_only = h.token_for(None, &["aa", "private"]);

    let (status, body) = get(&h.router, &format!("/memories/{existing}"), &read_only).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a read-only credential must still read, got {body:?}"
    );
}

/// The other side of the cutover: a credential that does carry realms is
/// untouched by the refusal — it exchanges, reads, and writes exactly as
/// before. Every rotated client is this shape.
#[sqlx::test(migrations = "./migrations")]
async fn a_realm_carrying_client_is_unaffected_by_the_cutover(pool: PgPool) {
    const API_KEY: &str = "rotated-integration-test-key";

    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    register_client(
        &pool,
        "cortex-enrich",
        API_KEY,
        Some("private"),
        &["private"],
    )
    .await;
    let h = setup(pool, ollama.uri()).await;

    let (status, body) = post(&h.router, "/auth/token", "", json!({"api_key": API_KEY})).await;
    assert_eq!(status, StatusCode::OK, "token exchange failed: {body:?}");
    let issued = body["token"].as_str().unwrap().to_string();

    let (status, created) = post(
        &h.router,
        "/memories",
        &issued,
        json!({"content": "written after the cutover"}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "write failed: {created:?}");
    assert_eq!(created["realm"], "private");

    let id: Uuid = serde_json::from_value(created["id"].clone()).unwrap();
    let (status, fetched) = get(&h.router, &format!("/memories/{id}"), &issued).await;
    assert_eq!(status, StatusCode::OK, "read failed: {fetched:?}");
}

/// The ingest fallback branch stamps too. When the LLM parse fails, the raw
/// content is stored as a single thought — and that row must carry the poster's
/// realm just as a successfully parsed one does. The fallback is the path a
/// leak would take, since it fires on inputs nobody anticipated.
#[sqlx::test(migrations = "./migrations")]
async fn the_ingest_fallback_thought_carries_the_posting_credentials_realm(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_llm_response(&ollama, "[]").await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;
    let owner = h.token_for(Some("private"), &["aa", "private"]);

    let (status, body) = post(
        &h.router,
        "/ingest/text",
        &owner,
        json!({"content": "notes the parser gives up on", "origin": "test"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let source_id: Uuid = serde_json::from_value(body["source_id"].clone()).unwrap();

    assert_eq!(poll_memory_count_for_source(&h.pool, source_id, 1).await, 1);
    let (id, mtype, _, _) = first_memory_for_source(&h.pool, source_id).await;
    assert_eq!(mtype, "thought", "expected the fallback branch");
    assert_eq!(stored_realm(&h.pool, id).await.as_deref(), Some("private"));
}

// ---------------------------------------------------------------------------
// Realm enforcement — the contract half. The boundary is live: a
// credential issued for one Realm cannot reach another Realm's memories by any
// read path.
//
// These assert what a caller observes over HTTP. Nothing here names a column,
// a predicate or a status the error module does not already define, so the
// seam can move again without rewriting them.
// ---------------------------------------------------------------------------

/// A token carrying no realm at all — the shape every credential in production
/// had before rotation, and the shape the boundary refuses outright.
fn realmless_token(h: &Harness) -> String {
    create_token(
        Uuid::new_v4(),
        "unrotated-client",
        &["all".to_string()],
        &RealmAccess::default(),
        &h.jwt_secret,
        1,
    )
    .unwrap()
}

/// Create a memory as `token` and return its id.
async fn create_as(h: &Harness, token: &str, content: &str) -> Uuid {
    let (status, body) = post(&h.router, "/memories", token, json!({"content": content})).await;
    assert_eq!(status, StatusCode::CREATED, "create failed: {body:?}");
    serde_json::from_value(body["id"].clone()).unwrap()
}

/// Ids `token` gets back from a listing.
async fn list_as(h: &Harness, token: &str, uri: &str) -> Vec<Uuid> {
    let (status, body) = get(&h.router, uri, token).await;
    assert_eq!(status, StatusCode::OK, "list failed: {body:?}");
    body["data"]
        .as_array()
        .unwrap_or_else(|| panic!("expected data array, got {body:?}"))
        .iter()
        .map(|m| serde_json::from_value(m["id"].clone()).unwrap())
        .collect()
}

/// Ids `token` gets back from a search on one retrieval arm.
async fn search_as(h: &Harness, token: &str, query: &str, mode: &str) -> Vec<Uuid> {
    search_body_as(
        h,
        token,
        json!({"query": query, "mode": mode, "rerank": false}),
    )
    .await
}

/// The same, for a test that needs to put extra fields in the request body.
async fn search_body_as(h: &Harness, token: &str, body: Value) -> Vec<Uuid> {
    let (status, body) = post(&h.router, "/search", token, body).await;
    assert_eq!(status, StatusCode::OK, "search failed: {body:?}");
    result_ids(&body)
}

/// Both retrieval arms need an embedding on the row, and the instant-store
/// backfill writes it in the background.
async fn wait_for_embeddings(h: &Harness, ids: &[Uuid]) {
    for id in ids {
        poll_pending_cleared(&h.pool, *id).await;
    }
}

/// The headline guarantee: a credential scoped to `aa` cannot reach a
/// `private` Memory by list, by search, or by direct fetch. A control Memory
/// in the caller's own realm rides along, so a test that passes because
/// nothing came back at all is a failing test.
#[sqlx::test(migrations = "./migrations")]
async fn a_credential_cannot_reach_another_realm_by_list_search_or_fetch(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let owner = h.token_for(Some("private"), &["aa", "private"]);
    let teammate = h.token_for(Some("aa"), &["aa"]);

    let private_memory = create_as(&h, &owner, "porcupine dentist appointment").await;
    let aa_memory = create_as(&h, &teammate, "porcupine gateway firmware").await;

    let (status, body) = get(&h.router, &format!("/memories/{private_memory}"), &teammate).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "a direct fetch across realms must be refused, got {body:?}"
    );

    let listed = list_as(&h, &teammate, "/memories?per_page=50").await;
    assert!(
        !listed.contains(&private_memory),
        "the listing must withhold another realm's memory, got {listed:?}"
    );
    assert!(
        listed.contains(&aa_memory),
        "control missing, got {listed:?}"
    );

    let found = search_as(&h, &teammate, "porcupine", "hybrid").await;
    assert!(
        !found.contains(&private_memory),
        "search must withhold another realm's memory, got {found:?}"
    );
    assert!(found.contains(&aa_memory), "control missing, got {found:?}");
}

/// Search is proven safe on both legs. The fused hybrid query is the case that
/// matters — a predicate applied to only one arm still lets the other arm's
/// rows through the FULL OUTER JOIN — but each single arm is asserted too, so
/// a leg that silently stopped filtering is visible on its own.
#[sqlx::test(migrations = "./migrations")]
async fn search_cannot_cross_realms_on_either_arm(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let owner = h.token_for(Some("private"), &["aa", "private"]);
    let teammate = h.token_for(Some("aa"), &["aa"]);

    let private_memory = create_as(&h, &owner, "wolverine private-realm note").await;
    let aa_memory = create_as(&h, &teammate, "wolverine aa-realm note").await;
    wait_for_embeddings(&h, &[private_memory, aa_memory]).await;

    for mode in ["hybrid", "vector", "fulltext"] {
        let found = search_as(&h, &teammate, "wolverine", mode).await;
        assert!(
            !found.contains(&private_memory),
            "the {mode} arm leaked another realm's memory, got {found:?}"
        );
        assert!(
            found.contains(&aa_memory),
            "the {mode} arm lost the control, got {found:?}"
        );
    }
}

/// The owner reads the union, so that Cortex remains one brain rather than two.
#[sqlx::test(migrations = "./migrations")]
async fn a_credential_reading_every_realm_sees_the_union(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let owner = h.token_for(Some("private"), &["aa", "private"]);
    let teammate = h.token_for(Some("aa"), &["aa"]);

    let private_memory = create_as(&h, &owner, "aardvark private-realm note").await;
    let aa_memory = create_as(&h, &teammate, "aardvark aa-realm note").await;
    wait_for_embeddings(&h, &[private_memory, aa_memory]).await;

    for id in [private_memory, aa_memory] {
        let (status, _) = get(&h.router, &format!("/memories/{id}"), &owner).await;
        assert_eq!(status, StatusCode::OK, "the owner must fetch {id}");
    }

    let listed = list_as(&h, &owner, "/memories?per_page=50").await;
    assert!(
        listed.contains(&private_memory) && listed.contains(&aa_memory),
        "the owner's listing must carry both realms, got {listed:?}"
    );

    let found = search_as(&h, &owner, "aardvark", "hybrid").await;
    assert!(
        found.contains(&private_memory) && found.contains(&aa_memory),
        "the owner's search must carry both realms, got {found:?}"
    );
}

/// Nothing a caller sends widens what it may read. The realms travel on the
/// credential and are bound into the query from there; a query string or a
/// body field naming a realm is just an unknown parameter.
#[sqlx::test(migrations = "./migrations")]
async fn no_request_parameter_widens_the_callers_realms(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let owner = h.token_for(Some("private"), &["aa", "private"]);
    let teammate = h.token_for(Some("aa"), &["aa"]);
    let private_memory = create_as(&h, &owner, "badger private content").await;
    wait_for_embeddings(&h, &[private_memory]).await;

    for uri in [
        "/memories?per_page=50&realm=private",
        "/memories?per_page=50&read_realms=private",
        "/memories?per_page=50&realm=aa,private",
    ] {
        let listed = list_as(&h, &teammate, uri).await;
        assert!(
            !listed.contains(&private_memory),
            "{uri} must not widen the caller's realms, got {listed:?}"
        );
    }

    for extra in [
        json!({"query": "badger", "rerank": false, "realm": "private"}),
        json!({"query": "badger", "rerank": false, "read_realms": ["aa", "private"]}),
    ] {
        let found = search_body_as(&h, &teammate, extra.clone()).await;
        assert!(
            !found.contains(&private_memory),
            "{extra} must not widen the caller's realms, got {found:?}"
        );
    }
}

/// A Memory carrying no Realm reads as `private`: withheld from a credential
/// that cannot read `private`, and visible to one that can. This is the shape
/// every row written before the backfill has, and the shape a new ingestion
/// path that forgets to stamp would produce — so it fails closed.
#[sqlx::test(migrations = "./migrations")]
async fn a_memory_with_no_realm_is_treated_as_private(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    // Straight into the table, because no credential can produce this row: an
    // unstamped Memory is a leftover, not something a caller writes today.
    let unclassified = seed_tagged_search_memory(
        &h.pool,
        "hedgehog unclassified note",
        embed_vec(1.0, 0.0),
        &[],
    )
    .await;
    assert_eq!(stored_realm(&h.pool, unclassified).await, None);

    let teammate = h.token_for(Some("aa"), &["aa"]);
    let (status, _) = get(&h.router, &format!("/memories/{unclassified}"), &teammate).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "an unclassified memory must read as private"
    );
    assert!(!list_as(&h, &teammate, "/memories?per_page=50")
        .await
        .contains(&unclassified));
    assert!(!search_as(&h, &teammate, "hedgehog", "hybrid")
        .await
        .contains(&unclassified));

    let owner = h.token_for(Some("private"), &["private"]);
    let (status, _) = get(&h.router, &format!("/memories/{unclassified}"), &owner).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a reader of private must still see it"
    );
    assert!(list_as(&h, &owner, "/memories?per_page=50")
        .await
        .contains(&unclassified));
}

/// A credential carrying no Realm is refused on every path through the seam,
/// read and write alike. Not defaulted, not grandfathered: the seam cannot be
/// built without a read set, so there is no path on which the omission goes
/// unnoticed.
#[sqlx::test(migrations = "./migrations")]
async fn a_credential_with_no_realm_is_refused(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let existing = create_as(&h, &h.token, "something already stored").await;
    let unrotated = realmless_token(&h);

    let (status, _) = get(&h.router, "/memories?per_page=50", &unrotated).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "list must be refused");

    let (status, _) = get(&h.router, &format!("/memories/{existing}"), &unrotated).await;
    assert_eq!(status, StatusCode::FORBIDDEN, "fetch must be refused");

    let (status, _) = post(
        &h.router,
        "/search",
        &unrotated,
        json!({"query": "something", "rerank": false}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "search must be refused");

    let (status, _) = post(
        &h.router,
        "/memories",
        &unrotated,
        json!({"content": "an unrotated write"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "create must be refused");

    let (status, _) = post(
        &h.router,
        "/ingest/text",
        &unrotated,
        json!({"content": "an unrotated ingest", "origin": "test"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "ingest must be refused");
}

/// Denial is distinguishable from absence. A caller refused a Memory outside
/// its Realm learns that access was refused; a caller asking for a Memory that
/// does not exist learns that instead.
///
/// The distinction is drawn only where the caller already holds the id and so
/// learns nothing from it. Listing and search never draw it: there an
/// inadmissible Memory is simply absent, because a gap or a count is itself
/// disclosure. That is the reading this repo takes of the spec's user story 35
/// alongside its cross-realm safety requirement.
#[sqlx::test(migrations = "./migrations")]
async fn denial_is_distinguishable_from_absence(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let owner = h.token_for(Some("private"), &["private"]);
    let private_memory = create_as(&h, &owner, "a memory that certainly exists").await;
    let teammate = h.token_for(Some("aa"), &["aa"]);

    let (refused, body) = get(&h.router, &format!("/memories/{private_memory}"), &teammate).await;
    assert_eq!(refused, StatusCode::FORBIDDEN, "got {body:?}");

    let (absent, body) = get(
        &h.router,
        &format!("/memories/{}", Uuid::new_v4()),
        &teammate,
    )
    .await;
    assert_eq!(absent, StatusCode::NOT_FOUND, "got {body:?}");
    assert_ne!(
        refused, absent,
        "a refusal must not be spelled as a nonexistence"
    );
}

/// Ingest text as `token` and return the source id, once its memories exist.
async fn ingest_as(h: &Harness, token: &str, content: &str) -> Uuid {
    let (status, body) = post(
        &h.router,
        "/ingest/text",
        token,
        json!({"content": content, "origin": "test"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "ingest failed: {body:?}");
    let source_id: Uuid = serde_json::from_value(body["source_id"].clone()).unwrap();
    assert_eq!(poll_memory_count_for_source(&h.pool, source_id, 1).await, 1);
    source_id
}

/// Ids in a `/sources` listing.
async fn source_ids(h: &Harness, token: &str) -> Vec<Uuid> {
    let (status, body) = get(&h.router, "/sources?per_page=50", token).await;
    assert_eq!(status, StatusCode::OK, "sources list failed: {body:?}");
    body["data"]
        .as_array()
        .unwrap_or_else(|| panic!("expected data array, got {body:?}"))
        .iter()
        .map(|s| serde_json::from_value(s["id"].clone()).unwrap())
        .collect()
}

/// A Source is the raw text its memories were extracted from — all of them at
/// once, before anyone split it up — so it is gated on their realms, by
/// listing and by id alike. Without this a teammate refused every Memory from
/// a private ingest could still read all of them at once, concatenated, as the
/// source body.
#[sqlx::test(migrations = "./migrations")]
async fn a_source_is_gated_on_the_realms_of_its_memories(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_llm_response(
        &ollama,
        r#"[{"content":"vendor quoted six weeks","type":"fact","tags":[],"confidence":0.9}]"#,
    )
    .await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let owner = h.token_for(Some("private"), &["aa", "private"]);
    let teammate = h.token_for(Some("aa"), &["aa"]);

    let private_source = ingest_as(&h, &owner, "the vendor quoted six weeks").await;
    let aa_source = ingest_as(&h, &teammate, "the gateway shipped on friday").await;

    let (status, body) = get(&h.router, &format!("/sources/{private_source}"), &teammate).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "the raw source body must be refused, not merely emptied of memories: {body:?}"
    );

    let listed = source_ids(&h, &teammate).await;
    assert!(
        !listed.contains(&private_source),
        "the sources listing must withhold another realm's source, got {listed:?}"
    );
    assert!(
        listed.contains(&aa_source),
        "control missing from the sources listing, got {listed:?}"
    );

    let (status, body) = get(&h.router, &format!("/sources/{aa_source}"), &teammate).await;
    assert_eq!(status, StatusCode::OK, "own-realm fetch failed: {body:?}");
    assert_eq!(
        body["memories"].as_array().map(|m| m.len()),
        Some(1),
        "a readable source must still carry its memories, got {body:?}"
    );

    let listed = source_ids(&h, &owner).await;
    assert!(
        listed.contains(&private_source) && listed.contains(&aa_source),
        "the owner must see every source, got {listed:?}"
    );
    for id in [private_source, aa_source] {
        let (status, _) = get(&h.router, &format!("/sources/{id}"), &owner).await;
        assert_eq!(status, StatusCode::OK, "the owner must fetch source {id}");
    }
}

/// POST a one-file multipart upload, the shape `/ingest/audio` accepts.
async fn post_audio(router: &Router, token: &str) -> StatusCode {
    const BOUNDARY: &str = "cortex-realm-it-boundary";
    let body = format!(
        "--{BOUNDARY}\r\n\
         Content-Disposition: form-data; name=\"file\"; filename=\"note.wav\"\r\n\
         Content-Type: audio/wav\r\n\r\n\
         not really audio\r\n\
         --{BOUNDARY}--\r\n"
    );
    let req = Request::builder()
        .method(Method::POST)
        .uri("/ingest/audio")
        .header("authorization", format!("Bearer {token}"))
        .header(
            "content-type",
            format!("multipart/form-data; boundary={BOUNDARY}"),
        )
        .body(Body::from(body))
        .unwrap();
    router.clone().oneshot(req).await.unwrap().status()
}

/// The audio door writes a Source too. It used to take a caller without ever
/// asking what that caller's realms were, so a credential refused everywhere
/// else could still put rows in the table through it.
#[sqlx::test(migrations = "./migrations")]
async fn an_audio_ingest_refuses_a_credential_that_cannot_write(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    assert_eq!(
        post_audio(&h.router, &realmless_token(&h)).await,
        StatusCode::FORBIDDEN,
        "a realm-less credential must be refused"
    );
    assert_eq!(
        post_audio(&h.router, &h.token_for(None, &["aa"])).await,
        StatusCode::FORBIDDEN,
        "a credential with no write realm must be refused"
    );
    assert_eq!(
        post_audio(&h.router, &h.token_for(Some("aa"), &["aa"])).await,
        StatusCode::OK,
        "a credential issued for a realm must still be able to upload"
    );

    let sources: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sources")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!(sources, 1, "only the admitted upload may reach the table");
}

/// A credential that reads a realm but writes none is refused every write,
/// rather than stamping nothing.
///
/// Stamping nothing would be the worst of both: the row reads as `private`, so
/// a teammate would write memories it could not then read back, and would be
/// told 403 about its own work. Which realm to stamp instead is not something
/// to guess from the read set — that set is plural for the owner. Reads are
/// untouched: a read-only credential is a coherent thing to issue.
#[sqlx::test(migrations = "./migrations")]
async fn a_credential_with_no_write_realm_is_refused_every_write(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let existing = create_as(&h, &h.token, "aardwolf already stored").await;
    let read_only = h.token_for(None, &["aa", "private"]);

    let (status, body) = post(
        &h.router,
        "/memories",
        &read_only,
        json!({"content": "a write with nothing to stamp"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "create must be refused: {body:?}"
    );

    let (status, _) = put(
        &h.router,
        &format!("/memories/{existing}"),
        &read_only,
        json!({"tags": ["edited"]}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "update must be refused");

    let (status, _) = post(
        &h.router,
        &format!("/memories/{existing}/supersede"),
        &read_only,
        json!({"content": "a rewrite with nothing to stamp"}),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "supersede must be refused");

    let (status, _) = post(
        &h.router,
        "/ingest/text",
        &read_only,
        json!({"content": "an ingest with nothing to stamp", "origin": "test"}),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "ingest must be refused on the request path, not in the spawned task"
    );

    // ...and reading is untouched.
    let (status, _) = get(&h.router, &format!("/memories/{existing}"), &read_only).await;
    assert_eq!(
        status,
        StatusCode::OK,
        "a read-only credential must still read"
    );
    assert!(list_as(&h, &read_only, "/memories?per_page=50")
        .await
        .contains(&existing));
}

/// Insert one version of a memory directly, so a test can build a supersede
/// chain whose rows disagree about realm — the shape the Realm backfill can
/// leave behind, and one no sequence of API calls produces today.
async fn seed_version(pool: &PgPool, content: &str, realm: &str, version: i32) -> Uuid {
    sqlx::query_scalar::<_, Uuid>(
        "INSERT INTO memories (content, type, is_active, confidence, realm, version)
         VALUES ($1, 'thought'::memory_type, true, 0.8, $2, $3) RETURNING id",
    )
    .bind(content)
    .bind(realm)
    .bind(version)
    .fetch_one(pool)
    .await
    .unwrap()
}

/// A history is filtered row by row rather than admitted wholesale off its
/// head. Realm is inherited on a supersede today, but the backfill classified
/// rows individually, so an older chain can be genuinely mixed — and the
/// superseded version's content is exactly what the boundary is protecting.
#[sqlx::test(migrations = "./migrations")]
async fn a_mixed_realm_history_returns_only_the_admissible_versions(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let first = seed_version(&h.pool, "wombat first version", "private", 1).await;
    let second = seed_version(&h.pool, "wombat second version", "aa", 2).await;
    sqlx::query("UPDATE memories SET superseded_by = $2, is_active = false WHERE id = $1")
        .bind(first)
        .bind(second)
        .execute(&h.pool)
        .await
        .unwrap();

    let history_ids = |body: &Value| -> Vec<Uuid> {
        body.as_array()
            .unwrap_or_else(|| panic!("expected a history array, got {body:?}"))
            .iter()
            .map(|m| serde_json::from_value(m["id"].clone()).unwrap())
            .collect()
    };

    let teammate = h.token_for(Some("aa"), &["aa"]);
    let (status, body) = get(&h.router, &format!("/memories/{second}/history"), &teammate).await;
    assert_eq!(status, StatusCode::OK, "history failed: {body:?}");
    assert_eq!(
        history_ids(&body),
        vec![second],
        "an inadmissible version must be absent from the history, got {body:?}"
    );

    let owner = h.token_for(Some("private"), &["aa", "private"]);
    let (status, body) = get(&h.router, &format!("/memories/{second}/history"), &owner).await;
    assert_eq!(status, StatusCode::OK, "history failed: {body:?}");
    assert_eq!(
        history_ids(&body),
        vec![first, second],
        "the owner must see the whole chain, got {body:?}"
    );

    let (status, _) = get(&h.router, &format!("/memories/{first}/history"), &teammate).await;
    assert_eq!(
        status,
        StatusCode::FORBIDDEN,
        "asking about a version outside the caller's realms must be refused, \
         not answered with an empty history"
    );
}

// ---------------------------------------------------------------------------
// Sequestered. A Memory that stays reachable by explicit search but
// is never surfaced unprompted.
//
// "Unprompted recall" is the recency-ordered listing the SessionStart hook
// injects into every session; "explicit search" is /search. These tests assert
// that one Memory is in the second and out of the first, over HTTP, without
// naming a tag column or a predicate.
// ---------------------------------------------------------------------------

/// Ids returned by the unprompted read path, in the order it returns them.
async fn listed_ids(h: &Harness, uri: &str) -> Vec<Uuid> {
    list_as(h, &h.token, uri).await
}

/// Ids an explicit search returns for `query` on one retrieval arm. The arm is
/// a parameter because a sequestered memory has to come back on both: the
/// exclusion lives on the read path, and a version of it that leaked into
/// either arm's SQL would be invisible to a single-arm test.
async fn searched_ids(h: &Harness, query: &str, mode: &str) -> Vec<Uuid> {
    search_as(h, &h.token, query, mode).await
}

/// Create a memory and return its id and the tags it came back carrying.
async fn create_memory(h: &Harness, body: Value) -> (Uuid, Vec<String>) {
    let (status, body) = post(&h.router, "/memories", &h.token, body).await;
    assert_eq!(status, StatusCode::CREATED, "create failed: {body:?}");
    (
        serde_json::from_value(body["id"].clone()).unwrap(),
        serde_json::from_value(body["tags"].clone()).unwrap(),
    )
}

/// The whole point of the feature, asserted on one Memory: present in explicit
/// search — on the fulltext arm and, once its embedding lands, on the semantic
/// arm too — and absent from unprompted recall. A second, ordinary Memory rides
/// along as the control: it must appear everywhere, so a test that passes
/// because nothing at all came back is a failing test.
#[sqlx::test(migrations = "./migrations")]
async fn a_sequestered_memory_is_searched_but_never_recalled_unprompted(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let (hidden, _) = create_memory(
        &h,
        json!({"content": "porcupine registrar login", "tags": ["sequestered"]}),
    )
    .await;
    let (control, _) = create_memory(&h, json!({"content": "porcupine vent schedule"})).await;

    let found = searched_ids(&h, "porcupine", "fulltext").await;
    assert!(
        found.contains(&hidden),
        "the fulltext arm must still return a sequestered memory, got {found:?}"
    );
    assert!(found.contains(&control), "control missing from search");

    // The semantic arm searches only rows that already carry an embedding, so
    // wait for the instant-store backfill before asking it anything.
    poll_pending_cleared(&h.pool, hidden).await;
    poll_pending_cleared(&h.pool, control).await;
    let found = searched_ids(&h, "porcupine", "vector").await;
    assert!(
        found.contains(&hidden),
        "the semantic arm must still return a sequestered memory, got {found:?}"
    );
    assert!(
        found.contains(&control),
        "control missing from the semantic arm"
    );

    let listed = listed_ids(&h, "/memories?per_page=50").await;
    assert!(
        !listed.contains(&hidden),
        "unprompted recall must not carry a sequestered memory, got {listed:?}"
    );
    assert!(
        listed.contains(&control),
        "unprompted recall must still carry ordinary memories, got {listed:?}"
    );
}

/// An obvious credential shape is sequestered at ingest, with no caller
/// involvement — so the protection does not depend on anyone noticing.
#[sqlx::test(migrations = "./migrations")]
async fn an_obvious_credential_is_sequestered_at_ingest(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let (credential, tags) = create_memory(
        &h,
        json!({"content": "namecheap login\npassword: hunter2sesame", "tags": ["registrar"]}),
    )
    .await;
    assert!(
        tags.iter().any(|t| t == "sequestered"),
        "a credential shape must come back sequestered, got {tags:?}"
    );
    assert!(
        tags.iter().any(|t| t == "registrar"),
        "the caller's own tags must survive, got {tags:?}"
    );

    let (ordinary, tags) = create_memory(
        &h,
        json!({"content": "reset the namecheap password sometime this week"}),
    )
    .await;
    assert!(
        !tags.iter().any(|t| t == "sequestered"),
        "prose about a password is not a credential, got {tags:?}"
    );

    let listed = listed_ids(&h, "/memories?per_page=50").await;
    assert!(!listed.contains(&credential), "got {listed:?}");
    assert!(listed.contains(&ordinary), "got {listed:?}");
}

/// The automatic rule is allowed to be wrong. A Memory it sequesters by mistake
/// is still findable three ways: by explicit search, by id, and by asking the
/// listing for the reserved tag by name. Only the unprompted push loses it.
#[sqlx::test(migrations = "./migrations")]
async fn a_wrongly_sequestered_memory_is_still_findable(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let (id, tags) = create_memory(
        &h,
        json!({"content": "the demo aardvark password: placeholder123 is fake"}),
    )
    .await;
    assert!(
        tags.iter().any(|t| t == "sequestered"),
        "expected the rule to fire on this one, got {tags:?}"
    );

    assert!(
        searched_ids(&h, "aardvark", "fulltext").await.contains(&id),
        "search must still find it"
    );

    let (status, body) = get(&h.router, &format!("/memories/{id}"), &h.token).await;
    assert_eq!(status, StatusCode::OK, "fetch by id must still work");
    assert_eq!(body["id"], json!(id.to_string()));

    let asked_for = listed_ids(&h, "/memories?per_page=50&tag=sequestered").await;
    assert!(
        asked_for.contains(&id),
        "asking for the tag by name is prompted, so it must return, got {asked_for:?}"
    );
}

/// Sequestering is caller-settable in both directions: a Memory can be marked
/// by hand, and unmarked again. That is what makes it weaker than Realm, and
/// what makes a false positive cheap to undo.
#[sqlx::test(migrations = "./migrations")]
async fn a_memory_can_be_sequestered_and_unsequestered_by_hand(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let (id, _) = create_memory(
        &h,
        json!({"content": "wolverine gate code", "tags": ["house"]}),
    )
    .await;
    assert!(
        listed_ids(&h, "/memories?per_page=50").await.contains(&id),
        "precondition: an ordinary memory is recalled unprompted"
    );

    let (status, body) = put(
        &h.router,
        &format!("/memories/{id}"),
        &h.token,
        json!({"tags": ["house", "sequestered"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "marking failed: {body:?}");
    assert!(
        !listed_ids(&h, "/memories?per_page=50").await.contains(&id),
        "a hand-marked memory must drop out of unprompted recall"
    );

    let (status, body) = put(
        &h.router,
        &format!("/memories/{id}"),
        &h.token,
        json!({"tags": ["house"]}),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "unmarking failed: {body:?}");
    assert!(
        listed_ids(&h, "/memories?per_page=50").await.contains(&id),
        "removing the tag must put it back into unprompted recall"
    );
}

/// The ingest path stamps too. Memories the background parse creates go through
/// the same seam, so a credential swept in as text is sequestered without the
/// poster doing anything.
#[sqlx::test(migrations = "./migrations")]
async fn an_ingested_credential_is_sequestered_without_the_poster_asking(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_llm_response(
        &ollama,
        r#"[{"content":"registrar password: hunter2sesame","type":"fact","tags":[],"confidence":0.9}]"#,
    )
    .await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let (status, body) = post(
        &h.router,
        "/ingest/text",
        &h.token,
        json!({"content": "the registrar password is hunter2sesame", "origin": "test"}),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    let source_id: Uuid = serde_json::from_value(body["source_id"].clone()).unwrap();

    assert_eq!(poll_memory_count_for_source(&h.pool, source_id, 1).await, 1);
    let (id, _, _, tags) = first_memory_for_source(&h.pool, source_id).await;
    assert!(
        tags.iter().any(|t| t == "sequestered"),
        "an ingested credential must be sequestered, got {tags:?}"
    );
    assert!(
        !listed_ids(&h, "/memories?per_page=50").await.contains(&id),
        "and must not reach unprompted recall"
    );
}

/// Only the bare listing withholds. Every filtered listing is a question the
/// caller asked and answers it in full — including the ones the background
/// workers ask: they select their backlog by tag (`embed:pending`, the
/// enrichment states) and by `missing_embedding`, so a sequestered row hidden
/// from a filtered listing would never be embedded, and would then be missing
/// from the semantic arm of search forever.
#[sqlx::test(migrations = "./migrations")]
async fn a_filtered_listing_still_returns_sequestered_memories(pool: PgPool) {
    let ollama = MockServer::start().await;
    // Never answers, so `embed:pending` stays on the row for the whole test —
    // this is exactly the state the embedding worker goes looking for.
    Mock::given(method("POST"))
        .and(path("/api/embed"))
        .respond_with(ResponseTemplate::new(500))
        .mount(&ollama)
        .await;
    let h = setup(pool, ollama.uri()).await;

    let (id, tags) = create_memory(
        &h,
        json!({"content": "namecheap\npassword: hunter2sesame",
               "tags": ["registrar"], "source": "sms", "type": "fact"}),
    )
    .await;
    assert!(
        tags.iter().any(|t| t == "sequestered"),
        "precondition: this memory is sequestered, got {tags:?}"
    );

    assert!(
        !listed_ids(&h, "/memories?per_page=50").await.contains(&id),
        "precondition: the bare listing withholds it"
    );

    for uri in [
        "/memories?per_page=50&tag=registrar",
        "/memories?per_page=50&tag=sequestered",
        "/memories?per_page=50&tag=embed:pending",
        "/memories?per_page=50&missing_embedding=true",
        "/memories?per_page=50&source=sms",
        "/memories?per_page=50&type=fact",
    ] {
        let listed = listed_ids(&h, uri).await;
        assert!(
            listed.contains(&id),
            "{uri} is an explicit question and must answer it in full, got {listed:?}"
        );
    }
}

// ---------------------------------------------------------------------------
// Unprompted recall reads authored memories only.
//
// The read the SessionStart hook performs used to be the twenty globally
// newest active memories with no filter of any kind, and the highest-frequency
// writers in the corpus are the mail, calendar and SMS pollers. These tests
// assert what a caller observes over HTTP from the endpoint that replaces it:
// authored provenance, the caller's Realms, never Sequestered — and that
// nothing it withholds has become unreachable.
// ---------------------------------------------------------------------------

/// A swept source of each kind the injection used to be flooded with.
const SWEPT_SOURCES: &[&str] = &["gmail", "email", "outlook", "cozi", "pixel-9-sms"];

/// The ids unprompted recall returns for `token`.
///
/// It answers a bare array rather than a page, so this does not go through
/// `list_as`: there is no `total` and no second page to ask for.
async fn recalled_ids(h: &Harness, token: &str) -> Vec<Uuid> {
    let (status, body) = get(&h.router, "/memories/authored?limit=50", token).await;
    assert_eq!(status, StatusCode::OK, "recall failed: {body:?}");
    ids_of(&body)
}

/// The ids in a bare array of memories.
fn ids_of(body: &Value) -> Vec<Uuid> {
    body.as_array()
        .unwrap_or_else(|| panic!("expected a bare array, got {body:?}"))
        .iter()
        .map(|m| serde_json::from_value(m["id"].clone()).unwrap())
        .collect()
}

/// Create a memory as `token`, carrying `source`, and return its id.
async fn create_from(h: &Harness, token: &str, source: &str, content: &str) -> Uuid {
    let (status, body) = post(
        &h.router,
        "/memories",
        token,
        json!({"content": content, "source": source}),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED, "create failed: {body:?}");
    serde_json::from_value(body["id"].clone()).unwrap()
}

/// The headline change: the read returns authored memories and no swept ones,
/// even though every swept memory here is newer than the authored control and
/// would have crowded it out of the old recency-only read.
#[sqlx::test(migrations = "./migrations")]
async fn unprompted_recall_carries_authored_memories_and_no_swept_ones(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let authored = create_from(&h, &h.token, "claude-code", "pangolin deploy note").await;
    let mut swept = Vec::new();
    for source in SWEPT_SOURCES {
        swept.push(create_from(&h, &h.token, source, &format!("pangolin from {source}")).await);
    }
    // A source nobody has classified. Fail closed: absent by default, rather
    // than pushed into every session because no rule named it.
    let unknown = create_from(&h, &h.token, "some-poller-shipped-next-year", "pangolin?").await;

    let recalled = recalled_ids(&h, &h.token).await;
    assert!(
        recalled.contains(&authored),
        "an authored memory must be recalled, got {recalled:?}"
    );
    for id in &swept {
        assert!(
            !recalled.contains(id),
            "a swept memory reached unprompted recall, got {recalled:?}"
        );
    }
    assert!(
        !recalled.contains(&unknown),
        "an unclassified source must not be recalled by default, got {recalled:?}"
    );

    // The old read, unchanged, still carries everything — this ticket changes
    // the injection's selector, not the generic listing.
    let listed = listed_ids(&h, "/memories?per_page=50").await;
    for id in swept.iter().chain([&authored, &unknown]) {
        assert!(
            listed.contains(id),
            "the bare listing must be unchanged, got {listed:?}"
        );
    }
}

/// Nothing is lost. A swept memory withheld from the push is still returnable
/// by explicit search, on both retrieval arms, and by a filtered listing.
#[sqlx::test(migrations = "./migrations")]
async fn a_swept_memory_is_still_returnable_by_explicit_search(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let swept = create_from(&h, &h.token, "gmail", "aardvark invoice from the vendor").await;
    wait_for_embeddings(&h, &[swept]).await;

    assert!(
        !recalled_ids(&h, &h.token).await.contains(&swept),
        "precondition: unprompted recall withholds it"
    );

    for mode in ["hybrid", "vector", "fulltext"] {
        let found = searched_ids(&h, "aardvark", mode).await;
        assert!(
            found.contains(&swept),
            "the {mode} arm must still return a swept memory, got {found:?}"
        );
    }
    let listed = listed_ids(&h, "/memories?per_page=50&source=gmail").await;
    assert!(
        listed.contains(&swept),
        "a filtered listing is a question the caller asked, got {listed:?}"
    );
}

/// Two credentials with different Realms get different answers from the same
/// call. Both memories are authored, so the only thing separating them is the
/// Realm boundary.
#[sqlx::test(migrations = "./migrations")]
async fn two_credentials_with_different_realms_recall_different_memories(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let owner = h.token_for(Some("private"), &["aa", "private"]);
    let teammate = h.token_for(Some("aa"), &["aa"]);

    let private_memory = create_from(&h, &owner, "claude-code", "quokka dentist appointment").await;
    let aa_memory = create_from(&h, &teammate, "claude-code", "quokka gateway firmware").await;

    let teammate_sees = recalled_ids(&h, &teammate).await;
    assert!(
        !teammate_sees.contains(&private_memory),
        "the push channel must obey the realm boundary, got {teammate_sees:?}"
    );
    assert!(
        teammate_sees.contains(&aa_memory),
        "control missing, got {teammate_sees:?}"
    );

    let owner_sees = recalled_ids(&h, &owner).await;
    assert!(
        owner_sees.contains(&private_memory) && owner_sees.contains(&aa_memory),
        "the owner reads the union, got {owner_sees:?}"
    );
    assert_ne!(
        owner_sees, teammate_sees,
        "two credentials with different realms must get different results"
    );
}

/// The trap this endpoint exists in the shape it does to avoid: unprompted
/// recall is a *selective* read, and on the generic listing the Sequestered
/// exclusion applies to the bare case only. Had this read been expressed as
/// another filter on that listing, Sequestered rows would have walked back into
/// the injection path — the exact leak the exclusion exists to stop.
///
/// So: an authored, in-realm, perfectly recallable Memory that is Sequestered
/// must still be absent here, while remaining present in explicit search.
#[sqlx::test(migrations = "./migrations")]
async fn unprompted_recall_never_returns_a_sequestered_memory(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    let ordinary = create_from(&h, &h.token, "claude-code", "numbat gateway note").await;
    let sequestered = create_from(
        &h,
        &h.token,
        "claude-code",
        "numbat registrar\npassword: hunter2sesame",
    )
    .await;
    let tags: Vec<String> = sqlx::query_scalar("SELECT tags FROM memories WHERE id = $1")
        .bind(sequestered)
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert!(
        tags.iter().any(|t| t == "sequestered"),
        "precondition: the credential is sequestered, got {tags:?}"
    );

    let recalled = recalled_ids(&h, &h.token).await;
    assert!(
        !recalled.contains(&sequestered),
        "an authored but sequestered memory reached unprompted recall, got {recalled:?}"
    );
    assert!(
        recalled.contains(&ordinary),
        "control missing, got {recalled:?}"
    );

    wait_for_embeddings(&h, &[ordinary, sequestered]).await;
    let found = searched_ids(&h, "numbat", "fulltext").await;
    assert!(
        found.contains(&sequestered),
        "explicit search must still return it, got {found:?}"
    );
}

/// `limit` shapes the page and nothing else — there is no parameter on this
/// route that could widen what is eligible for it.
#[sqlx::test(migrations = "./migrations")]
async fn unprompted_recall_takes_a_limit_and_nothing_else(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;

    for i in 0..3 {
        create_from(&h, &h.token, "claude-code", &format!("bilby note {i}")).await;
    }
    let swept = create_from(&h, &h.token, "gmail", "bilby swept").await;

    let (status, body) = get(&h.router, "/memories/authored?limit=2", &h.token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body.as_array().map(|a| a.len()),
        Some(2),
        "limit must shape the page, got {body:?}"
    );

    // Parameters that mean something on the generic listing are simply ignored
    // here; none of them can reintroduce a swept memory.
    for uri in [
        "/memories/authored?limit=50&source=gmail",
        "/memories/authored?limit=50&tag=sequestered",
        "/memories/authored?limit=50&is_active=false",
    ] {
        let (status, body) = get(&h.router, uri, &h.token).await;
        assert_eq!(status, StatusCode::OK, "{uri} failed: {body:?}");
        let ids = ids_of(&body);
        assert!(
            !ids.contains(&swept),
            "{uri} must not widen the selector, got {ids:?}"
        );
    }
}

/// A credential carrying no realm cannot construct the store, so it cannot
/// reach this read either — asserted rather than assumed, because a new
/// endpoint is exactly where that check gets forgotten.
#[sqlx::test(migrations = "./migrations")]
async fn unprompted_recall_refuses_a_realmless_credential(pool: PgPool) {
    let ollama = MockServer::start().await;
    let h = setup(pool, ollama.uri()).await;

    let (status, _) = get(&h.router, "/memories/authored", &realmless_token(&h)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
}

/// Seed `n` synthetic memories in the proportions the live corpus has: swept
/// mail dominates, authored writes are a small minority. Round-robin so the two
/// are interleaved by `created_at` rather than sitting in separate blocks,
/// which is what makes the recency-ordered read do real work.
///
/// ANALYZE afterwards for the same reason `seed_memories` does it — without
/// statistics the timing measures the planner's default costs.
async fn seed_mixed_corpus(pool: &PgPool, n: i64) {
    sqlx::query(
        "INSERT INTO memories (content, type, is_active, source, created_at)
         SELECT 'seed memory ' || gs, 'thought'::memory_type, true,
                CASE WHEN gs % 20 = 0 THEN 'claude-code' ELSE 'gmail' END,
                NOW() - (gs || ' seconds')::interval
         FROM generate_series(1, $1) AS gs",
    )
    .bind(n)
    .execute(pool)
    .await
    .unwrap();
    sqlx::query("ANALYZE memories").execute(pool).await.unwrap();
}

/// The perf acceptance criterion: narrowing the injection must not cost the
/// hook anything. Compared against the read it replaces — the bare listing with
/// the COUNT(*) skipped, which is the cheapest form of the old query — rather
/// than against an absolute millisecond budget, because CI may run on a slow,
/// CPU-capped runner shared with other work, where a budget measures
/// the hardware. Same best-of-N reasoning as
/// `recent_with_skip_count_beats_paying_the_count_at_10k_rows`.
///
/// The tolerance is generous on purpose: the claim under test is "no worse",
/// not "faster", and a real regression here would be an order of magnitude — a
/// sequential scan of the corpus per session start — not a few percent.
#[sqlx::test(migrations = "./migrations")]
async fn unprompted_recall_is_no_slower_than_the_read_it_replaces(pool: PgPool) {
    const AUTHORED: &str = "/memories/authored?limit=20";
    const OLD_READ: &str = "/memories?per_page=20&page=1&skip_count=true";

    async fn best_of(h: &Harness, uri: &str, n: u32) -> Duration {
        let mut best = Duration::MAX;
        for _ in 0..n {
            let start = Instant::now();
            let (status, _) = get(&h.router, uri, &h.token).await;
            let elapsed = start.elapsed();
            assert_eq!(status, StatusCode::OK);
            best = best.min(elapsed);
        }
        best
    }

    seed_mixed_corpus(&pool, 10_000).await;
    let ollama = MockServer::start().await;
    let h = setup(pool, ollama.uri()).await;

    // Warm up both paths so neither pays cold-cache costs the other avoids.
    best_of(&h, OLD_READ, 1).await;
    best_of(&h, AUTHORED, 1).await;

    let authored = best_of(&h, AUTHORED, 5).await;
    let old_read = best_of(&h, OLD_READ, 5).await;

    assert!(
        authored < old_read.mul_f32(3.0),
        "unprompted recall ({authored:?}) must be no worse than the unfiltered \
         read it replaces ({old_read:?})"
    );

    // Without this the timing above would also pass on an endpoint that
    // returned nothing at all.
    let (status, body) = get(&h.router, AUTHORED, &h.token).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        body.as_array().map(|a| a.len()),
        Some(20),
        "expected a full page of authored memories, got {body:?}"
    );
}

/// Any method, for the read-only sweep below, which has to reach `DELETE` and
/// multipart routes the typed helpers do not cover. The body is irrelevant to
/// a refusal at the auth seam, which runs before any body extractor.
async fn send(router: &Router, method: Method, uri: &str, token: &str) -> StatusCode {
    let req = Request::builder()
        .method(method)
        .uri(uri)
        .header("authorization", format!("Bearer {token}"))
        .header("content-type", "application/json")
        .body(Body::from("{}"))
        .unwrap();
    router.clone().oneshot(req).await.unwrap().status()
}

/// A read-only credential (read Realms, no write Realm) is refused
/// every mutating route by the server, and nothing it sent changed a row. The
/// targets are real rows the owner created first, so a 403 here is a refusal
/// and not a 404 that happened to block the write.
#[sqlx::test(migrations = "./migrations")]
async fn a_read_only_credential_is_refused_every_mutating_route(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;
    let read_only = h.token_for(None, &["private"]);

    let memory = create_as(&h, &h.token, "owner memory the read-only key must not touch").await;
    let (status, context) = post(&h.router, "/contexts", &h.token, json!({"name": "ctx-60"})).await;
    assert!(status.is_success(), "owner context create failed: {context:?}");
    let context = context["id"].as_str().unwrap().to_string();
    let (status, session) =
        post(&h.router, "/sessions", &h.token, json!({"platform": "test-60"})).await;
    assert!(status.is_success(), "owner session create failed: {session:?}");
    let session = session["id"].as_str().unwrap().to_string();

    let routes = [
        (Method::POST, "/memories".to_string()),
        (Method::PUT, format!("/memories/{memory}")),
        (Method::DELETE, format!("/memories/{memory}")),
        (Method::POST, format!("/memories/{memory}/supersede")),
        (Method::POST, format!("/memories/{memory}/reembed")),
        (Method::POST, "/contexts".to_string()),
        (Method::PUT, format!("/contexts/{context}")),
        (Method::DELETE, format!("/contexts/{context}")),
        (Method::POST, "/sessions".to_string()),
        (Method::PUT, format!("/sessions/{session}")),
        (Method::POST, "/ingest/text".to_string()),
        (Method::POST, "/ingest/audio".to_string()),
    ];
    for (method, uri) in routes {
        let status = send(&h.router, method.clone(), &uri, &read_only).await;
        assert_eq!(status, StatusCode::FORBIDDEN, "{method} {uri}");
    }

    let (status, body) = get(&h.router, &format!("/memories/{memory}"), &h.token).await;
    assert_eq!(status, StatusCode::OK, "memory gone after refusals: {body:?}");
    assert_eq!(body["content"], "owner memory the read-only key must not touch");
    let (status, _) = get(&h.router, &format!("/contexts/{context}"), &h.token).await;
    assert_eq!(status, StatusCode::OK, "context gone after refusals");
    let contexts: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM contexts")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    let sessions: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM sessions WHERE ended_at IS NULL")
        .fetch_one(&h.pool)
        .await
        .unwrap();
    assert_eq!((contexts, sessions), (1, 1), "a refused write left a row behind");
}

/// The other half: the same read-only credential still does the two
/// things the MCP server's `cortex_search` and `cortex_get` need.
#[sqlx::test(migrations = "./migrations")]
async fn a_read_only_credential_can_still_search_and_get(pool: PgPool) {
    let ollama = MockServer::start().await;
    mount_embed_ok(&ollama).await;
    let h = setup(pool, ollama.uri()).await;
    let read_only = h.token_for(None, &["private"]);

    let id = create_as(&h, &h.token, "greenhouse read only probe").await;

    let (status, _) = get(&h.router, &format!("/memories/{id}"), &read_only).await;
    assert_eq!(status, StatusCode::OK);
    let found = search_as(&h, &read_only, "greenhouse", "fulltext").await;
    assert!(found.contains(&id), "read-only search missed the memory");
}
