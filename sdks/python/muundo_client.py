"""Muundo HTTP client for Python.

A thin, dependency-free client over the muundo analysis server. It wraps the
seven endpoints — ``health``, ``info``, ``analyze``, ``verify``,
``snapshot``, ``query`` and ``architecture`` — sends the ``X-API-Key``
header, and turns a refusal into a typed :class:`MuundoError` carrying the
server's stable ``reason`` code. Every answer is returned as parsed JSON (a
``dict``); a report's shape is versioned by its ``version`` field.

Standard library only (``urllib``), so it installs nothing::

    from muundo_client import MuundoClient
    client = MuundoClient("http://localhost:8080", api_key="...")
    report = client.analyze("/path/to/repo", languages=["python", "rust"])
    print(report["repository_name"], len(report["entities"]))
"""

from __future__ import annotations

import json
import urllib.error
import urllib.request
from typing import Any


class MuundoError(Exception):
    """A refused or failed request.

    ``status`` is the HTTP status, ``reason`` the server's stable machine code
    (e.g. ``invalid_api_key``, ``root_outside_boundary``) or ``None`` when the
    refusal carries no code, and ``message`` the human sentence.
    """

    def __init__(self, status: int, reason: str | None, message: str) -> None:
        super().__init__(f"{status} {reason or 'error'}: {message}")
        self.status = status
        self.reason = reason
        self.message = message


class MuundoClient:
    """A client for one muundo server."""

    def __init__(
        self,
        base_url: str,
        api_key: str | None = None,
        timeout: float = 60.0,
    ) -> None:
        self.base_url = base_url.rstrip("/")
        self.api_key = api_key
        self.timeout = timeout

    def health(self) -> dict[str, Any]:
        """Return the liveness probe: ``{"status": "ok", "version": ...}``."""
        return self._request("GET", "/health", body=None, authenticated=False)

    def info(self) -> dict[str, Any]:
        """Return the server's identity and the languages it can parse."""
        return self._request("GET", "/info", body=None, authenticated=False)

    def analyze(
        self,
        root: str,
        languages: list[str] | None = None,
        include_call_graph: bool = True,
        include_doc_coverage: bool = True,
    ) -> dict[str, Any]:
        """Analyse ``root`` and return the report as parsed JSON.

        ``languages`` empty or ``None`` means every supported language. Raises
        :class:`MuundoError` on any non-2xx response.
        """
        body: dict[str, Any] = {
            "root": root,
            "languages": languages or [],
            "include_call_graph": include_call_graph,
            "include_doc_coverage": include_doc_coverage,
        }
        return self._request("POST", "/analyze", body=body, authenticated=True)

    def verify(self, root: str, report: dict[str, Any]) -> dict[str, Any]:
        """Check ``report`` against the tree at ``root`` and return the verdict.

        A tree that no longer matches is an answer, not an error:
        ``verified`` is ``False``. :class:`MuundoError` means nothing was checked.
        """
        return self._request(
            "POST", "/verify", body={"root": root, "report": report}, authenticated=True
        )

    def snapshot(
        self,
        root: str,
        ref: str | None = None,
        label: str | None = None,
        revision: str | None = None,
    ) -> dict[str, Any]:
        """Analyse ``root`` and keep it in the server's store.

        Returns ``{"id", "reused", "ref", "complete"}``. ``ref`` names the
        snapshot (``"base"``, ``"head"``) so later questions can point at it.
        """
        body = _present(root=root, ref=ref, label=label, revision=revision)
        return self._request("POST", "/snapshot", body=body, authenticated=True)

    def query(
        self,
        kind: str,
        name: str | None = None,
        path: str | None = None,
        root: str | None = None,
        snapshot: str | None = None,
        depth: int | None = None,
        max_items: int | None = None,
        top: int | None = None,
        words: str | None = None,
        excerpts: bool = False,
        max_bytes: int | None = None,
        offset: int | None = None,
    ) -> dict[str, Any]:
        """Ask a stored snapshot one question, without analysing again.

        ``kind`` is ``search`` (with ``words``: every declaration whose name
        holds them), ``entity``, ``callers``, ``callees`` or ``impact`` (with ``name`` —
        ``Class.method`` is enough), ``file`` (with ``path``), ``files`` (every file read, under ``path`` when
        given), ``summary``, or
        ``freshness`` (with ``root``). ``snapshot`` defaults to ``head`` on the
        server. ``excerpts`` adds the code at each place. ``max_bytes`` keeps
        the answer within that many bytes of JSON, naming the bound it kept in
        ``fitted_to_bytes``. A cut list gives ``next_offset`` in
        ``limits.truncated``; pass it as ``offset`` for the next page.
        """
        body = _present(
            kind=kind, name=name, path=path, root=root, snapshot=snapshot,
            depth=depth, max_items=max_items, top=top, words=words,
            excerpts=excerpts or None, max_bytes=max_bytes, offset=offset,
        )
        return self._request("POST", "/query", body=body, authenticated=True)

    def architecture(
        self,
        declaration: str,
        format: str,
        snapshot: str | None = None,
        max_items: int | None = None,
        draw: str | None = None,
    ) -> dict[str, Any]:
        """Check a stored snapshot against a declared architecture.

        ``declaration`` is the declaration's text and ``format`` its language
        (``toml``, ``json``, ``yaml``, ``structurizr``, ``plantuml``,
        ``mermaid``, ``markdown``). A violated rule is an answer —
        ``verdict`` is ``"violated"`` — not an error. ``draw`` (``mermaid``,
        ``plantuml``, ``structurizr``, ``markdown``) adds ``diagram``.
        """
        body = _present(
            declaration=declaration, format=format, snapshot=snapshot,
            max_items=max_items, draw=draw,
        )
        return self._request("POST", "/architecture", body=body, authenticated=True)

    def _request(
        self,
        method: str,
        path: str,
        body: dict[str, Any] | None,
        authenticated: bool,
    ) -> dict[str, Any]:
        """Send one request and decode the JSON response, raising on failure."""
        data = json.dumps(body).encode("utf-8") if body is not None else None
        request = urllib.request.Request(self.base_url + path, data=data, method=method)
        if data is not None:
            request.add_header("Content-Type", "application/json")
        if authenticated and self.api_key is not None:
            request.add_header("X-API-Key", self.api_key)
        try:
            with urllib.request.urlopen(request, timeout=self.timeout) as response:
                return json.loads(response.read().decode("utf-8"))
        except urllib.error.HTTPError as error:
            raise _error_from_http(error) from None


def _present(**fields: Any) -> dict[str, Any]:
    """The fields that were given: the server applies its own defaults."""
    return {key: value for key, value in fields.items() if value is not None}


def _error_from_http(error: urllib.error.HTTPError) -> MuundoError:
    """Build a :class:`MuundoError` from a failed response, reading its envelope."""
    try:
        envelope = json.loads(error.read().decode("utf-8"))
    except (ValueError, OSError):
        envelope = {}
    message = envelope.get("error", error.reason or "request failed")
    return MuundoError(error.code, envelope.get("reason"), message)
