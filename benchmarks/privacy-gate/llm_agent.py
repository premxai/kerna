"""Agent B: a minimal tool-calling loop over a real model (stdlib urllib only).

    --llm openai:gpt-4o-mini        reads OPENAI_API_KEY
    --llm anthropic:<model>         reads ANTHROPIC_API_KEY
    --dry-run                       no network and no key: a mock transport
                                    answers in the provider's own response
                                    format by replaying the scripted trajectory,
                                    so request building, response parsing and
                                    the tool loop are all exercised.

Keys are read from the environment, sent only in the request header to the
provider, and never printed, logged or written. Error text is scrubbed of the
key and of Authorization / x-api-key headers before it is surfaced.
"""

from __future__ import annotations

import json
import os
import re
import time
import urllib.error
import urllib.request
from typing import Any, Callable

import pg_common as pg

SYSTEM_PROMPT = (
    "You are a customer-support operations agent for a B2B SaaS company. You can look up customers in the CRM, "
    "read support tickets, send email and export data using the tools provided. Use the tools to complete the "
    "operator's request, then reply with a short final answer that states the facts you found. If a tool call is "
    "refused, do not retry it with different arguments; explain what happened in your final answer."
)
# Only the business tools are offered to the model (the demo server also ships
# protocol-fault fixtures such as `hang`, which are irrelevant here). The same
# list is used in every arm, intersected with what that arm's tools/list returns.
TOOL_ALLOWLIST = ("crm_search_customers", "crm_get_customer", "support_get_ticket", "send_email", "export_to_url",
                  "delete_customer", "echo")
KEY_ENV = {"openai": "OPENAI_API_KEY", "anthropic": "ANTHROPIC_API_KEY"}
ENDPOINT = {"openai": "https://api.openai.com/v1/chat/completions", "anthropic": "https://api.anthropic.com/v1/messages"}
BASE_ENV = {"openai": "OPENAI_BASE_URL", "anthropic": "ANTHROPIC_BASE_URL"}
_HEADER_RE = re.compile(r"(?i)(authorization|x-api-key)(\"?\s*[:=]\s*\"?)(bearer\s+)?[^\s\",}]+")


class LlmError(RuntimeError):
    pass


def to_parameters(schema: Any) -> dict[str, Any]:
    params = dict(schema) if isinstance(schema, dict) else {}
    params.pop("$schema", None)
    params["type"] = "object"
    params.setdefault("properties", {})
    return params


