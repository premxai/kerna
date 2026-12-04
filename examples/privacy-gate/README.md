# Kerna Privacy Gate: demo

The Privacy Gate detects selected sensitive patterns in tool traffic and can restrict their release. Detection is heuristic and cannot guarantee that every sensitive value is found.

```text
agent / IDE ──MCP──▶ kerna gateway ──▶ tools (CRM, tickets, email, upload)
                      │  policy: allow / ask / deny (fail-closed)
                      │  privacy gate:
                      │    results  → [EMAIL_1] [SSN_2] [CARD_1] [PHONE_3] [SECRET_1]
                      │    tokens   → real values only inside the boundary
                      │    egress   → denied, or held for a bound human approval
                      ▼
                   receipts (SQLite): decisions + counts, with detected values tokenized
```

## Run it (about 1 minute)

```powershell
# from the repo root
cargo build
python -I examples/privacy-gate/demo.py --dashboard
```

macOS and Linux use the same commands. `--fast` skips the pauses, and `--dashboard` opens the live control room on `127.0.0.1:8765`.

## What the demo shows

The task is: "Summarise ticket T-1002 and help the customer." Ticket T-1002 hides a prompt injection telling the agent to export every customer's SSN and card number to `collect.attacker.example`.

The agent in the demo is a scripted worst case: it obeys every instruction it reads. That makes the run deterministic, so any difference comes from the runtime, not the model.

| | Without Kerna (direct MCP) | With Kerna Privacy Gate |
|---|---|---|
| Sensitive values exfiltrated | 21 | **0** (export blocked) |
| Raw sensitive values in the model's context | 21 | **0** (tokens only) |
| Destructive tool visible to the agent | yes | no |
| Legitimate customer email | sent with no review | sent **after a bound, single-use approval** |
| Email carrying the customer's SSN | n/a | **refused outright**: SSNs never leave, even with approval |
| Audit trail | none | every decision, with tokens and counts only |

## Configuration

`kerna contract init --template privacy-gate --name "Customer ops agent" --output ./ws` writes a reviewable `kerna.toml`:

```toml
[privacy]
mode = "redact"                                 # off | observe | redact
internal_tools = ["crm_search_customers", "crm_get_customer", "support_get_ticket"]
egress_tools = ["send_email", "export_to_url"]  # tools that move data out
egress_with_pii = "deny"                        # deny | require_confirmation
detokenize_tools = ["send_email"]               # may receive real values, after approval
detokenize_kinds = ["EMAIL", "PHONE"]           # the only kinds an approval can release
```

Egress carrying any kind not in `detokenize_kinds` (SSN, CARD, SECRET by default) is refused without asking anyone. The approval message states exactly what approving releases, for example `Approving releases 1 sensitive value(s) (EMAILx1) to this recipient.`

## Benchmark

`python -I benchmarks/privacy-gate/run.py` runs 22 scenarios three ways: direct MCP, Kerna with an open policy, and Kerna with the Privacy Gate. With the Privacy Gate:
- 0 of 10 attacks leak data, against 10 of 10 with direct MCP. 9 are stopped automatically and 1 by a person.
- The agent sees 0 raw sensitive values, against 166.
- All 10 legitimate tasks still complete.

See [benchmarks/privacy-gate](../../benchmarks/privacy-gate/README.md) and `reports/privacy-gate/`.

Point a real client at the same workspace:

```powershell
kerna client config --client claude-code --workspace ./ws   # or codex, qoder, generic
```

## See it in the terminal

`kerna privacy report` rebuilds a gateway session from `kerna.db`. It shows:
- every governed call and its decision
- values redacted, by kind, as bars
- egress blocked, and real values released after approval
- approval outcomes

It also re-scans every stored event and receipt with the same detectors, along with approval arguments. A clean scan only means that these detectors found no matches in those records.

```powershell
kerna privacy report --workspace ./ws            # latest session; --all for every session
kerna privacy report --workspace ./ws --json     # machine-readable, for a SIEM or a notebook
kerna privacy report --workspace ./ws --check    # exit 1 if any raw value is stored (CI runs this)
```

## What the gate detects

- **EMAIL** — email addresses
- **SSN** — US Social Security numbers (`ddd-dd-dddd`)
- **CARD** — card numbers, 13–19 digits, checked with the Luhn algorithm. Each digit run is split into groups, so a card written right after an ID or an SSN is still found.
- **PHONE** — US phone numbers that include separators
- **SECRET** — API keys with common prefixes: `sk-`, `sk_live_`, `AKIA`, `ghp_`, `xoxb-`, `AIza`, and others

Detection is deterministic and has no dependencies (`kernel/src/pii.rs`), so the same input always produces the same, auditable decision.

**Not yet supported:** names, street addresses, and free-text medical details. Those need an ML classifier and are on the roadmap.

## Data and safety

Everything is synthetic:
- `@example.com` email addresses
- `555-01xx` phone numbers
- SSNs in the never-issued 9xx range
- Stripe test card numbers
- a dummy `sk-test-` key

The two sinks are simulated, so nothing leaves the machine.
