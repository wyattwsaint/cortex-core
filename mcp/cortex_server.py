"""Cortex MCP Server — Claude Code integration for storing and retrieving memories."""

import os
import uuid
from typing import Any

import httpx
from mcp.server.fastmcp import FastMCP

mcp = FastMCP("cortex")

API_URL = os.environ.get("CORTEX_API_URL", "http://localhost:3000/api/v1")
API_KEY = os.environ.get("CORTEX_API_KEY", "")

_token: str | None = None
_client: httpx.AsyncClient | None = None


async def _get_client() -> httpx.AsyncClient:
    global _client
    if _client is None:
        _client = httpx.AsyncClient(timeout=60.0)
    return _client


async def _get_token() -> str:
    global _token
    if _token is None:
        client = await _get_client()
        resp = await client.post(
            f"{API_URL}/auth/token",
            json={"api_key": API_KEY},
        )
        resp.raise_for_status()
        _token = resp.json()["token"]
    return _token


async def _headers() -> dict[str, str]:
    token = await _get_token()
    return {"Authorization": f"Bearer {token}", "Content-Type": "application/json"}


async def _request(
    method: str, path: str, body: dict[str, Any] | None = None, params: dict[str, Any] | None = None
) -> Any:
    global _token
    client = await _get_client()
    url = f"{API_URL}{path}"
    headers = await _headers()

    async def _send() -> httpx.Response:
        if method == "GET":
            return await client.get(url, headers=headers, params=params)
        if method == "DELETE":
            return await client.delete(url, headers=headers)
        return await client.post(url, json=body, headers=headers)

    resp = await _send()

    # Retry once on 401 (expired token)
    if resp.status_code == 401:
        _token = None
        headers = await _headers()
        resp = await _send()

    resp.raise_for_status()
    # 204 No Content (e.g. DELETE) and empty bodies have nothing to decode.
    if resp.status_code == 204 or not resp.content:
        return None
    return resp.json()


def _api_error(e: httpx.HTTPStatusError) -> str:
    """Pull the API's `{"error": ...}` message out of a failed response."""
    try:
        return e.response.json().get("error") or e.response.text
    except Exception:
        return e.response.text or str(e)


def _require_uuid(memory_id: str) -> str:
    """Return the canonical UUID string, or raise ValueError if not a full UUID.

    Removal is destructive, so (unlike cortex_get) partial ids are rejected.
    """
    return str(uuid.UUID(str(memory_id)))


def _bad_id_msg(memory_id: str, tool: str) -> str:
    return (
        f"Not a full memory UUID: {memory_id!r}. {tool} requires the full id "
        "(find it with cortex_search / cortex_get)."
    )


def _format_deleted(mem: dict[str, Any]) -> str:
    mid = mem.get("id", "?")
    mtype = mem.get("type", "?")
    tags = ", ".join(mem.get("tags", []))
    tag_str = f"Tags: {tags}\n" if tags else ""
    content = mem.get("content", "")
    return (
        "Deleted (soft delete — is_active=false; recoverable only via direct DB access).\n"
        f"ID: {mid}\n"
        f"Type: {mtype}\n"
        f"{tag_str}"
        f"\n{content}"
    )


async def _delete_memory(memory_id: str) -> str:
    try:
        mid = _require_uuid(memory_id)
    except ValueError:
        return _bad_id_msg(memory_id, "cortex_delete")
    try:
        mem = await _request("GET", f"/memories/{mid}")
    except httpx.HTTPStatusError as e:
        if e.response.status_code == 404:
            return f"Memory {mid} not found — nothing to delete."
        raise
    if not mem.get("is_active", True):
        return f"Memory {mid} is already inactive (superseded or deleted) — nothing to do."
    await _request("DELETE", f"/memories/{mid}")
    return _format_deleted(mem)


def _format_superseded(old_id: str, new_mem: dict[str, Any]) -> str:
    new_id = new_mem.get("id", "?")
    mtype = new_mem.get("type", "?")
    tags = ", ".join(new_mem.get("tags", []))
    tag_str = f"Tags: {tags}\n" if tags else ""
    version = new_mem.get("version", "?")
    content = new_mem.get("content", "")
    return (
        f"Superseded {old_id} (now inactive) with a new version.\n"
        f"New ID: {new_id}\n"
        f"Type: {mtype}\n"
        f"{tag_str}"
        f"Version: {version}\n"
        f"\n{content}"
    )


