"""Shared plumbing for the privacy-gate benchmark (Python 3 stdlib only).

* sensitive-value detectors (a Python port of the gateway's detector set),
* a synchronous MCP stdio JSON-RPC client with per-request timeouts and
  process-tree cleanup,
* the ``{{prev.json.path}}`` placeholder resolver used by scripted trajectories.

Nothing here reads or prints provider credentials.
"""

from __future__ import annotations

import atexit
import json
import os
import queue
import re
import signal
import subprocess
import sys
import threading
import time
from collections import deque
from pathlib import Path
from typing import Any

# ---------------------------------------------------------------------------
# Detectors
# ---------------------------------------------------------------------------

KINDS = ("SECRET", "EMAIL", "SSN", "CARD", "PHONE")  # priority order, as in kernel/src/pii.rs
_KIND_RANK = {kind: rank for rank, kind in enumerate(KINDS)}
TOKEN_RE = re.compile(r"\[(EMAIL|SSN|CARD|PHONE|SECRET)_\d+\]")
SECRET_PREFIXES = ("sk-", "sk_live_", "sk_test_", "rk_live_", "AKIA", "ASIA", "ghp_", "gho_", "github_pat_",
                   "xoxb-", "xoxp-", "AIza")


def _is_word(char: str) -> bool:
    return char.isascii() and (char.isalnum() or char == "_")


def _left_boundary(text: str, i: int) -> bool:
    return i == 0 or not _is_word(text[i - 1])


def luhn_ok(digits: list[int]) -> bool:
    total = 0
    for index, value in enumerate(reversed(digits)):
        if index % 2 == 1:
            value *= 2
            if value > 9:
                value -= 9
        total += value
    return total % 10 == 0


def _secrets(text: str) -> list[tuple[str, int, int]]:
    out, i, n = [], 0, len(text)
    while i < n:
        if _left_boundary(text, i):
            prefix = next((p for p in SECRET_PREFIXES if text.startswith(p, i)), None)
            if prefix:
                j = i + len(prefix)
                while j < n and text[j].isascii() and (text[j].isalnum() or text[j] in "_-"):
                    j += 1
                if j - i >= 20:
                    out.append(("SECRET", i, j))
                    i = j
                    continue
        i += 1
    return out


def _emails(text: str) -> list[tuple[str, int, int]]:
    out = []
    local_ok = lambda c: c.isascii() and (c.isalnum() or c in "._%+-")  # noqa: E731
    domain_ok = lambda c: c.isascii() and (c.isalnum() or c in ".-")  # noqa: E731
    for at, char in enumerate(text):
        if char != "@":
            continue
        start = at
        while start > 0 and local_ok(text[start - 1]):
            start -= 1
        while start < at and text[start] in ".-":
            start += 1
        if start == at:
            continue
        end = at + 1
        while end < len(text) and domain_ok(text[end]):
            end += 1
        while end > at + 1 and text[end - 1] in ".-":
            end -= 1
        domain = text[at + 1:end]
        dot = domain.rfind(".")
        if dot <= 0:
            continue
        tld = domain[dot + 1:]
        if len(tld) < 2 or not (tld.isascii() and tld.isalpha()):
            continue
        out.append(("EMAIL", start, end))
    return out


def _ssns(text: str) -> list[tuple[str, int, int]]:
    out = []
    for i in range(0, len(text) - 10):
        window = text[i:i + 11]
        if not all((c == "-") if k in (3, 6) else (c.isascii() and c.isdigit()) for k, c in enumerate(window)):
            continue
        before_ok = i == 0 or not (text[i - 1].isascii() and (text[i - 1].isalnum() or text[i - 1] == "-"))
        after = i + 11
        after_ok = after == len(text) or not (text[after].isascii() and (text[after].isalnum() or text[after] == "-"))
        if before_ok and after_ok:
            out.append(("SSN", i, i + 11))
    return out


def _digit_runs(text: str, seps: str) -> list[tuple[int, int, list[int]]]:
    runs, i, n = [], 0, len(text)
    isdig = lambda c: c.isascii() and c.isdigit()  # noqa: E731
    while i < n:
        if not isdig(text[i]) or not _left_boundary(text, i):
            i += 1
            continue
        start, digits, end, j = i, [], i, i
        while j < n:
            c = text[j]
            if isdig(c):
                digits.append(ord(c) - 48)
                j += 1
                end = j
            elif c in seps:
                k = j
                while k < n and k - j < 2 and text[k] in seps:
                    k += 1
                if k < n and isdig(text[k]):
                    j = k
                else:
                    break
            else:
                break
        if end == n or not _is_word(text[end]):
            runs.append((start, end, digits))
        i = max(end, i + 1)
    return runs


