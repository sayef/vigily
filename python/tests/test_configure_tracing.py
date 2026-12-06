"""``vigily.configure`` moves later spans to the new engine, after sending the queued ones."""

from __future__ import annotations

from typing import Any

import vigily
from vigily import _config, _sender, tracing


def test_configure_finds_the_span_engine_again(monkeypatch: Any) -> None:
    made: list[object] = []
    flushed: list[bool] = []

    def connection(**kwargs: Any) -> object:
        c = object()
        made.append(c)
        return c

    monkeypatch.setattr(_sender, "connection", connection)
    monkeypatch.setattr(tracing, "flush", lambda *a, **k: flushed.append(True) or True)
    monkeypatch.setattr(_config, "configure", lambda **kwargs: None)
    monkeypatch.setitem(tracing._settings, "url", None)
    monkeypatch.setattr(tracing, "_target", None)

    first = tracing._connection(None)
    assert tracing._connection(None) is first  # cached while nothing changes

    vigily.configure(url="http://127.0.0.1:1")
    assert flushed, "queued spans are sent before the engine changes"
    second = tracing._connection(None)
    assert second is not first
    assert len(made) == 2

    vigily.configure(project="other")  # the engine is unchanged: the connection is kept
    assert tracing._connection(None) is second
