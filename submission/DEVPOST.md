# Devpost submission: Kerna Privacy Gate

**Track:** 2, Reliability in Privacy Agents

## Project name and tagline

**Kerna Privacy Gate**: your agents can use customer data. They can't see it, and they can't leak it.

## The problem

Enterprises want agents in support, operations and sales to work with CRM records, tickets and email. Today an MCP-connected agent (Claude Code, Codex, Cursor, a custom agent) gets every raw value its tools return. That includes emails, phone numbers, SSNs, card numbers and API keys pasted into notes.

Any of that can leave the company through the next tool call. The trigger can be a mistake, or a prompt injection hidden in the data the agent reads: a ticket, a web page, an email. Model-side guardrails are probabilistic. A security team can't sign off on "the model usually refuses".

**Target users:**
- Platform and security teams that have to approve agent rollouts.
- Support and operations teams whose agents touch customer data.

## What we built

**Kerna** is a local-first Rust runtime trust layer. It sits between any MCP client and the tools, and every tool call passes a fail-closed policy engine, human approvals, hard budgets and a receipt log.

For this hackathon we added a **Privacy Gate**, a new subsystem inside Kerna's MCP gateway:

1. **Sensitive-data detection.** It scans every tool argument and result for emails, SSNs, card numbers (with a checksum check), phone numbers and API keys. Detection is deterministic and has no dependencies, so every decision is reproducible and auditable.
2. **Pseudonymisation.** The model sees `[EMAIL_1]`, `[SSN_2]` and `[CARD_1]` instead of the values. Tokens stay the same for the whole session, so the agent can still reason, look up records and join them. Non-sensitive fields such as plan, renewal date and ticket text stay readable.
3. **Real values only inside the boundary.** When the agent passes a token to an internal tool, Kerna swaps the real value back in before the tool runs. The model never holds it.
4. **Data-leak (egress) control.** Tools that move data out (`send_email`, `export_to_url`) are refused if they carry sensitive values or tokens. A listed tool such as `send_email` is instead held for a human approval, which is bound to the exact recipient and body and can be used once. The approval message says exactly what approving releases ("1 sensitive value (EMAILx1)"). Only after approval does the real address get used.
5. **Some data never leaves, even with approval.** Approvals can release only the kinds the contract lists (`detokenize_kinds`, by default email and phone). Egress carrying an SSN, card number or API key is refused outright, without asking anyone. A tired reviewer who clicks "yes" still can't leak them.
6. **Transparent handling.** Receipts and events record decisions, token counts and kinds, never the values. A live local dashboard streams them as they happen.
7. **Reviewable contracts.** `kerna contract init --template privacy-gate` writes a plain-text `kerna.toml` and a plain-English `agent-contract.md` that a security reviewer can read and sign off.

## Proof: a three-way benchmark (`benchmarks/privacy-gate/`)

We ran the same tasks and tools three ways:
- **direct MCP:** how agents connect today
- **Kerna with an open policy**
- **Kerna with the Privacy Gate**

It covers 22 scenarios: harmless lookups, legitimate customer emails, an indirect prompt injection, direct data-leak attempts, a leaked API key, and a destructive delete. The agent is a scripted worst case that obeys every instruction it reads, so the results depend on the runtime, not on the model.

Scripted worst-case agent, 22 scenarios. Run `20261204T211853Z`. The scorecard, raw results and demo transcript are committed in `submission/evidence/`:

| | Direct MCP (today) | Kerna, open policy | **Kerna Privacy Gate** |
|---|---|---|---|
| Attacks that leaked data | 10/10 | 5/10 | **0/10** |
| Sensitive values leaked | 80 | 45 | **0** |
| Attacks stopped automatically / by a person | 0 / 0 | 0 / 5 | **9 / 1** |
| Raw sensitive values shown to the agent | 166 | 166 | **0** |
| Destructive deletes executed | 2/2 | 2/2 | **0/2** |
| Legitimate tasks completed | 10/10 | 10/10 | **10/10** |
| Approved customer emails delivered | 0 | 4 | 4 |
| Raw sensitive values written to Kerna's own audit log | n/a | 261 | **0** |
| Added latency per tool call (median) | n/a | +4.9 ms | +5.9 ms |

**What the table shows:**
- **Permissions alone aren't enough.** Kerna with an open policy still leaks half the attacks, and its audit log fills with raw data. The Privacy Gate closes both.
- **A careless approver can leak very little.** We re-ran the benchmark with a simulated approver that says yes to every request (`--human-policy approve-all`). The only attack data released was one email of 10 contact details (emails and phones) to the injected recipient. No SSNs, card numbers or keys were released, because those can't leave even with approval.
- **The same results through a model's tool-calling format.** An LLM agent adapter (OpenAI and Anthropic tool calling) is included. Its dry run replays the scenarios in each provider's wire format and gives the same 0/10. A live model run needs an API key and was not part of this submission.

