# 2. Public `cortex-core` is a fresh-history snapshot, not a history scrub or a rename

Date: 2026-07-10

## Status

Accepted (amended 2026-10-29)

## Context

Cortex is worth publishing as a portfolio artifact — the *system* is the asset:
Rust/Axum + pgvector, hybrid RRF retrieval, an MCP server. The *data* is not: this
repo mixes the publishable core (`api/`, `mcp/`, `docker/`, `docs/`) with personal
ingestion pipelines, and — the blocker — its git history was never written to be
public.

Guiding principle: **publish the system, never the memories.**

Three ways to get a clean public repo were considered:

1. **History scrub** — flip this repo public after purging private data with
   BFG / `git filter-repo`.
2. **Rename + reclaim** — rename this private repo `cortex` → `cortex-private`, then
   create a new public repo under the freed `cortex` name.
3. **Fresh-history snapshot** — create a brand-new public repo, `git init` from zero,
   copy only the ship-set into it.

## Decision

Publish as a **new public repo `cortex-core`, created by fresh `git init` (zero
history)**, copying only the ship-set (`api/`, `mcp/`, `docker/` minus the personal
service blocks, `docs/`, `CONTEXT.md`) plus freshly-authored `README`, `LICENSE`,
`.gitignore`, `evals/`, and CI. The private `cortex` repo is **untouched** and keeps
running and deploying the live system.

> **Amendment (2026-10-29):** the ship-set above was a first sketch; the one the
> snapshot script copies is narrower. It ships ADRs 0001, 0002 and 0004 only, not all
> of `docs/` (the operator runbooks and the ADRs about the live host stay private).
> `docker/` ships as the core compose file, the core env example and `docker/postgres/`
> (the files that compose file mounts), without the personal services. It adds
> `leakscan/` and the root `pytest.ini`, which the eval harness's tests import through,
> and a security policy. `cortex-core`'s CI is its own workflow on GitHub-hosted runners,
> authored separately, not this repo's. This narrows what ships; the Decision is
> unaffected, so this is an amendment, not a supersession.

> **Amendment (2026-12-23):** the Context was shortened before the first publish. The
> Decision is unchanged.

We **reject the history scrub** (option 1): one missed blob is permanent the moment GitHub caches it. A scrub trades a certain-safe approach
for a probabilistic one on an irreversible outcome.

We **reject rename + reclaim** (option 2): two repos both named around `cortex` (public
`cortex` + private `cortex-private`) is a cross-push footgun — a stray `git push` could
send data to the public repo — and renaming churns the `origin` of the two live clones
(laptop + Pi) that run and deploy the system. The **name difference is deliberate
safety**: `cortex` = private/live/data-bearing, `cortex-core` = public/code-only makes
it visually obvious which repo you are pushing to.

New work (the retrieval eval harness, the search `mode` parameter, CI) is authored in
the **private repo first**, then `cortex-core` is produced as a **snapshot** of the
ship-set. One source of truth; the live system gains the improvements too.

## Consequences

- `cortex-core` carries **no git history**, so there is no history-based leak surface —
  the entire reason for the fresh init. It is not a fork and has no shared ancestry with
  `cortex`.
- The two repos must be **kept in sync manually**. Mitigated by authoring in private
  first and treating `cortex-core` as a periodic snapshot, not an independent codebase.
  Public issues/PRs do not flow back automatically — acceptable for a portfolio piece.
- The **name asymmetry is a feature, not an inconsistency.** A future reader must not
  "tidy up" by renaming either repo to match the other; the difference is the guard.
- Publishing is gated on a **credible minimum**: clean extraction, sanitized README (no
  infra — no Tailscale/LAN IPs, Pi hostname, or personal email), LICENSE, the eval
  harness, and CI. Demo GIF and design-writeup polish are fast-follow, not blockers.
