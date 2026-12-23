# cortex-core

[![CI](https://github.com/wyattwsaint/cortex-core/actions/workflows/ci.yml/badge.svg)](https://github.com/wyattwsaint/cortex-core/actions/workflows/ci.yml)

Cortex is a self-hosted memory system for AI clients. It runs on a single box:
one Postgres database (with pgvector) and one Rust API. It holds **Memories**:
facts, decisions, preferences, procedures. An MCP client such as Claude Code
can store them and search them later, so what one session learned is there for
the next.

![Two Claude Code sessions. The first saves a decision to Cortex. The second, with no shared history, is asked a related question and answers from that decision.](demo.gif)

*Two real sessions against a local stack with made-up data. Long pauses are shortened.*

This repository is a code-only snapshot. `PROVENANCE` names its source
commit. [CONTEXT.md](CONTEXT.md) is the domain glossary; the terms below are
used as it defines them. [DESIGN.md](DESIGN.md) explains why it is built this way,
and [docs/adr/](docs/adr/) holds the individual decisions.

## What is here

| Path | What it is |
|------|-----------|
| `api/` | The API: Rust, Axum, sqlx. Migrations run on start. |
| `mcp/` | The MCP server: Python, wraps the API as tools (`cortex_store`, `cortex_search`, `cortex_supersede`, …). |
| `evals/` | The retrieval eval harness: a synthetic corpus, gold queries, and a runner. |
| `leakscan/` | The leak scan (private-infra, PII and secret checks) every snapshot must pass. |
| `docker/` | Compose for the database and the API. |

## How retrieval works

A search (`POST /api/v1/search`) matches the query with two independent
**arms**:

- **Vector arm**: the query is embedded (Ollama, `nomic-embed-text`, 768
  dimensions) and Memories are ranked by pgvector cosine distance.
- **Fulltext arm**: Memories are ranked by Postgres `ts_rank` of their
  tsvector against `websearch_to_tsquery` of the query.

The `mode` parameter picks `vector` or `fulltext` (one arm alone) or `hybrid`,
the default. Hybrid fuses the two rankings with **Reciprocal Rank Fusion
(RRF)**: a Memory scores `1 / (k + rank)` in each arm it appears in, and the
scores are summed. Both are weighted: vector 0.7 and fulltext 0.3 by default
(`semantic_weight`), with `k = 60` (`rrf_k`). A Memory found by only one arm
still scores, because the two lists are joined with a full outer join. RRF uses
ranks, not raw scores, so a cosine distance and a `ts_rank` never have to be
put on the same scale.

By default the fused list is then reranked: a confidence factor, a small
recency bonus by Memory type, and removal of near-duplicates.
`"rerank": false` turns that off and returns the raw retrieval order. The eval
uses it.

### The Realm, behind the Store seam

Every Memory carries a **Realm**: who may see it, never what it is about.
Credentials are issued for Realms. An API client has at most one write Realm,
stamped onto every Memory it creates (without one it is read-only), and a
set of read Realms it may see. Both live
on the client record and travel inside its token. Nothing in a request can
widen them. A credential with no read Realms is refused at the auth layer,
not defaulted.

All Memory reads and writes go through one **Store seam** (`MemoryStore` in
`api/src/memories/store.rs`). The seam cannot be constructed without the
caller's read Realms, so a query that skipped the Realm check would not
compile. The Realm predicate is written once, in the filter that both arms
share. If it reached only one arm, the fused join would let through the rows
the Realm exists to hide. A Memory with no Realm reads as `private`, so a
missing decision never widens who can see it. See
[ADR 0004](docs/adr/0004-realm-lives-on-the-memory-row.md).

## Run it locally

You need Docker with Compose, and [Ollama](https://ollama.com) on the host
with the embedding model:

```bash
ollama pull nomic-embed-text
```

The API reaches Ollama at `host.docker.internal:11434`. On Linux, Ollama has to
listen on an address containers can reach (`OLLAMA_HOST=0.0.0.0`).

**1. Configure and start.** Copy the env file and set every value in it. The
compose file refuses to start without `DB_PASSWORD` and `JWT_SECRET`.

```bash
cd docker
cp .env.example .env        # then edit .env: a DB password and a long random JWT secret
docker compose up -d --build
curl http://localhost:3000/api/v1/health
# {"status":"ok","uptime_seconds":…,"version":"0.1.0"}
```

The database is published on `127.0.0.1:5432` only. The API listens on
port 3000.

**2. Register an API client.** A client is a row in `api_clients`: an argon2
hash of its key, plus its Realms. This makes one that writes to and reads the
`private` Realm:

```bash
pip install argon2-cffi
API_KEY=$(python -c "import secrets; print(secrets.token_urlsafe(36))")
KEY_HASH=$(printf '%s' "$API_KEY" | python -c "import sys, argon2; print(argon2.PasswordHasher().hash(sys.stdin.read()))")
docker compose exec -T cortex-db psql -U cortex -d cortex -v ON_ERROR_STOP=1 -v key_hash="$KEY_HASH" <<'SQL'
INSERT INTO api_clients (name, key_hash, write_realm, read_realms)
VALUES ('local', :'key_hash', 'private', '{private}');
SQL
echo "$API_KEY"   # shown once; only the hash is stored
```

The client trades its key for a JWT at `POST /api/v1/auth/token`. The MCP
server and the eval runner both do this for you.

**3. Connect an MCP client.** From the repository root, point the MCP server
at the API. Its `CORTEX_API_URL` includes the `/api/v1` prefix:

```bash
cd ..
pip install -r mcp/requirements.txt
CORTEX_API_URL=http://localhost:3000/api/v1 CORTEX_API_KEY="$API_KEY" python mcp/cortex_server.py
```

Register that command as a stdio MCP server in your client.

## Evaluation

`evals/` measures retrieval quality for each retrieval mode. It uses 120 synthetic
Memories and 30 gold queries (10 lexical, 10 semantic, 10 mixed). It seeds the
corpus into a running API, waits for the embeddings, then runs every query in
each mode with `rerank=false` and `limit=10`. Run it from the repository root
against the stack above. The runner adds `/api/v1` itself, so its
`CORTEX_API_URL` is the bare base URL:

```bash
cd evals
CORTEX_API_URL=http://localhost:3000 CORTEX_API_KEY="$API_KEY" python run_eval.py --out results.json
```

Warm the embedding model first, for example with
`curl http://localhost:11434/api/embed -d '{"model":"nomic-embed-text","input":"warm"}'`. The runner seeds all 120 Memories at once, and while the model is
still loading those embeds can time out. A Memory whose embed failed keeps its
`embed:pending` tag until `POST /api/v1/memories/{id}/reembed` is called.

Results of a clean run against this stack (mean over 30 queries; the runner's
`--out` file holds the per-query detail):

| mode | MRR | recall@1 | recall@3 | recall@5 | recall@10 |
|------|-----|----------|----------|----------|-----------|
| hybrid   | 0.983 | 0.817 | 0.917 | 0.950 | 1.000 |
| vector   | 0.983 | 0.817 | 0.917 | 0.950 | 1.000 |
| fulltext | 0.367 | 0.350 | 0.350 | 0.350 | 0.350 |

On this corpus the vector arm does the work. The fulltext arm is perfect on
lexical queries but returns nothing for most paraphrases. Hybrid matches
vector exactly here, because fusion cannot improve a top ten the vector arm
already fills correctly. [evals/README.md](evals/README.md) breaks the results
down by query kind and says what a corpus that separates hybrid from vector
would need.

The metric unit tests need no API: `python -m pytest evals -q`.

## Licence and security

MIT: see [LICENSE](LICENSE). To report a security issue, see
[SECURITY.md](SECURITY.md).
