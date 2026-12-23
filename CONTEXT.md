# Cortex — Context Glossary

Canonical domain language for the Cortex memory system. This file is a glossary
only — no implementation details, no specs, no decisions (those live in `docs/adr/`).

## Terms

### Memory
A single stored unit of knowledge — a fact, decision, preference, procedure, etc.
The atomic thing Cortex stores, searches, and recalls.

### Superseded (memory)
A memory that has been replaced by a newer version of the same knowledge. The newer
memory is its replacement; the superseded one is no longer surfaced in recall.
**"Stale" is not a Cortex term** — what a user calls a "stale memory" is a superseded
memory that was never cleaned up.

### Active / Inactive (memory)
An *active* memory is eligible to be searched and recalled. An *inactive* memory is
retained but hidden from normal recall (e.g. after being superseded or removed).

### Fork (anti-pattern)
When updating canonical knowledge creates a *second active* memory instead of replacing
the first, leaving two competing copies of the same thing. The condition this work
exists to prevent and to clean up.

### Store seam
The single door through which a kind of data is read and written. Memory has one, and
every path is behind it: writes, single fetches, listing, history, search, and the
memories a source carries. Its point is that a rule which must hold for every one of
them — the [Realm](#realm) predicate — is written once at the seam rather than at each
call site, so a query that has not gone through the seam is a query that has not
confronted the rule. Memory's seam cannot be constructed without the caller's read
Realms, which is what makes forgetting to apply them a compile error rather than a
review miss.

## Disclosure

### Realm
The disclosure scope of a Memory: **who may see it**, never what it is about. An
enumerable value, not a boolean — `aa` (the work Realm, which work teammates
may see) and `private` today, with a third realm expected to be an added
value rather than a schema change. A business Memory unrelated to work is
still `private`, because Realm answers a question about audience and not about
subject matter.

### Unclassified (memory)
A Memory carrying no Realm at all. Distinct from `private`: `private` is a
decision about audience, unclassified is the absence of one. Every Memory written
before Realm existed is unclassified until the backfill assigns it a Realm. On a read
an unclassified Memory *reads as* `private`, so the absence of a decision never widens
an audience; the distinction survives on the row, where the backfill can still see it.

### Promoted / Demoted (Realm)
Moving a Memory between Realms after the fact. *Promoted* widens its audience —
in practice unclassified or `private` to `aa`; *demoted* narrows it. The term
belongs to the backfill and to individual corrections made in daily use, and is
deliberately not [Stamped](#stamped-realm), which happens once, at creation.

### Write Realm / Read Realms (credential)
A credential is issued **for** a Realm. Its *write Realm* is the single Realm
stamped onto memories it creates; its *read Realms* are the set it may see. Both
are derived from the credential and can never be widened by anything the caller
sends. A credential carrying no read Realms is refused rather than defaulted — an
undecided audience is not the same as a decision to show everything, or nothing.

### Stamped (Realm)
A Memory's Realm is *stamped* from the creating caller's write Realm at creation
and is not thereafter a function of who edits it. Superseding a Memory inherits
the original's Realm rather than restamping it.

### Operator
A person who may act on the host that runs Cortex — as the service-owning shell
user, with sudo, or with the container runtime. Operator is about the *box*;
[Realm](#realm) is about a *Memory*. Being an Operator confers no Realm and holding
a Realm confers no Operator access; the two are granted and revoked separately.
An Operator can read every Memory regardless of Realm, so today there is exactly
one Operator. A teammate with an ordinary shell account on the host is not one.
_Avoid_: admin, root, ssh user

### Sequestered (memory)
A Memory that is still reachable by [explicit search](#explicit-search) but is never
surfaced by [unprompted recall](#unprompted-recall). It answers a different question
from Realm: Realm protects the owner from other people, Sequestering protects the owner
from their own context window. Sequestering is deliberately weaker than Realm — anyone
who can write can sequester a Memory and unsequester it again — and a wrongly
Sequestered Memory loses nothing but the unprompted push.

### Reserved tag
A tag Cortex itself reads, living in the same list as the ones a caller writes.
`embed:pending` and the enrichment state tags carry bookkeeping; `sequestered` marks a
Memory [Sequestered](#sequestered-memory). Reserved does not mean protected — a caller
can write and remove any of them.

## Retrieval

### Authored / Swept (memory)
How a Memory came to exist. An *authored* Memory was written deliberately — by the
owner, or by an agent acting for them. A *swept* Memory was brought in by a poller:
mail, calendar and messages, which arrive continuously and in bulk and are the corpus's
highest-frequency writers. The distinction is about provenance and not about content or
Memory type — nearly everything in the corpus is a fact, including every swept email, so
type separates almost nothing and provenance separates a great deal. Authored is the
selector for [unprompted recall](#unprompted-recall); swept memories remain fully
reachable by [explicit search](#explicit-search), losing only the unprompted push.

### Unprompted recall
Memories Cortex pushes at a reader who asked for nothing — offered rather than
requested. The rule for this channel: [authored](#authored--swept-memory) memories only,
filtered to the reader's [Read Realms](#write-realm--read-realms-credential), never
[Sequestered](#sequestered-memory). A push channel that has not yet adopted the rule
is a gap in it, not an exception to it.

### Explicit search
A retrieval a caller actually asked for: a query, or a listing narrowed by a filter the
caller chose. Sequestered memories are returned in full, because asking is what
separates this from [unprompted recall](#unprompted-recall).

### Arm
One of the two independent ways a query is matched: the **vector arm** (cosine distance
over embeddings) and the **fulltext arm** (Postgres `ts_rank` over a tsvector). Each arm
produces its own ranking. A retrieval mode either isolates one arm or fuses both.

### Retrieval mode
How a search query is matched against memories. Three modes: **vector** (semantic
similarity over embeddings), **fulltext** (lexical match over a Postgres tsvector), and
**hybrid** (both arms, fused). Selected by the search API's `mode` parameter; `hybrid`
is the default.

### Hybrid retrieval (RRF)
The default retrieval mode: run the vector arm and the fulltext arm, then combine their
two rankings with **Reciprocal Rank Fusion** — each result scored `1/(k + rank)` within
each arm, weighted per arm (vector 0.7, fulltext 0.3 by default), and summed. Neither arm alone; the fused ranking is what Cortex serves.

## Publishing

### Ship-set
The explicit allowlist of paths that may leave the private repository for the public
`cortex-core`: the system's code, its eval harness and leak scan, this glossary, and
the decisions that describe the system rather than the live host. Anything not on it
is excluded by default, so a new file stays private until someone chooses to ship it.

### Snapshot
One `cortex-core` tree cut from a single private commit: the [Ship-set](#ship-set)
plus `cortex-core`'s own files, with no shared history. A snapshot that fails the leak
scan is never published. Refreshing `cortex-core` means cutting a new snapshot, never
editing it in place. Not to be confused with a Memory's provenance (Authored / Swept):
the commit a snapshot was cut from is its *source commit*.