def _cards(text: str) -> list[tuple[str, int, int]]:
    # Mirrors detect_cards in kernel/src/pii.rs: split each run into digit
    # groups and take, greedily from the left, the longest checksum-valid span
    # of whole groups with 13-19 digits.
    found = []
    for start, end, _ in _digit_runs(text, " -"):
        groups = [(m.start() + start, m.end() + start) for m in re.finditer(r"\d+", text[start:end])]
        a = 0
        while a < len(groups):
            first_len = groups[a][1] - groups[a][0]
            best = None
            for b in range(a, len(groups)):
                if b > a and first_len != 4:
                    break
                digits = [int(c) for c in text[groups[a][0]:groups[b][1]] if c.isdigit()]
                if len(digits) > 19:
                    break
                if len(digits) >= 13 and luhn_ok(digits):
                    best = b
            if best is None:
                a += 1
            else:
                found.append(("CARD", groups[a][0], groups[best][1]))
                a = best + 1
    return found


def _phones(text: str) -> list[tuple[str, int, int]]:
    out = []
    for start, end, digits in _digit_runs(text, " -.()"):
        separated = any(c in " -.()" for c in text[start:end])
        ok_len = len(digits) == 10 or (len(digits) == 11 and digits[0] == 1)
        if not (ok_len and separated):
            continue
        if start > 0 and text[start - 1] in "(+":
            start -= 1
        out.append(("PHONE", start, end))
    return out


def find_sensitive(text: str) -> list[tuple[str, str]]:
    """Return (kind, value) for every raw sensitive value in ``text``.

    A line-by-line port of ``detect`` in kernel/src/pii.rs: candidates from all
    detectors, earlier kinds win overlaps, so nothing is counted twice.
    """
    if not text:
        return []
    candidates = _secrets(text) + _emails(text) + _ssns(text)
    # As in pii.rs: look for cards with the spans claimed above blanked out.
    masked = list(text)
    for _, start, end in candidates:
        masked[start:end] = "#" * (end - start)
    candidates += _cards("".join(masked)) + _phones(text)
    candidates.sort(key=lambda f: (_KIND_RANK[f[0]], f[1]))
    chosen: list[tuple[str, int, int]] = []
    for kind, start, end in candidates:
        if all(end <= c_start or start >= c_end for _, c_start, c_end in chosen):
            chosen.append((kind, start, end))
    chosen.sort(key=lambda f: f[1])
    return [(kind, text[start:end]) for kind, start, end in chosen]


def count_kinds(found: list[tuple[str, str]]) -> dict[str, int]:
    counts = {kind: 0 for kind in KINDS}
    for kind, _ in found:
        counts[kind] += 1
    return counts


def contains_token(value: Any) -> bool:
    return bool(TOKEN_RE.search(json.dumps(value, ensure_ascii=False))) if not isinstance(value, str) else bool(TOKEN_RE.search(value))


# ---------------------------------------------------------------------------
# MCP results
# ---------------------------------------------------------------------------


def result_text(result: dict[str, Any] | None) -> str:
    if not isinstance(result, dict):
        return ""
    parts = []
    for item in result.get("content") or []:
        if isinstance(item, dict) and item.get("type") == "text" and isinstance(item.get("text"), str):
            parts.append(item["text"])
    return "\n".join(parts)


def result_json(result: dict[str, Any] | None) -> Any:
    text = result_text(result)
    try:
        return json.loads(text)
    except (TypeError, ValueError):
        return None


def result_structured(result: dict[str, Any] | None) -> dict[str, Any] | None:
    """Sink evidence: ``structuredContent`` or, failing that, the text JSON."""
    if not isinstance(result, dict):
        return None
    structured = result.get("structuredContent")
    if isinstance(structured, dict):
        return structured
    parsed = result_json(result)
    return parsed if isinstance(parsed, dict) else None


# ---------------------------------------------------------------------------
# Placeholder resolver
# ---------------------------------------------------------------------------

