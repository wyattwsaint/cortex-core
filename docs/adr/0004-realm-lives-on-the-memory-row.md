# 4. Realm lives on the Memory row

Date: 2026-08-27

## Status

Accepted

## Context

Cortex is single-tenant by construction: no table carries an owner, tenant or
user column, and every credential is full read+write over the whole corpus. That
stops being acceptable the moment a teammate at work (the `aa` Realm) needs
Cortex, because the corpus interleaves work notes with personal ones, and nothing
on a row says which readers it is for.

The fix is a **Realm** — a Memory's disclosure scope, answering "who may see
this" and never "what is this about". The question this decision settles is
where that value lives.

Three placements were available:

1. **A column on the `memories` row**, stamped at creation.
2. **Inherited through the existing context association**, so a Memory's Realm
   is whatever its Context's Realm is.
3. **Derived at read time** from tags and source, so no storage changes at all.

## Decision

Realm is a nullable **`realm TEXT` column on the `memories` row**, stamped from
the creating caller's write Realm.

It is `TEXT` rather than a Postgres enum, and a validated Rust newtype rather
than a Rust enum, because onboarding a future collaborator on a different
venture must be an added *value*, not a shipped migration. Validation lives in
`Realm::parse` at the boundary where an untyped string arrives.

The API client record gains a `write_realm` and a `read_realms` set; both travel
in the issued JWT. Realm reaches the insert as an explicit repository argument
and is deliberately not a field on `CreateMemory`, so there is no path by which
a request body could set or widen it.

Superseding a Memory **inherits the original's Realm** rather than restamping it
from the superseding caller. A Memory's disclosure scope is a property of the
knowledge, not of whoever last edited it; restamping would let an `aa`
credential pull a `private` Memory into the company corpus by rewriting it.

## Rejected alternatives

**Inheritance through the context association.** The `context_id` column is
nullable and almost no writer populates it. Inheriting would leave the
overwhelming majority of rows with no Realm at all, which is the same as having
no boundary — and it makes a Memory's disclosure scope depend on a grouping
field that was never intended to carry security meaning.

**Read-time derivation from tags and source.** Cheapest to ship and the worst to
live with: the boundary would drift silently every time a tagging convention
changed, and a rule edit would retroactively reclassify thousands of existing
memories with no migration, no review, and no record. A disclosure boundary must
be a stored fact about a row, not a query the rules of which can move underneath
it.

**A Postgres enum.** Stronger typing, but `ALTER TYPE ... ADD VALUE` makes a
third Realm a deploy rather than an `INSERT`, which is exactly the cost this
design set out to avoid.

## Consequences

- Every write path must have a Realm to stamp, which is why the value is
  extracted alongside the caller rather than looked up separately.
- Existing rows carry `NULL`, which is *unclassified*, not `private`. Resolving
  that is the backfill ticket's job; until then nothing filters on Realm and
  nothing is denied.
- The column is indexed ahead of the read paths that will use it, so enforcement
  does not also have to be an index migration.
- Rows can disagree with the Context they belong to. That is accepted: the row
  is the authority.
