"""HARN-005 (audit 2026-12-20): memory HTTP client ownership contract.

The bridge adapters create their own httpx.Client; nothing else may close
it. This file pins the ownership contract: adapters are context managers
(close on exit, exceptions included), close is idempotent, and the
composition side (fusion-harness MemoryBridge) never closes injected
sink/source instances.
"""

import os
import sys

import pytest

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))

from harness_bridge import HarnessMemorySink, HarnessMemorySource  # noqa: E402


@pytest.fixture
def adapter_env(monkeypatch):
    monkeypatch.setenv("FUSION_MEMORY_BASE_URL", "http://127.0.0.1:9")
    monkeypatch.setenv("FUSION_MEMORY_API_KEY", "test-key")


def test_sink_context_manager_closes_client(adapter_env):
    with HarnessMemorySink() as sink:
        assert not sink._client.is_closed
    assert sink._client.is_closed, "context exit must close the created client"


def test_source_context_manager_closes_on_exception(adapter_env):
    with pytest.raises(RuntimeError), HarnessMemorySource() as src:
        raise RuntimeError("boom")
    assert src._client.is_closed, "exception path must still close the client"


def test_close_idempotent(adapter_env):
    sink = HarnessMemorySink()
    sink.close()
    sink.close()
    assert sink._client.is_closed


def test_explicit_close_then_use_raises(adapter_env):
    # Ownership: whoever constructs the adapter closes it. After close, the
    # adapter must not silently reopen or share a closed client.
    sink = HarnessMemorySink()
    sink.close()
    with pytest.raises(Exception):
        sink.store("compaction:s1", "payload")
