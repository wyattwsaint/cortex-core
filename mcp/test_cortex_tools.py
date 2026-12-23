"""Tests for the Cortex MCP tools' own logic.

Scope: what each tool decides, not the HTTP plumbing under it. For the removal
tools (per docs/adr/0001-memory-removal-is-manual.md) that means full-UUID
validation, the delete echo, and friendly error mapping. For cortex_recent it
means reading the authored-only endpoint, rendering its bare-array answer, and
distinguishing an unreachable API from one that answered with a refusal.

The HTTP boundary to the Cortex API is mocked with respx.
"""

import json

import httpx
import pytest
import respx

import cortex_server

BASE = cortex_server.API_URL
GOOD_ID = "f2b15ae7-0000-4000-8000-000000000001"  # a valid full UUID


@pytest.fixture(autouse=True)
def _skip_auth(monkeypatch):
    # Pretend we already hold a token so tools don't hit /auth/token, and force a
    # fresh client so respx intercepts it.
    monkeypatch.setattr(cortex_server, "_token", "test-token")
    monkeypatch.setattr(cortex_server, "_client", None)


def _memory(**overrides):
    mem = {
        "id": GOOD_ID,
        "content": "the old forked procedure note",
        "type": "procedure",
        "tags": ["work-session", "procedure:work-session"],
        "confidence": 0.95,
        "is_active": True,
        "superseded_by": None,
        "version": 1,
        "created_at": "2026-05-29T17:11:55Z",
        "updated_at": "2026-05-29T17:12:15Z",
    }
    mem.update(overrides)
    return mem


async def test_delete_echoes_retired_memory():
    with respx.mock:
        respx.get(f"{BASE}/memories/{GOOD_ID}").mock(
            return_value=httpx.Response(200, json=_memory())
        )
        respx.delete(f"{BASE}/memories/{GOOD_ID}").mock(
            return_value=httpx.Response(204)
        )

        out = await cortex_server._delete_memory(GOOD_ID)

    # The echo must show what was retired: id, type, tags, content.
    assert GOOD_ID in out
    assert "procedure" in out
    assert "procedure:work-session" in out
    assert "the old forked procedure note" in out


async def test_delete_rejects_partial_id():
    partial = "f2b15ae7"  # 8 chars — a search-result prefix, not a full UUID
    with respx.mock:
        route = respx.get(f"{BASE}/memories/{partial}").mock(
            return_value=httpx.Response(200, json=_memory())
        )
        out = await cortex_server._delete_memory(partial)
        # Destructive op must not touch the API on a malformed id.
        assert not route.called
    assert "full" in out.lower()
    assert partial in out


async def test_delete_missing_id_is_friendly():
    with respx.mock:
        respx.get(f"{BASE}/memories/{GOOD_ID}").mock(
            return_value=httpx.Response(404, json={"error": f"Memory {GOOD_ID} not found"})
        )
        delete_route = respx.delete(f"{BASE}/memories/{GOOD_ID}").mock(
            return_value=httpx.Response(204)
        )
        out = await cortex_server._delete_memory(GOOD_ID)
        # If it doesn't exist, never attempt the delete.
        assert not delete_route.called
    assert GOOD_ID in out
    assert "not found" in out.lower()


async def test_delete_already_inactive_is_friendly():
    with respx.mock:
        respx.get(f"{BASE}/memories/{GOOD_ID}").mock(
            return_value=httpx.Response(
                200,
                json=_memory(is_active=False, superseded_by="aaaaaaaa-0000-4000-8000-000000000002"),
            )
        )
        delete_route = respx.delete(f"{BASE}/memories/{GOOD_ID}").mock(
            return_value=httpx.Response(204)
        )
        out = await cortex_server._delete_memory(GOOD_ID)
        # Already inactive — must be a no-op, not a blind 404-triggering DELETE.
        assert not delete_route.called
    assert GOOD_ID in out
    assert "inactive" in out.lower()


NEW_ID = "bbbbbbbb-0000-4000-8000-000000000003"


