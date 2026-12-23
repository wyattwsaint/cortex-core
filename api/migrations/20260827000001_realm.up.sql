-- Realm: the disclosure scope of a Memory — who may see it, never what it is
-- about. See docs/adr/0004-realm-lives-on-the-memory-row.md.
--
-- Expand half of an expand-contract sequence (issue #25). Everything here is
-- additive and non-enforcing: no existing row is rewritten, no existing client
-- is denied. Backfill and enforcement are separate, later tickets.

-- TEXT rather than an enum, deliberately. A future collaborator on a different
-- venture must be onboardable by adding a value, not by shipping a migration.
ALTER TABLE memories
    ADD COLUMN realm TEXT;

-- No DEFAULT and no backfill: existing rows keep a NULL realm, which reads as
-- unclassified today and will be resolved by the backfill ticket.
CREATE INDEX idx_memories_realm ON memories(realm);

-- The API client record is the de-facto user record. It gains the one realm it
-- writes into and the set of realms it may read.
ALTER TABLE api_clients
    ADD COLUMN write_realm TEXT,
    ADD COLUMN read_realms TEXT[] NOT NULL DEFAULT '{}';
