# Design notes

Why Cortex is built the way it is. The [README](README.md) covers what it does
and how to run it, [CONTEXT.md](CONTEXT.md) defines the terms, and
[docs/adr/](docs/adr/) holds the individual decisions.

## The problem

An AI client forgets everything when its session ends. Cortex keeps what is
worth keeping, in one store that every client can reach. Three constraints
shaped it:

- **It runs on one box, with no GPU.** The database, the API and the embedding
  model share a CPU.
- **Writes come from agents in the middle of other work.** A slow store call
  holds up whatever the agent was doing.
- **The store mixes audiences.** Notes that work colleagues may read sit next
  to notes they may not.

## One database

Vectors, full text, tags and lineage all live on one Postgres row, with an HNSW
index for the vectors and a GIN index for the text. A separate vector store
would scale further, but it would be a second copy to keep in step. Here a
delete, a tag filter or an access rule applies to both kinds of search because
both read the same row.

## Writes do not wait for the model

A store call inserts the row and returns. A background task then asks the model
for the embedding. Until it arrives the Memory carries an `embed:pending` tag;
full-text search and fetch by id already find it, vector search does not yet.
One `UPDATE` sets the vector and removes the tag, so the two cannot disagree.

If the embedding fails, the tag stays and
`POST /api/v1/memories/{id}/reembed` retries it. This snapshot has no worker
that does so automatically.

## Two arms, fused by rank

Vector search handles paraphrase. Full-text search handles exact words. Their
scores are not comparable, so hybrid search uses Reciprocal Rank Fusion, which
looks only at each result's position in the two lists.

Reranking then makes three small adjustments:

- **Confidence** scales the score between half and full.
- **Recency** adds a small, decaying bonus. Facts, decisions and procedures get
  none: an old decision is not a worse one.
- **Near-duplicates** above 0.985 cosine similarity are dropped. The threshold
  is that strict because different notes on one topic can already score above
  0.94.

## What the evaluation says

The eval harness compares the modes with reranking off, so it measures
retrieval alone. On its 30 queries, hybrid and vector search return identical
results: recall@10 is 1.000 for both, against 0.350 for full text alone.

So this eval supports vector search over full-text search. It does **not** show
that fusion helps. Hybrid is still the default because exact, rare tokens such
as error codes and version strings are where embeddings tend to be weak, and
the corpus has no such cases yet. That is a reason to expect a benefit, not a
measurement of one. The reranking constants have not been evaluated either.

## Access control in one place

Every Memory has a **Realm**, which says who may see it. The rule is easy to
state and easy to forget in one query out of twenty, so the code is arranged to
make forgetting hard:

- **The caller cannot choose.** Realms come from the credential. No request
  field sets or widens them.
- **There is one door.** The SQL for Memories lives in a private module, reached
  through `MemoryStore`. Building a `MemoryStore` requires the caller's read
  Realms, so a handler elsewhere that skips the step does not compile.
- **The search filter is written once.** Both arms share it. If only one arm
  applied the rule, fusion would bring the hidden rows back in through the
  other.
- **Missing means private.** A Memory with no Realm reads as `private`. A
  credential with no read Realms is refused.

Realm is a column on the row. Deriving it from tags would have been cheaper, but
then editing a tag rule could silently change who can read old notes.
[ADR 0004](docs/adr/0004-realm-lives-on-the-memory-row.md) has the alternatives.

## Being asked, and volunteering

Search answers a question. **Unprompted recall** puts Memories into a session
that asked for nothing, so its rules are stricter:

- It returns only Memories written on purpose, never ones collected in bulk. The
  accepted sources are an explicit list, so a new importer stays out until
  someone adds it.
- It never returns a **Sequestered** Memory. Content that looks like a
  credential is sequestered automatically when stored. Search still finds it, so
  a wrong guess costs little.

It is a separate query, not an option on the list endpoint. The only parameter
is a limit, so no caller can switch a rule off.

## Forgetting is manual

Editing a note by storing it again leaves two active copies that disagree.
`cortex_supersede` replaces a Memory and links the old version to the new one.
`cortex_delete` retires one. Nothing expires by itself, because age is a poor
sign that a decision no longer holds. See
[ADR 0001](docs/adr/0001-memory-removal-is-manual.md).

## Known limits

- **Search depends on the model.** If embedding the query fails, hybrid search
  returns an error. It does not fall back to full text.
- **Long Memories are embedded by their opening.** Only the first 4,000
  characters reach the model. Full-text search covers the rest.
- **Supersede is two statements, not one transaction.** A crash between them
  leaves both versions active.
- **Realm is enforced by the API, not the database.** Anyone with direct
  database access can read everything.
- **The eval corpus is small and synthetic.** It has 120 Memories, and vector
  search already finds everything in it.

## What I would do next

1. Add rare-token queries to the eval, to find out whether fusion earns its
   place.
2. Evaluate the reranking step, or remove what does not help.
3. Fall back to full-text search when the model is unavailable.
4. Make supersede a single transaction.