async def test_supersede_echoes_new_version():
    new_mem = _memory(id=NEW_ID, content="the new procedure text", version=2)
    with respx.mock:
        route = respx.post(f"{BASE}/memories/{GOOD_ID}/supersede").mock(
            return_value=httpx.Response(201, json=new_mem)
        )
        out = await cortex_server._supersede_memory(GOOD_ID, "the new procedure text")
        assert route.called
        # The new content is forwarded under the API's field name.
        sent = json.loads(route.calls.last.request.content)
        assert sent["content"] == "the new procedure text"

    assert NEW_ID in out      # the replacement's id
    assert GOOD_ID in out     # references what was superseded
    assert "the new procedure text" in out


async def test_supersede_rejects_partial_id():
    partial = "f2b15ae7"
    with respx.mock:
        route = respx.post(f"{BASE}/memories/{partial}/supersede").mock(
            return_value=httpx.Response(201, json=_memory())
        )
        out = await cortex_server._supersede_memory(partial, "new text")
        assert not route.called
    assert "full" in out.lower()
    assert partial in out


async def test_supersede_inactive_original_is_friendly():
    with respx.mock:
        respx.post(f"{BASE}/memories/{GOOD_ID}/supersede").mock(
            return_value=httpx.Response(400, json={"error": "Cannot supersede inactive memory"})
        )
        # Must surface the API's reason, not raise a raw httpx error.
        out = await cortex_server._supersede_memory(GOOD_ID, "new text")
    assert GOOD_ID in out
    assert "inactive" in out.lower()


# --- cortex_recent: unprompted recall reads the authored-only endpoint ---


async def test_recent_reads_the_authored_endpoint():
    """The unprompted read must hit /memories/authored, not the bare listing."""
    with respx.mock:
        authored = respx.get(f"{BASE}/memories/authored").mock(
            return_value=httpx.Response(200, json=[_memory()])
        )
        listing = respx.get(f"{BASE}/memories").mock(
            return_value=httpx.Response(200, json={"data": [_memory()], "total": 1})
        )
        await cortex_server._recent_memories(7)

        assert authored.called
        assert not listing.called, "the bare 20-newest listing must no longer be used"
        # `limit` is the input the endpoint takes; no paging params to carry over.
        params = authored.calls.last.request.url.params
        assert params["limit"] == "7"
        assert "per_page" not in params and "page" not in params


async def test_recent_renders_a_bare_array_response():
    """/memories/authored answers a bare array — not the {data,total} wrapper."""
    second = _memory(
        id="cccccccc-0000-4000-8000-000000000004",
        content="a decision worth recalling",
        type="decision",
        tags=[],
    )
    with respx.mock:
        respx.get(f"{BASE}/memories/authored").mock(
            return_value=httpx.Response(200, json=[_memory(), second])
        )
        out = await cortex_server._recent_memories()

    assert "the old forked procedure note" in out
    assert "a decision worth recalling" in out
    assert "[procedure]" in out
    assert "[decision]" in out
    assert GOOD_ID in out


async def test_recent_empty_array_is_friendly():
    with respx.mock:
        respx.get(f"{BASE}/memories/authored").mock(
            return_value=httpx.Response(200, json=[])
        )
        out = await cortex_server._recent_memories()
    assert "no authored memories" in out.lower()


async def test_recent_degrades_quietly_when_api_is_unreachable():
    """A down API must not fail the tool call — recall is a nice-to-have."""
    with respx.mock:
        respx.get(f"{BASE}/memories/authored").mock(
            side_effect=httpx.ConnectError("connection refused")
        )
        out = await cortex_server._recent_memories()
    assert "unreachable" in out.lower()


async def test_recent_surfaces_an_api_error_rather_than_calling_it_an_outage():
    """A 500 is an answer, not an outage — report the code and the API's reason."""
    with respx.mock:
        respx.get(f"{BASE}/memories/authored").mock(
            return_value=httpx.Response(500, json={"error": "database is on fire"})
        )
        out = await cortex_server._recent_memories()
    assert "500" in out
    assert "database is on fire" in out
    assert "unreachable" not in out.lower()


async def test_recent_makes_a_realm_refusal_legible():
    """403 is the Realm boundary talking; it must not be dressed up as downtime."""
    with respx.mock:
        respx.get(f"{BASE}/memories/authored").mock(
            return_value=httpx.Response(
                403, json={"error": "caller has no Realms — unprompted recall refused"}
            )
        )
        out = await cortex_server._recent_memories()
    assert "403" in out
    assert "Realms" in out
    assert "unreachable" not in out.lower()