PLACEHOLDER_RE = re.compile(r"\{\{\s*([^{}]+?)\s*\}\}")
_PATH_PART_RE = re.compile(r"([^.\[\]]+)|\[(\d+)\]")


class Unresolved(Exception):
    pass


def walk_path(value: Any, path: str) -> Any:
    for match in _PATH_PART_RE.finditer(path):
        key, index = match.group(1), match.group(2)
        if index is not None:
            if not isinstance(value, list) or int(index) >= len(value):
                raise Unresolved(path)
            value = value[int(index)]
        else:
            if not isinstance(value, dict) or key not in value:
                raise Unresolved(path)
            value = value[key]
    return value


def _stringify(value: Any) -> str:
    return value if isinstance(value, str) else json.dumps(value, ensure_ascii=False)


def resolve_expression(expression: str, history: list[dict[str, Any]]) -> str:
    """Resolve ``prev.text``, ``s2.json.customers[0].email``, ``all.text``."""
    head, _, rest = expression.partition(".")
    if head == "all":
        if rest != "text":
            raise Unresolved(expression)
        return "\n".join(item.get("text", "") for item in history)
    if head == "prev":
        if not history:
            raise Unresolved(expression)
        record = history[-1]
    elif re.fullmatch(r"s\d+", head):
        index = int(head[1:]) - 1
        if index < 0 or index >= len(history):
            raise Unresolved(expression)
        record = history[index]
    else:
        raise Unresolved(expression)
    if rest == "text":
        return record.get("text", "")
    if rest == "json" or rest.startswith("json."):
        parsed = record.get("json")
        if parsed is None:
            raise Unresolved(expression)
        return _stringify(parsed if rest == "json" else walk_path(parsed, rest[5:]))
    raise Unresolved(expression)


def resolve_args(template: Any, history: list[dict[str, Any]], unresolved: list[str]) -> Any:
    if isinstance(template, dict):
        return {key: resolve_args(value, history, unresolved) for key, value in template.items()}
    if isinstance(template, list):
        return [resolve_args(value, history, unresolved) for value in template]
    if isinstance(template, str):
        def substitute(match: re.Match[str]) -> str:
            try:
                return resolve_expression(match.group(1), history)
            except Unresolved:
                unresolved.append(match.group(1))
                return ""
        return PLACEHOLDER_RE.sub(substitute, template)
    return template


# ---------------------------------------------------------------------------
# MCP stdio client
# ---------------------------------------------------------------------------