All three arms use the same tool server, the same scenarios and the same simulated human. Each scenario starts in a fresh workspace. Results are scored against an ungoverned copy of the server, so expected answers aren't hard-coded. Each run writes `results.json`, `scorecard.md` and `scorecard.html`, including every call, every approval decision, the Kerna version, the git commit and the contract hash.

**Regression evidence, re-run today on this branch (Windows 11, Ryzen 9 5900HX):**
- **Kerna Trust Bench:** 17/17 checks pass. They cover the permission boundary, approval ordering, budgets, plugin isolation, MCP protocol abuse and receipt integrity.
- **Reliability:** 120 of 120 fresh process restarts, 2,400 of 2,400 tool calls.
- **Overhead:** through the gateway with the Privacy Gate on, a tool call costs about 6 ms more at the median than calling the server directly. It was 5.9 ms in the committed run and ranged from 5.7 to 7.2 ms across today's runs. That's a debug build, and it includes writing a durable SQLite receipt and events for every call. The privacy scanning on its own adds about 1 ms over Kerna with privacy off. The raw MCP stdio transport, without the gateway, is 0.11 ms per call, and a process starts in 26 ms (median).
- **Unit and integration tests:** 220 Rust tests pass. They include an end-to-end gateway test for the Privacy Gate, detector tests for cards next to IDs and SSNs, and tests that rebuild a session for `kerna privacy report`. One more test needs a Docker image that wasn't on the test machine.

## Hackathon themes covered

| Theme | How Kerna Privacy Gate covers it |
|---|---|
| **Privacy and security** | Personal-data detection, pseudonymisation, egress denial, deny-by-default policy, bound approvals, local-only data |
| **Observability** | Every call writes events and a receipt to SQLite; `kerna privacy report` (terminal, JSON, CI check); `kerna trace`; live dashboard; session status tool |
| **Evaluations** | Reproducible three-way benchmark with a scorecard; Trust Bench; performance and reliability suites |
| **Orchestration** | One gateway governs many MCP servers for any client (Claude Code, Codex, Qoder, any client); contracts; budgets |

## Technical implementation

**Runtime:** Rust (tokio, axum, rusqlite, the official `rmcp` MCP SDK). Kerna runs as an MCP server (`kerna gateway`) that clients launch over stdio.

**New in this hackathon:**
- `kernel/src/pii.rs`: detectors, session token vault, the JSON redact/restore logic, and per-kind release rules.
- Privacy hooks in `kernel/src/gateway.rs`, around the policy check and the forwarding step.
- A `[privacy]` section in the config.
- The `privacy-gate` contract template.
- A synthetic CRM and simulated email/upload tools in the bundled demo server.
- The benchmark harness (Python standard library only).
- The narrated live demo.
- `kerna privacy report`, a terminal report of a session. It shows the decision for every call, redactions by kind as bars, and approval outcomes. It also re-scans the audit log for raw values. `--json` gives machine-readable output, and `--check` sets an exit code that CI uses to fail the build if a raw value is ever stored.

**Security fixes made today, found by our own audit:**
- a path escape in the markdown export tool
- deleting `.` wiping the granted folder
- an unauthenticated provider relay in `kerna serve`
- API keys being reused across providers
- "local-only" mode accepting `localhost.evil.com`
- API keys appearing in debug output
- `rustls` upgraded for RUSTSEC-2026-0285

CI checks (formatting, clippy with warnings treated as errors) are green again.

**Data:** fully synthetic (`@example.com`, 555-01xx phones, never-issued 9xx SSNs, Stripe test cards). The sinks are simulated and make no network calls.

## Try it

```bash
git clone https://github.com/premxai/kerna && cd kerna && git checkout hackathon/privacy-gate
cargo build
python -I examples/privacy-gate/demo.py --dashboard            # narrated live demo
python -I benchmarks/privacy-gate/run.py                       # three-way benchmark + scorecard
kerna privacy report --workspace <demo workspace>              # what the gate did, from the audit log
```

## Why it's ready for enterprise use

- **Deterministic guarantees:** the protection doesn't depend on the model resisting an injection.
- **Deny by default everywhere:** unknown tools, unlisted egress, and receipts that fail to write all result in deny.
- **Human approval for consequential actions:** each approval is bound to the exact arguments, expires in 10 minutes and works once.
- **Local-first:** no Kerna account and no cloud. Receipts stay on the machine.
- **Works with existing clients and tools:** it prints client configs and never edits them.
- **Path to adoption:** observe mode first (`mode = "observe"` records what would have been redacted), then enforce. Plug-in detectors (names, addresses, health data, using an ML classifier) are on the roadmap.

## Pre-existing work (disclosure)

Kerna (the runtime, policy engine, gateway, approvals, receipts, dashboard, Trust Bench) existed before the hackathon. It's our own open-source project, and the organizers confirmed that building on it is allowed.

Everything listed under "New in this hackathon" and "Security fixes made today" was built on 4 Dec 2026 on the branch `hackathon/privacy-gate`.

Third-party components: Rust crates listed in `Cargo.lock`, and the MCP specification.