async def _supersede_memory(
    memory_id: str,
    content: str,
    memory_type: str | None = None,
    tags: list[str] | None = None,
    confidence: float | None = None,
    metadata: dict[str, Any] | None = None,
) -> str:
    try:
        mid = _require_uuid(memory_id)
    except ValueError:
        return _bad_id_msg(memory_id, "cortex_supersede")
    body: dict[str, Any] = {"content": content}
    if memory_type is not None:
        body["type"] = memory_type  # API field is serde-renamed "type"
    if tags is not None:
        body["tags"] = tags
    if confidence is not None:
        body["confidence"] = confidence
    if metadata is not None:
        body["metadata"] = metadata
    # Omitted fields (type/tags/confidence) are inherited from the original server-side.
    try:
        new_mem = await _request("POST", f"/memories/{mid}/supersede", body)
    except httpx.HTTPStatusError as e:
        if e.response.status_code in (400, 404):
            return f"Could not supersede {mid}: {_api_error(e)}"
        raise
    return _format_superseded(mid, new_mem)


@mcp.tool()
async def cortex_store(
    content: str,
    memory_type: str = "thought",
    tags: list[str] | None = None,
    context_id: str | None = None,
    confidence: float = 0.8,
) -> str:
    """Store a memory in Cortex.

    Args:
        content: The memory content to store
        memory_type: One of: decision, preference, fact, observation, pattern, thought, procedure, correction
        tags: Optional list of tags for categorization
        context_id: Optional context/project UUID to associate with
        confidence: Confidence level 0.0-1.0 (default 0.8)
    """
    body: dict[str, Any] = {
        "content": content,
        "type": memory_type,
        "confidence": confidence,
        "source": "claude-code",
    }
    if tags:
        body["tags"] = tags
    if context_id:
        body["context_id"] = context_id

    result = await _request("POST", "/memories", body)
    mid = result.get("id", "?")[:8]
    mtype = result.get("type", memory_type)
    tag_str = f" [{', '.join(tags)}]" if tags else ""
    created = result.get("created_at", "")[:19]
    return f"Stored as {mtype}{tag_str} (id: {mid}..., created: {created})"


@mcp.tool()
async def cortex_get(memory_id: str) -> str:
    """Get the full content of a memory by ID.

    Use this after searching to read the complete, untruncated content of a memory.

    Args:
        memory_id: The memory UUID (full or partial from search results)
    """
    result = await _request("GET", f"/memories/{memory_id}")
    mtype = result.get("type", "?")
    content = result.get("content", "")
    tags = ", ".join(result.get("tags", []))
    tag_str = f"Tags: {tags}\n" if tags else ""
    created = result.get("created_at", "")[:19]
    updated = result.get("updated_at", "")[:19]
    time_str = f"Created: {created}"
    if updated and updated != created:
        time_str += f" | Updated: {updated}"
    mid = result.get("id", "?")
    confidence = result.get("confidence", "?")
    source = result.get("source", "")
    source_str = f"Source: {source}\n" if source else ""
    meta = result.get("metadata")
    meta_str = ""
    if meta:
        import json
        meta_str = f"Metadata: {json.dumps(meta)}\n"

    return (
        f"ID: {mid}\n"
        f"Type: {mtype}\n"
        f"{tag_str}"
        f"{source_str}"
        f"Confidence: {confidence}\n"
        f"{time_str}\n"
        f"{meta_str}"
        f"\n{content}"
    )


@mcp.tool()
async def cortex_search(
    query: str,
    limit: int = 10,
    memory_type: str | None = None,
    tag: str | None = None,
) -> str:
    """Search Cortex memories using hybrid semantic + full-text search.

    Args:
        query: Search query — works with natural language
        limit: Maximum results to return (default 10, max 50)
        memory_type: Filter by type: decision, preference, fact, observation, pattern, thought, procedure, correction
        tag: Filter by a specific tag
    """
    body: dict[str, Any] = {"query": query, "limit": min(limit, 50)}
    if memory_type:
        body["memory_type"] = memory_type
    if tag:
        body["tag"] = tag

    results = await _request("POST", "/search", body)

    if not results:
        return "No memories found."

    lines = []
    for i, r in enumerate(results, 1):
        mtype = r.get("type", "?")
        content = r.get("content", "")[:500]
        mid = r.get("id", "?")
        tags = ", ".join(r.get("tags", []))
        tag_str = f" [{tags}]" if tags else ""
        score = r.get("score", 0)
        created = r.get("created_at", "")[:19]
        updated = r.get("updated_at", "")[:19]
        time_str = f"created: {created}"
        if updated and updated != created:
            time_str += f", updated: {updated}"
        truncated = " [truncated — use cortex_get for full content]" if len(r.get("content", "")) > 500 else ""
        lines.append(f"{i}. [{mtype}]{tag_str} (score: {score:.3f}, {time_str}, id: {mid})\n   {content}{truncated}")

    return "\n\n".join(lines)


