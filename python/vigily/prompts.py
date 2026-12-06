"""The prompt registry: push prompt versions, read them by number or label, and fill in templates.

.. code-block:: python

    import vigily

    p = vigily.prompts.push(
        "support/answer",
        template=[
            {"role": "system", "content": "You answer questions about {{product}}."},
            {"role": "user", "content": "{{question}}"},
        ],
        model="example-model",
        params={"temperature": 0.2},
        commit_message="Shorter answers",
        labels=["staging"],
    )
    p.version, p.created                                  # 8, True (False: same as the newest)
    p = vigily.prompts.get("support/answer")              # production, else the newest version
    p = vigily.prompts.get("support/answer", version=7)   # or label="staging"
    messages = p.compile(product="the example app", question="How do I reset my password?")
    vigily.prompts.label("support/answer", 8, "production")
    vigily.prompts.diff("support/answer", 7, 8)["level"]  # "major": how much changed

    vigily.evaluate(ds, target, evaluators, prompt=p)     # the eval run records the version
    run.link_prompt(p)                                    # so does any other run
    with vigily.trace("answer", kind="llm", prompt=p): ...  # and a span

A prompt is a ``text`` prompt (one template string) or a ``chat`` prompt (a list of messages
``{"role", "content"}`` and placeholders ``{"placeholder": "history"}``); its kind never changes.
Versions are immutable: pushing content equal to the newest version returns that version with
``created`` false. Labels move between versions; ``latest`` always means the newest one.

Templates name variables as ``{{name}}``, with optional spaces or tabs inside the braces. A name
starts with a letter or ``_`` and continues with letters, digits, ``_``, ``.`` or ``-``; the engine
follows the same rules.

``get`` keeps the versions it fetched for the life of the process (a version never changes). A
lookup by label, or without a version, asks the engine each time unless ``cache_ttl`` (seconds)
allows an answer that old.
"""

from __future__ import annotations

import os
import re
import threading
import time
from collections.abc import Iterable, Mapping, Sequence
from dataclasses import dataclass, field
from typing import Any

from vigily import _jsonable, _quote, _sender

__all__ = [
    "PromptVersion",
    "diff",
    "from_env",
    "get",
    "label",
    "push",
    "resolve",
    "span_link",
    "variables",
]

#: A variable reference: ``{{name}}`` with optional spaces or tabs inside the braces.
VARIABLE = re.compile(r"\{\{[ \t]*([A-Za-z_][A-Za-z0-9_.\-]*)[ \t]*\}\}")


def variables(template: str | Sequence[Mapping[str, Any]]) -> list[str]:
    """The variable names of a template, in order of first appearance, each once."""
    texts = [template] if isinstance(template, str) else [m.get("content", "") for m in template]
    out: list[str] = []
    for text in texts:
        for m in VARIABLE.finditer(str(text)):
            if m.group(1) not in out:
                out.append(m.group(1))
    return out


def _fill(text: str, values: Mapping[str, Any], missing: list[str]) -> str:
    def one(m: re.Match[str]) -> str:
        name = m.group(1)
        if name not in values:
            if name not in missing:
                missing.append(name)
            return m.group(0)
        v = values[name]
        return v if isinstance(v, str) else str(v)

    return VARIABLE.sub(one, text)


