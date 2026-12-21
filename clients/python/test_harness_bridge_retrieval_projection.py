"""HARN-001 retrieval projection tests for HarnessMemorySource.retrieve.

The harness recall path (fusion_harness.memory_link MemoryBridge.recall) checks
item["metadata"]["quarantined"] and item["key"] to skip already-recalled
compaction summaries. The bridge must project both fields out of the
fm-server ContextBlock — and fall back to interaction_id as the stable key for
servers that do not carry block-level metadata yet.

Run: pytest clients/python/test_harness_bridge_retrieval_projection.py -v
Offline: fm-server RPC is served by an httpx.MockTransport.
"""

from __future__ import annotations

import json
import pathlib
import sys

import httpx
import pytest

sys.path.insert(0, str(pathlib.Path(__file__).parent))
from harness_bridge import HarnessMemorySource  # noqa: E402


def _source_with_blocks(monkeypatch, blocks):
    captured = {}

    def handler(request: httpx.Request) -> httpx.Response:
        captured["url"] = str(request.url)
        captured["body"] = json.loads(request.content.decode("utf-8"))
        return httpx.Response(
            200,
            json={
                "jsonrpc": "2.0",
                "id": 1,
                "result": {"blocks": blocks, "total_tokens": 10},
            },
        )

    monkeypatch.setenv("FUSION_MEMORY_API_KEY", "test-key")
    src = HarnessMemorySource(base_url="http://mock", api_key="test-key")
    src._client = httpx.Client(transport=httpx.MockTransport(handler), base_url="http://mock")
    return src, captured


def test_retrieve_projects_metadata_and_key(monkeypatch):
    blocks = [
        {
            "interaction_id": "compaction:sess-1",
            "turns_text": "summary text",
            "score": 0.9,
            "metadata": {"quarantined": True, "key": "compaction:sess-1"},
        }
    ]
    src, captured = _source_with_blocks(monkeypatch, blocks)
    items = src.retrieve("summary text", limit=3)
    assert captured["body"]["method"] == "retrieve"
    assert len(items) == 1
    item = items[0]
    assert item["payload"] == "summary text"
    assert item["interaction_id"] == "compaction:sess-1"
    assert item["metadata"] == {"quarantined": True, "key": "compaction:sess-1"}
    assert item["key"] == "compaction:sess-1"


def test_retrieve_key_falls_back_to_interaction_id(monkeypatch):
    # Old fm-server: blocks carry no metadata field (serde skip / pre-projection).
    blocks = [
        {
            "interaction_id": "compaction:sess-2",
            "turns_text": "legacy block",
            "score": 0.5,
        }
    ]
    src, _ = _source_with_blocks(monkeypatch, blocks)
    items = src.retrieve("legacy block")
    assert len(items) == 1
    assert items[0]["metadata"] is None
    assert items[0]["key"] == "compaction:sess-2"


def test_retrieve_metadata_key_wins_over_interaction_id(monkeypatch):
    # Metadata key is authoritative when present and different from the row id.
    blocks = [
        {
            "interaction_id": "ix-ulid-123",
            "turns_text": "scoped block",
            "score": 0.7,
            "metadata": {"key": "compaction:sess-3"},
        }
    ]
    src, _ = _source_with_blocks(monkeypatch, blocks)
    items = src.retrieve("scoped block")
    assert items[0]["key"] == "compaction:sess-3"


if __name__ == "__main__":
    pytest.main([__file__, "-v"])