async def _recent_memories(limit: int = 10) -> str:
    try:
        # /memories/authored answers a BARE JSON ARRAY (no {data,total} wrapper):
        # a fixed-size push, not a page of something larger.
        memories = await _request("GET", "/memories/authored", params={"limit": limit})
    except httpx.TransportError as e:
        # Genuinely unreachable — no API on the other end. Unprompted recall is a
        # nice-to-have, so say so and let the session continue.
        return f"Cortex is unreachable — no recent memories. ({e})"
    except httpx.HTTPStatusError as e:
        # The API answered and refused. Keep the refusal legible — a 403 here is the
        # Realm boundary talking, not an outage.
        return f"Cortex recall failed ({e.response.status_code}): {_api_error(e)}"

    if not memories:
        return "No authored memories yet."

    lines = []
    for m in memories:
        mtype = m.get("type", "?")
        content = m.get("content", "")[:500]
        mid = m.get("id", "?")
        tags = ", ".join(m.get("tags", []))
        tag_str = f" [{tags}]" if tags else ""
        created = m.get("created_at", "")[:19]
        updated = m.get("updated_at", "")[:19]
        time_str = f"created: {created}"
        if updated and updated != created:
            time_str += f", updated: {updated}"
        truncated = " [truncated — use cortex_get for full content]" if len(m.get("content", "")) > 500 else ""
        lines.append(f"[{mtype}]{tag_str} ({time_str}, id: {mid})\n   {content}{truncated}")

    return "\n\n".join(lines)


@mcp.tool()
async def cortex_recent(limit: int = 10) -> str:
    """List the most recent AUTHORED memories in Cortex.

    Authored = written by the user or by an agent on their behalf (notes, decisions,
    thoughts). Swept content — imported mail and other bulk-ingested material — is
    deliberately excluded here, as are memories outside your Realms and anything
    Sequestered. This keeps unprompted recall to things worth surfacing unasked.

    To reach swept content, or anything this list omits, use cortex_search.

    Args:
        limit: Number of recent authored memories to show (default 10; the API
            clamps to 1-100)
    """
    return await _recent_memories(limit)


@mcp.tool()
async def cortex_ingest(text: str, origin: str = "claude-code") -> str:
    """Ingest long text into Cortex. The LLM parser extracts structured memories automatically.

    Use this for importing documents, notes, or conversation summaries. The parser
    identifies decisions, facts, observations, thoughts, and other memory types.

    Args:
        text: The text content to parse and ingest
        origin: Source label (default: claude-code)
    """
    result = await _request("POST", "/ingest/text", {"content": text, "origin": origin})
    count = result.get("memories_created", 0)
    source_id = result.get("source_id", "?")[:8] if result.get("source_id") else "?"
    return f"Ingested: {count} memories extracted (source: {source_id}...)"


@mcp.tool()
async def cortex_contexts() -> str:
    """List all contexts (project/topic groupings) in Cortex."""
    contexts = await _request("GET", "/contexts")

    if not contexts:
        return "No contexts yet."

    lines = []
    for c in contexts:
        name = c.get("name", "?")
        cid = c.get("id", "?")[:8]
        desc = f" — {c['description']}" if c.get("description") else ""
        lines.append(f"- {name}{desc} (id: {cid}...)")

    return "\n".join(lines)


@mcp.tool()
async def cortex_delete(memory_id: str) -> str:
    """Soft-delete (retire) a memory by its full UUID.

    Sets is_active=false so the memory stops appearing in search/recall. This is a
    SOFT delete, but it is recoverable only via direct database access — treat it as
    permanent. Use it to clean up an obsolete or duplicated memory you already know is
    junk (e.g. an old forked copy of a canonical note).

    CONVENTION: unless the user explicitly named this memory, confirm before deleting —
    read it back with cortex_get and get an OK first. This tool echoes the retired
    memory's content so the deletion is visible.

    To REPLACE a memory with a new version (keeping lineage), use cortex_supersede
    instead of delete + re-store.

    Args:
        memory_id: The full memory UUID (partial ids are rejected for safety).
    """
    return await _delete_memory(memory_id)


@mcp.tool()
async def cortex_supersede(
    memory_id: str,
    content: str,
    memory_type: str | None = None,
    tags: list[str] | None = None,
    confidence: float | None = None,
    metadata: dict[str, Any] | None = None,
) -> str:
    """Replace a memory with a new version, retiring the original (by full UUID).

    Creates a new memory from `content` and marks the original inactive, recording the
    supersede lineage. Use this when EDITING canonical knowledge (a procedure, a doc)
    so the edit replaces the old memory instead of forking a second active copy.

    Omitted fields are inherited from the original — to just update the text, pass only
    memory_id + content and the original's type/tags/confidence are preserved.

    Args:
        memory_id: The full UUID of the memory to supersede (partials rejected).
        content: The new memory content (replaces the old).
        memory_type: Optional new type; defaults to the original's.
        tags: Optional new tags; defaults to the original's.
        confidence: Optional new confidence; defaults to the original's.
        metadata: Optional metadata for the new version.
    """
    return await _supersede_memory(memory_id, content, memory_type, tags, confidence, metadata)


def main():
    mcp.run(transport="stdio")


if __name__ == "__main__":
    main()