@dataclass(frozen=True)
class PromptVersion:
    """One immutable version of a prompt, as the engine stores it."""

    name: str
    version: int
    kind: str
    template: str | list[dict[str, Any]]
    variables: list[str] = field(default_factory=list)
    model: str | None = None
    params: dict[str, Any] = field(default_factory=dict)
    config: dict[str, Any] = field(default_factory=dict)
    commit_message: str | None = None
    author: str | None = None
    created_at: int = 0
    content_hash: str = ""
    #: The labels that point at this version now (when it was fetched).
    labels: list[str] = field(default_factory=list)
    #: After a push: whether it made a new version.
    created: bool | None = None
    source: str = "vigily"

    @classmethod
    def from_json(cls, d: Mapping[str, Any]) -> PromptVersion:
        """A version from the engine's JSON (``GET /api/v1/prompts/{name}``)."""
        return cls(
            name=d["name"],
            version=int(d["version"]),
            kind=d["kind"],
            template=d["template"],
            variables=list(d.get("variables") or []),
            model=d.get("model"),
            params=dict(d.get("params") or {}),
            config=dict(d.get("config") or {}),
            commit_message=d.get("commit_message"),
            author=d.get("author"),
            created_at=int(d.get("created_at") or 0),
            content_hash=d.get("content_hash") or "",
            labels=list(d.get("labels") or []),
            created=d.get("created"),
            source=d.get("source") or "vigily",
        )

    @property
    def ref(self) -> str:
        """``name@version``, as ``evaluate(prompt=...)`` accepts it."""
        return f"{self.name}@{self.version}"

    @property
    def placeholders(self) -> list[str]:
        """The placeholder names of a chat template, in order."""
        if isinstance(self.template, str):
            return []
        return [e["placeholder"] for e in self.template if "placeholder" in e]

    def compile(self, **values: Any) -> str | list[dict[str, Any]]:
        """Fills in the template: a string for a text prompt, a list of messages for a chat
        prompt, where each placeholder is replaced by the list of messages passed under its name.
        Every variable and placeholder needs a value (``ValueError`` names the missing ones);
        values that are not strings are written with ``str``. Values are inserted as they are:
        a value that contains ``{{...}}`` is not filled in again."""
        missing: list[str] = []
        if isinstance(self.template, str):
            out: Any = _fill(self.template, values, missing)
        else:
            out = []
            for e in self.template:
                if "placeholder" in e:
                    name = e["placeholder"]
                    if name not in values:
                        missing.append(name)
                        continue
                    inserted = values[name]
                    if isinstance(inserted, (str, bytes)) or not isinstance(inserted, Iterable):
                        raise ValueError(f"placeholder {name!r} takes a list of messages")
                    out.extend(dict(m) for m in inserted)
                else:
                    out.append({**e, "content": _fill(e["content"], values, missing)})
        if missing:
            raise ValueError(f"{self.ref} needs values for: {', '.join(missing)}")
        return out

    format = compile

    def _link(self) -> dict[str, Any]:
        return {"name": self.name, "version": self.version, "content_hash": self.content_hash}


# Versions fetched in this process, by engine, name and number; they never change.
_versions: dict[tuple[Any, str, int], PromptVersion] = {}
# Label lookups, by engine, name and label ("" for the default): (version, when fetched).
_labels: dict[tuple[Any, str, str], tuple[int, float]] = {}
_lock = threading.Lock()


def _remember(conn: Any, v: PromptVersion) -> PromptVersion:
    with _lock:
        _versions[(conn.key, v.name, v.version)] = v
    return v


def _fetch(conn: Any, name: str, version: int | None, label: str | None) -> PromptVersion:
    query = {"version": version, "label": label}
    doc = conn.call("GET", f"/api/v1/prompts/{_quote(name)}", query={k: v for k, v in query.items() if v})
    return _remember(conn, PromptVersion.from_json(doc))


def get(
    name: str,
    *,
    version: int | None = None,
    label: str | None = None,
    cache_ttl: float | None = None,
    repo: str | os.PathLike[str] | None = None,
) -> PromptVersion:
    """A version of prompt ``name``: by number, by label (``latest`` is the newest version), or
    without either the version labelled ``production``, else the newest. A version fetched once
    is not fetched again. Label lookups ask the engine each time unless ``cache_ttl`` (seconds)
    accepts an earlier answer that old. ``FileNotFoundError`` when there is no such prompt,
    version or label."""
    if version is not None and label is not None:
        raise ValueError("give a version or a label, not both")
    conn = _sender.connection(repo)
    if version is not None:
        with _lock:
            hit = _versions.get((conn.key, name, int(version)))
        return hit if hit is not None else _fetch(conn, name, int(version), None)
    key = (conn.key, name, label or "")
    if cache_ttl is not None:
        with _lock:
            seen = _labels.get(key)
            hit = None
            if seen is not None and time.monotonic() - seen[1] <= cache_ttl:
                hit = _versions.get((conn.key, name, seen[0]))
        if hit is not None:
            return hit
    v = _fetch(conn, name, None, label)
    with _lock:
        _labels[key] = (v.version, time.monotonic())
    return v


def push(
    name: str,
    template: str | Sequence[Mapping[str, Any]],
    *,
    model: str | None = None,
    params: Mapping[str, Any] | None = None,
    config: Mapping[str, Any] | None = None,
    commit_message: str | None = None,
    labels: Iterable[str] = (),
    tags: Iterable[str] | None = None,
    kind: str | None = None,
    repo: str | os.PathLike[str] | None = None,
) -> PromptVersion:
    """Pushes a version of prompt ``name`` and returns it. Content equal to the newest version
    (template, model, params and config) makes no version: that version comes back with
    ``created`` false, and ``labels`` still move to it. ``tags``, when given, replace the prompt's
    tags. Needs the ``ingest`` scope."""
    if isinstance(template, str):
        tpl: Any = template
    else:
        tpl = [dict(e) for e in template]
    body: dict[str, Any] = {"name": name, "template": tpl}
    for k, v in (
        ("kind", kind),
        ("model", model),
        ("params", _jsonable(dict(params)) if params else None),
        ("config", _jsonable(dict(config)) if config else None),
        ("commit_message", commit_message),
        ("labels", list(labels) or None),
        ("tags", None if tags is None else list(tags)),
    ):
        if v is not None:
            body[k] = v
    conn = _sender.connection(repo)
    v = _remember(conn, PromptVersion.from_json(conn.call("POST", "/api/v1/prompts", body)))
    with _lock:
        for lb in v.labels:
            _labels.pop((conn.key, name, lb), None)
        _labels.pop((conn.key, name, ""), None)
    return v