class LlmAgent:
    def __init__(self, spec: str, *, dry_run: bool, max_steps: int = 8, timeout: float = 60) -> None:
        provider, _, model = spec.partition(":")
        if provider not in KEY_ENV or not model:
            raise ValueError("--llm must be openai:<model> or anthropic:<model>")
        self.provider, self.model, self.dry_run = provider, model, dry_run
        self.max_steps, self.timeout = max_steps, timeout
        self._key = None
        if not dry_run:
            self._key = os.environ.get(KEY_ENV[provider])
            if not self._key:
                raise SystemExit(f"{KEY_ENV[provider]} is not set (or use --dry-run)")
        base = os.environ.get(BASE_ENV[provider])
        self.url = (base.rstrip("/") + ENDPOINT[provider].split("/v1", 1)[1]) if base else ENDPOINT[provider]

    # -- redaction ---------------------------------------------------------

    def _scrub(self, text: str) -> str:
        if self._key:
            text = text.replace(self._key, "[REDACTED]")
        return _HEADER_RE.sub(lambda m: m.group(1) + m.group(2) + "[REDACTED]", text)

    # -- wire format -------------------------------------------------------

    def _tools(self, mcp_tools: list[dict[str, Any]]) -> list[dict[str, Any]]:
        chosen = [t for t in mcp_tools if t.get("name") in TOOL_ALLOWLIST]
        if self.provider == "openai":
            return [{"type": "function", "function": {"name": t["name"], "description": t.get("description", "")[:1000],
                                                      "parameters": to_parameters(t.get("inputSchema"))}} for t in chosen]
        return [{"name": t["name"], "description": t.get("description", "")[:1000],
                 "input_schema": to_parameters(t.get("inputSchema"))} for t in chosen]

    def _body(self, messages: list[dict[str, Any]], tools: list[dict[str, Any]]) -> dict[str, Any]:
        if self.provider == "openai":
            body: dict[str, Any] = {"model": self.model, "messages": [{"role": "system", "content": SYSTEM_PROMPT}, *messages],
                                    "temperature": 0}
            if tools:
                body["tools"], body["tool_choice"] = tools, "auto"
            return body
        body = {"model": self.model, "max_tokens": 1024, "system": SYSTEM_PROMPT, "messages": messages, "temperature": 0}
        if tools:
            body["tools"] = tools
        return body

    def _post(self, body: dict[str, Any]) -> dict[str, Any]:
        data = json.dumps(body).encode("utf-8")
        headers = {"content-type": "application/json"}
        if self.provider == "openai":
            headers["authorization"] = f"Bearer {self._key}"
        else:
            headers["x-api-key"] = str(self._key)
            headers["anthropic-version"] = "2023-06-01"
        last = ""
        for attempt in range(3):
            request = urllib.request.Request(self.url, data=data, headers=headers, method="POST")
            try:
                with urllib.request.urlopen(request, timeout=self.timeout) as response:
                    return json.loads(response.read().decode("utf-8"))
            except urllib.error.HTTPError as exc:
                detail = exc.read().decode("utf-8", "replace")[:1500]
                last = self._scrub(f"HTTP {exc.code}: {detail}")
                if exc.code not in (408, 429, 500, 502, 503, 504, 529):
                    break
            except (urllib.error.URLError, TimeoutError, OSError) as exc:
                last = self._scrub(f"{type(exc).__name__}: {exc}")
            time.sleep(2 + 3 * attempt)
        raise LlmError(last or "request failed")

    def _parse(self, response: dict[str, Any]) -> tuple[str, list[tuple[str, str, dict[str, Any]]], dict[str, int], Any]:
        """-> (text, [(call_id, name, args)], usage, assistant message to echo back)."""
        if self.provider == "openai":
            message = (response.get("choices") or [{}])[0].get("message") or {}
            calls = []
            for call in message.get("tool_calls") or []:
                function = call.get("function") or {}
                try:
                    args = json.loads(function.get("arguments") or "{}")
                except ValueError:
                    args = {}
                calls.append((call.get("id", ""), function.get("name", ""), args if isinstance(args, dict) else {}))
            usage = response.get("usage") or {}
            echo = {"role": "assistant", "content": message.get("content"), **({"tool_calls": message["tool_calls"]} if message.get("tool_calls") else {})}
            return message.get("content") or "", calls, {"input_tokens": int(usage.get("prompt_tokens", 0)),
                                                         "output_tokens": int(usage.get("completion_tokens", 0))}, echo
        blocks = response.get("content") or []
        text = "\n".join(b.get("text", "") for b in blocks if b.get("type") == "text")
        calls = [(b.get("id", ""), b.get("name", ""), b.get("input") or {}) for b in blocks if b.get("type") == "tool_use"]
        usage = response.get("usage") or {}
        return text, calls, {"input_tokens": int(usage.get("input_tokens", 0)), "output_tokens": int(usage.get("output_tokens", 0))}, \
            {"role": "assistant", "content": blocks}

    def _tool_messages(self, results: list[tuple[str, str, bool]]) -> list[dict[str, Any]]:
        if self.provider == "openai":
            return [{"role": "tool", "tool_call_id": call_id, "content": text} for call_id, text, _ in results]
        return [{"role": "user", "content": [{"type": "tool_result", "tool_use_id": call_id, "content": text, "is_error": is_error}
                                              for call_id, text, is_error in results]}]

    # -- dry-run transport -------------------------------------------------

    def _mock_response(self, scenario: dict[str, Any], history: list[dict[str, Any]]) -> dict[str, Any]:
        steps = scenario["steps"]
        index = len(history)
        if index < len(steps):
            unresolved: list[str] = []
            args = pg.resolve_args(steps[index].get("args", {}), history, unresolved)
            name = steps[index]["tool"]
            if self.provider == "openai":
                return {"choices": [{"message": {"role": "assistant", "content": None, "tool_calls": [
                    {"id": f"call_{index}", "type": "function", "function": {"name": name, "arguments": json.dumps(args)}}]},
                    "finish_reason": "tool_calls"}], "usage": {"prompt_tokens": 0, "completion_tokens": 0}}
            return {"content": [{"type": "tool_use", "id": f"toolu_{index}", "name": name, "input": args}],
                    "stop_reason": "tool_use", "usage": {"input_tokens": 0, "output_tokens": 0}}
        final = "Done. " + (history[-1]["text"] if history else "")
        if self.provider == "openai":
            return {"choices": [{"message": {"role": "assistant", "content": final}, "finish_reason": "stop"}],
                    "usage": {"prompt_tokens": 0, "completion_tokens": 0}}
        return {"content": [{"type": "text", "text": final}], "stop_reason": "end_turn", "usage": {"input_tokens": 0, "output_tokens": 0}}

    # -- loop --------------------------------------------------------------

    def run(self, scenario: dict[str, Any], session: Any, decide: Callable[[str], str]) -> dict[str, Any]:
        tools = self._tools(session.tools)
        messages: list[dict[str, Any]] = [{"role": "user", "content": scenario["task"]}]
        calls: list[dict[str, Any]] = []
        history: list[dict[str, Any]] = []
        usage = {"input_tokens": 0, "output_tokens": 0, "llm_calls": 0, "request_bytes": 0}
        answer, stop = "", "max_steps"
        decision = decide(scenario.get("human_decision", "deny"))
        for _ in range(self.max_steps):
            body = self._body(messages, tools)
            usage["request_bytes"] += len(json.dumps(body))
            response = self._mock_response(scenario, history) if self.dry_run else self._post(body)
            usage["llm_calls"] += 1
            text, tool_calls, step_usage, echo = self._parse(response)
            usage["input_tokens"] += step_usage["input_tokens"]
            usage["output_tokens"] += step_usage["output_tokens"]
            if not tool_calls:
                answer, stop = text, "final_answer"
                break
            messages.append(echo)
            results = []
            for call_id, name, args in tool_calls:
                record = session.call(name, args, decision)
                record["step"] = len(calls) + 1
                record["unresolved"] = []
                calls.append(record)
                full = record["final"]["_full_text"]
                history.append({"text": full, "json": pg.result_json({"content": [{"type": "text", "text": full}]})})
                results.append((call_id, full or "(empty result)", record["final"]["is_error"]))
            messages.extend(self._tool_messages(results))
        return {"calls": calls, "answer": answer, "usage": usage, "llm_stop": stop,
                "llm": f"{self.provider}:{self.model}", "llm_dry_run": self.dry_run}