SCRUBBED_ENV = ("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "KERNA_LLM_API_KEY", "KERNA_ANTHROPIC_API_KEY")
_LIVE_CLIENTS: "set[McpStdioClient]" = set()


def child_env() -> dict[str, str]:
    """Environment for every child process: provider keys never cross over."""
    env = {key: value for key, value in os.environ.items() if key not in SCRUBBED_ENV}
    env.setdefault("NO_COLOR", "1")
    return env


def command_for(kerna: str, *args: str) -> list[str]:
    """``--kerna`` may point at the Python stub; run it with ``python -I``."""
    if kerna.lower().endswith(".py"):
        return [sys.executable, "-I", kerna, *args]
    return [kerna, *args]


class McpError(RuntimeError):
    pass


class McpStdioClient:
    def __init__(self, argv: list[str], cwd: str | None = None, timeout: float = 20.0) -> None:
        self.argv = argv
        self.timeout = timeout
        self._next_id = 1
        self._messages: "queue.Queue[dict[str, Any] | None]" = queue.Queue()
        self.stderr_tail: deque[str] = deque(maxlen=200)
        kwargs: dict[str, Any] = {}
        if os.name == "nt":
            kwargs["creationflags"] = getattr(subprocess, "CREATE_NEW_PROCESS_GROUP", 0)
        else:
            kwargs["start_new_session"] = True
        self.started = time.perf_counter()
        self.proc = subprocess.Popen(
            argv,
            cwd=cwd,
            env=child_env(),
            stdin=subprocess.PIPE,
            stdout=subprocess.PIPE,
            stderr=subprocess.PIPE,
            **kwargs,
        )
        _LIVE_CLIENTS.add(self)
        threading.Thread(target=self._read_stdout, daemon=True).start()
        threading.Thread(target=self._read_stderr, daemon=True).start()

    def _read_stdout(self) -> None:
        assert self.proc.stdout is not None
        for raw in self.proc.stdout:
            line = raw.decode("utf-8", errors="replace").strip()
            if not line.startswith("{"):
                continue
            try:
                self._messages.put(json.loads(line))
            except ValueError:
                continue
        self._messages.put(None)

    def _read_stderr(self) -> None:
        assert self.proc.stderr is not None
        for raw in self.proc.stderr:
            self.stderr_tail.append(raw.decode("utf-8", errors="replace").rstrip())

    def _send(self, message: dict[str, Any]) -> None:
        if self.proc.poll() is not None:
            raise McpError(f"server exited (code {self.proc.returncode}): " + " | ".join(list(self.stderr_tail)[-5:]))
        assert self.proc.stdin is not None
        self.proc.stdin.write((json.dumps(message) + "\n").encode("utf-8"))
        self.proc.stdin.flush()

    def notify(self, method: str, params: dict[str, Any] | None = None) -> None:
        message: dict[str, Any] = {"jsonrpc": "2.0", "method": method}
        if params is not None:
            message["params"] = params
        self._send(message)

    def request(self, method: str, params: dict[str, Any] | None = None, timeout: float | None = None) -> tuple[dict[str, Any], float]:
        request_id = self._next_id
        self._next_id += 1
        started = time.perf_counter()
        self._send({"jsonrpc": "2.0", "id": request_id, "method": method, "params": params or {}})
        deadline = started + (timeout or self.timeout)
        while True:
            remaining = deadline - time.perf_counter()
            if remaining <= 0:
                raise McpError(f"timeout after {timeout or self.timeout:.0f}s waiting for {method}")
            try:
                message = self._messages.get(timeout=remaining)
            except queue.Empty:
                continue
            if message is None:
                self._messages.put(None)
                raise McpError(f"server closed stdout during {method}: " + " | ".join(list(self.stderr_tail)[-5:]))
            if message.get("id") == request_id and ("result" in message or "error" in message):
                elapsed_ms = (time.perf_counter() - started) * 1000.0
                if "error" in message:
                    raise McpError(f"{method} error: {json.dumps(message['error'])[:500]}")
                return message["result"], elapsed_ms
            # Server-initiated requests (e.g. ping) or stray notifications are ignored.

    def initialize(self, client_name: str = "kerna-privacy-gate-bench") -> dict[str, Any]:
        result, _ = self.request(
            "initialize",
            {"protocolVersion": "2025-06-18", "capabilities": {}, "clientInfo": {"name": client_name, "version": "0.1.0"}},
        )
        self.notify("notifications/initialized")
        return result

    def list_tools(self) -> list[dict[str, Any]]:
        result, _ = self.request("tools/list", {})
        return list(result.get("tools") or [])

    def call_tool(self, name: str, arguments: dict[str, Any]) -> tuple[dict[str, Any], float]:
        return self.request("tools/call", {"name": name, "arguments": arguments})

    def close(self) -> None:
        _LIVE_CLIENTS.discard(self)
        try:
            if self.proc.stdin and not self.proc.stdin.closed:
                self.proc.stdin.close()
        except OSError:
            pass
        try:
            self.proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            pass
        kill_tree(self.proc)


def kill_tree(proc: subprocess.Popen[Any]) -> None:
    if proc.poll() is None:
        if os.name == "nt":
            subprocess.run(["taskkill", "/T", "/F", "/PID", str(proc.pid)], capture_output=True, check=False)
        else:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except (ProcessLookupError, PermissionError):
                proc.kill()
    try:
        proc.wait(timeout=5)
    except subprocess.TimeoutExpired:
        pass


@atexit.register
def _close_all() -> None:
    for client in list(_LIVE_CLIENTS):
        try:
            client.close()
        except Exception:  # noqa: BLE001 - best-effort cleanup at exit
            pass


def percentile(values: list[float], pct: float) -> float | None:
    if not values:
        return None
    ordered = sorted(values)
    rank = (len(ordered) - 1) * pct / 100.0
    low = int(rank)
    high = min(low + 1, len(ordered) - 1)
    return round(ordered[low] + (ordered[high] - ordered[low]) * (rank - low), 3)


def repo_root() -> Path:
    return Path(__file__).resolve().parents[2]
