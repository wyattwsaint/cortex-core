-- Cortex initial schema
-- Extensions
CREATE EXTENSION IF NOT EXISTS "uuid-ossp";
CREATE EXTENSION IF NOT EXISTS "vector";
CREATE EXTENSION IF NOT EXISTS "pg_trgm";

-- Custom enum types
CREATE TYPE memory_type AS ENUM (
    'decision', 'preference', 'fact', 'observation',
    'pattern', 'thought', 'procedure', 'correction'
);

CREATE TYPE source_type AS ENUM (
    'transcript', 'article', 'document', 'conversation'
);

-- API Clients (for auth)
CREATE TABLE api_clients (
    id UUID PRIMARY KEY DEFAULT uuid_generate_v4(),
    name VARCHAR(255) NOT NULL UNIQUE,
    key_hash TEXT NOT NULL,
    scopes JSONB NOT NULL DEFAULT '["read", "write"]'::jsonb,
    is_active BOOLEAN NOT NULL DEFAULT true,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- Contexts (hierarchical project/topic groupings)
CREATE TABLE contexts (
    id UUID PRIMARY KEY DEFAULT uuid_generate_v4(),
    name VARCHAR(255) NOT NULL,
    description TEXT,
    parent_id UUID REFERENCES contexts(id) ON DELETE SET NULL,
    metadata JSONB,
    is_active BOOLEAN NOT NULL DEFAULT true,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_contexts_parent ON contexts(parent_id);
CREATE INDEX idx_contexts_name ON contexts(name);

-- Sessions
CREATE TABLE sessions (
    id UUID PRIMARY KEY DEFAULT uuid_generate_v4(),
    platform VARCHAR(100) NOT NULL,
    context_id UUID REFERENCES contexts(id) ON DELETE SET NULL,
    metadata JSONB,
    started_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    ended_at TIMESTAMPTZ,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_sessions_platform ON sessions(platform);
CREATE INDEX idx_sessions_started ON sessions(started_at DESC);

-- Sources (original source material)
CREATE TABLE sources (
    id UUID PRIMARY KEY DEFAULT uuid_generate_v4(),
    content TEXT NOT NULL,
    type source_type NOT NULL,
    origin VARCHAR(255),
    media_url TEXT,
    duration_seconds INTEGER,
    metadata JSONB,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

CREATE INDEX idx_sources_type ON sources(type);
CREATE INDEX idx_sources_origin ON sources(origin);
CREATE INDEX idx_sources_created ON sources(created_at DESC);

-- Memories (core table)
CREATE TABLE memories (
    id UUID PRIMARY KEY DEFAULT uuid_generate_v4(),
    content TEXT NOT NULL,
    type memory_type NOT NULL DEFAULT 'thought',
    tags TEXT[] NOT NULL DEFAULT '{}',
    confidence DOUBLE PRECISION NOT NULL DEFAULT 0.8,
    source VARCHAR(255),
    source_id UUID REFERENCES sources(id) ON DELETE SET NULL,
    context_id UUID REFERENCES contexts(id) ON DELETE SET NULL,
    session_id UUID REFERENCES sessions(id) ON DELETE SET NULL,
    metadata JSONB,
    embedding vector(768),
    search_vector tsvector,
    superseded_by UUID REFERENCES memories(id) ON DELETE SET NULL,
    version INTEGER NOT NULL DEFAULT 1,
    is_active BOOLEAN NOT NULL DEFAULT true,
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    observed_at TIMESTAMPTZ,
    expires_at TIMESTAMPTZ,
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW()
);

-- HNSW index for vector similarity search
CREATE INDEX idx_memories_embedding ON memories
    USING hnsw (embedding vector_cosine_ops)
    WITH (m = 16, ef_construction = 64);

-- GIN index for full-text search
CREATE INDEX idx_memories_search_vector ON memories USING GIN (search_vector);

-- GIN index for tags array
CREATE INDEX idx_memories_tags ON memories USING GIN (tags);

-- GIN index for metadata JSONB
CREATE INDEX idx_memories_metadata ON memories USING GIN (metadata jsonb_path_ops);

-- Trigram index for fuzzy matching on content
CREATE INDEX idx_memories_content_trgm ON memories USING GIN (content gin_trgm_ops);

-- Standard indexes
CREATE INDEX idx_memories_type ON memories(type);
CREATE INDEX idx_memories_source ON memories(source);
CREATE INDEX idx_memories_source_id ON memories(source_id);
CREATE INDEX idx_memories_context_id ON memories(context_id);
CREATE INDEX idx_memories_session_id ON memories(session_id);
CREATE INDEX idx_memories_is_active ON memories(is_active);
CREATE INDEX idx_memories_created ON memories(created_at DESC);
CREATE INDEX idx_memories_superseded ON memories(superseded_by);
CREATE INDEX idx_memories_expires ON memories(expires_at) WHERE expires_at IS NOT NULL;

-- Auto-update search_vector on INSERT/UPDATE
CREATE OR REPLACE FUNCTION memories_search_vector_trigger() RETURNS trigger AS $$
BEGIN
    NEW.search_vector := to_tsvector('english', COALESCE(NEW.content, ''));
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER trg_memories_search_vector
    BEFORE INSERT OR UPDATE OF content ON memories
    FOR EACH ROW
    EXECUTE FUNCTION memories_search_vector_trigger();
