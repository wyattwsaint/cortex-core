# 1. Memory removal is manual (supersede + delete), not automatic staleness

Date: 2026-05-29

## Status

Accepted

## Context

Memories become obsolete over time. The most common case is a **fork**: editing
canonical knowledge through the MCP `cortex_store` tool always INSERTs a new row, so
an edit produces a *second active copy* instead of replacing the first. Live example:
the `procedure:work-session` note existed twice (`f2b15ae7` + `749eb3bc`). Tracked as
WART `aa4c448d`. The MCP surface that Claude actually uses exposed no way to remove or
replace a memory by id.

The system already had most of the machinery, just not reachable from MCP:

- The schema carries `is_active` (soft-delete flag) and an indexed `expires_at`
  column — but nothing ever populates or prunes `expires_at`.
- The API already has `POST /memories/{id}/supersede`, which versions a memory,
  deactivates the original (`is_active=false`), and records `superseded_by` lineage
  (read back by `get_history`).
- The API already has `DELETE /memories/{id}` (soft-delete).
- The MCP server exposed only `store`/`get`/`search`/`recent`/`ingest`/`contexts` —
  no delete, no supersede, no update.

Three directions were considered:

1. **Manual removal** — expose delete + supersede via MCP; a human decides what is
   obsolete.
2. **Automatic staleness** — a worker prunes by `expires_at` / age / confidence decay.
3. **Upsert** — give `cortex_store` an update-by-id/tag mode so edits replace in place.

## Decision

Memory removal is **manual**. Two thin MCP wrappers are added over the existing API
endpoints — no API changes:

- `cortex_delete(memory_id)` → soft-delete (`is_active=false`), echoing the retired
  memory's content/tags/id. For cleaning up existing forks.
- `cortex_supersede(memory_id, content, …)` → the existing supersede endpoint. For
  replacing canonical docs with a tracked new version, which prevents future forks.

We explicitly **do not** build automatic staleness (option 2) now, and we **reject**
`store`-upsert (option 3) in favour of reusing `supersede`, which already does
versioning + lineage correctly and refuses to act on an inactive memory.

Manual delete is plain soft-delete with **no lineage link**, because the fork case is
two independently-created memories (not a supersede chain), and `superseded_by` is only
consumed by `get_history` for supersede-created versions.

Both tools accept **full UUIDs only** (partials rejected) because the operations are
destructive.

## Consequences

- `expires_at` stays **dormant** — present and indexed in the schema but neither
  populated nor pruned. A future reader must not assume TTL is wired up; it is not.
- Two removal-ish tools coexist *by design*: `delete` retires, `supersede` replaces.
- **No undo.** Soft-delete has no restore endpoint, so a mistaken delete is recoverable
  only via direct DB access. Mitigated — not eliminated — by full-UUID-only ids, a
  content echo on delete, and a confirm-before-delete convention in the tool
  description.
- Automatic staleness (expiry / decay) remains an **open, separately-scoped** future
  feature that can layer on top of these tools without reworking them.