def label(
    name: str, version: int, label: str, *, repo: str | os.PathLike[str] | None = None
) -> dict[str, int]:
    """Points ``label`` at ``version`` and returns where every label of the prompt points.
    Needs the ``ingest`` scope."""
    conn = _sender.connection(repo)
    head = conn.call(
        "PUT", f"/api/v1/prompts/{_quote(name)}/labels/{_quote(label)}", {"version": int(version)}
    )
    with _lock:
        _labels.pop((conn.key, name, label), None)
        _labels.pop((conn.key, name, ""), None)
    return dict(head.get("labels") or {})


def diff(
    name: str,
    from_version: int | None = None,
    to_version: int | None = None,
    *,
    repo: str | os.PathLike[str] | None = None,
) -> dict[str, Any]:
    """The drift verdict of two versions of prompt ``name`` (``GET prompts/{name}/diff``): its
    ``level`` (``unchanged``, ``cosmetic``, ``minor``, ``moderate`` or ``major``), the evidence of
    each check under ``checks``, a one-line ``summary``, the ``explanation`` lines and the
    side-by-side ``blocks``. Without ``to_version``, the newest version; without
    ``from_version``, the version labelled ``production`` when that is another one, else the
    version before. ``behaviour`` is set when both versions were evaluated; ``checks`` holds a
    ``semantic`` check when the engine has an embeddings provider configured."""
    query = {"from": from_version, "to": to_version}
    conn = _sender.connection(repo)
    return dict(
        conn.call(
            "GET",
            f"/api/v1/prompts/{_quote(name)}/diff",
            query={k: int(v) for k, v in query.items() if v is not None},
        )
    )


def from_env(default: Any = None, *, repo: str | os.PathLike[str] | None = None) -> PromptVersion | None:
    """The prompt version a linked schedule was started for: ``VIGILY_PROMPT`` (``"name@8"``),
    which the engine sets when a version is created or a watched label moves to it. Without it,
    ``default`` resolved like :func:`resolve` (``None`` stays ``None``)::

        p = vigily.prompts.from_env("support/answer")  # the new version, else production
        vigily.evaluate(ds, target(p), evaluators, prompt=p)
    """
    named = os.environ.get("VIGILY_PROMPT") or default
    return None if named is None else resolve(named, repo=repo)


def resolve(prompt: Any, *, repo: Any = None, conn: Any = None) -> PromptVersion:
    """The version ``prompt`` names: a :class:`PromptVersion`; ``"name@3"`` (a version);
    ``"name@staging"`` (a label); or ``"name"`` (``production``, else the newest version)."""
    if isinstance(prompt, PromptVersion):
        return prompt
    if not isinstance(prompt, str):
        raise TypeError("a prompt is a PromptVersion or a string such as 'support/answer@3'")
    name, _, at = prompt.partition("@")
    conn = conn if conn is not None else _sender.connection(repo)
    if not at:
        return _fetch(conn, name, None, None)
    if at.isdigit():
        with _lock:
            hit = _versions.get((conn.key, name, int(at)))
        return hit if hit is not None else _fetch(conn, name, int(at), None)
    return _fetch(conn, name, None, at)


def span_link(prompt: Any) -> dict[str, Any]:
    """``{"name", "version"}`` for a span: a :class:`PromptVersion`, ``"name@3"`` or a mapping
    with ``name`` and ``version``. Labels are not resolved here (tracing never waits for the
    engine): resolve them with :func:`get` first."""
    if isinstance(prompt, PromptVersion):
        return {"name": prompt.name, "version": prompt.version}
    if isinstance(prompt, Mapping) and "name" in prompt and "version" in prompt:
        return {"name": str(prompt["name"]), "version": int(prompt["version"])}
    if isinstance(prompt, str):
        name, _, at = prompt.partition("@")
        if name and at.isdigit() and int(at) >= 1:
            return {"name": name, "version": int(at)}
    raise ValueError(
        f"a span names a prompt version: a PromptVersion, 'name@3' or {{'name', 'version'}}, not {prompt!r}"
    )
