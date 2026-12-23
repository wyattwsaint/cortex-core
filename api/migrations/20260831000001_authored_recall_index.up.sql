-- Unprompted recall reads the newest *authored* memories (issue #30): an
-- equality set over `source`, ordered by `created_at DESC`, stopping at a
-- small LIMIT.
--
-- Without this the planner has `idx_memories_created` (created_at DESC) and
-- `idx_memories_source` (source) and can use only one of them: it either walks
-- the whole corpus newest-first discarding swept rows — of which there are far
-- more than authored ones, so it walks a long way before it finds twenty — or
-- it collects every authored row and sorts them. Neither is worse than the
-- unfiltered read it replaces, but neither is as good as it should be either.
--
-- With `(source, created_at DESC)` each allowed source is its own already
-- ordered range, and Postgres merges those ranges newest-first and stops at the
-- LIMIT. The partial predicate keeps soft-deleted rows out of the index
-- entirely; every read this index serves carries `is_active = true`.
--
-- Deliberately keyed on `source` rather than on the allowlist itself. A partial
-- index whose predicate spelled the authored values out would have to be
-- migrated every time that list changes, and the list lives in
-- `api/src/authored.rs` where it can be reasoned about.
CREATE INDEX idx_memories_authored_recall
    ON memories (source, created_at DESC)
    WHERE is_active;
