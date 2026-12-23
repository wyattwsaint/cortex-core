-- Phase 2: Memory relationships — typed graph edges
CREATE TYPE relationship_type AS ENUM (
    'caused_by', 'led_to', 'contradicts', 'supersedes',
    'relates_to', 'evolved_from', 'supports', 'depends_on', 'part_of'
);

CREATE TABLE memory_relationships (
    id UUID PRIMARY KEY DEFAULT uuid_generate_v4(),
    source_memory_id UUID NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    target_memory_id UUID NOT NULL REFERENCES memories(id) ON DELETE CASCADE,
    relationship relationship_type NOT NULL,
    weight DOUBLE PRECISION NOT NULL DEFAULT 1.0,
    metadata JSONB,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),

    -- Prevent duplicate edges of the same type
    UNIQUE (source_memory_id, target_memory_id, relationship)
);

CREATE INDEX idx_relationships_source ON memory_relationships(source_memory_id);
CREATE INDEX idx_relationships_target ON memory_relationships(target_memory_id);
CREATE INDEX idx_relationships_type ON memory_relationships(relationship);
