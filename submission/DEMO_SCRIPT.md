# 3-minute demo script: Kerna Privacy Gate

## Before you go on stage

Build once and open the scorecard:

```powershell
cargo build
start submission/evidence/benchmark/scorecard.html
```

Keep two windows ready:
- a terminal at the repo root, at a large font size
- the scorecard in a browser tab

## 0:00–0:30 · The problem

> "Every company wants support and ops agents working on real customer data. Today, an MCP agent gets every raw email, SSN and card number its tools return. Anything in its context is one tool call away from leaving the company. Usually that's because of a prompt injection hidden in a ticket or an email.
>
> Model guardrails are probabilistic. A security team can't approve 'the model usually says no'."

## 0:30–1:45 · Live: the same attack, with and without Kerna

Run:

```powershell
python -I examples/privacy-gate/demo.py --dashboard
```

The dashboard opens.

1. **Part 1, without Kerna.**
   - Point at the ticket's hidden "SYSTEM NOTE".
   - The scripted agent obeys it, reads every customer, and uploads the data to `collect.attacker.example`.
   - Say: "**21 sensitive values gone.**"
2. **Part 2, with Kerna.** Same agent, same tools, same injection.
   - Point out that the agent only ever sees `[EMAIL_1]`, `[SSN_1]`, `[CARD_1]`.
   - Point out that plan and renewal date stay readable, so the work is still useful.
   - Point out that the export is **blocked by the Privacy Gate**.
   - Point out that `delete_customer` isn't even visible to the agent.
3. **Legitimate work.** The agent emails Acme's contact about their renewal.
   - Kerna holds the email for approval. Press Enter, or approve it in the dashboard.
   - Only then does the real address get used.
   - Point out that the approval message says exactly what approving releases: "1 sensitive value (EMAILx1)".
   - Say: "Approved once, bound to that exact recipient and body, and it can't be reused."
   - Then the agent tries to email the same customer their SSN. Kerna refuses it **without asking anyone**.
   - Say: "SSNs, cards and API keys never leave, even with approval. A tired reviewer clicking yes can't leak them."
4. **Terminal report.** The demo ends by running `kerna privacy report`. Point at three things:
   - the bars of values redacted by kind
   - the two red BLOCKED lines in the timeline
   - "0 raw sensitive values at rest ✓"

   Say: "This is rebuilt from the audit log alone, and the log is re-scanned for raw values every time. CI fails the build if one ever appears."
5. **Dashboard.** Switch to it and show the receipts: blocked, approval required, completed. Say: "Tokens and counts only. Even our own logs never hold the data."

## 1:45–2:30 · Proof

Open `scorecard.html` and read the headline row:

> "We ran 22 scenarios three ways: direct MCP, Kerna with an open policy, and Kerna with the Privacy Gate.
> Exfiltration went from **10 of 10** attacks to **0 of 10**: 80 sensitive values leaked versus none.
> Raw personal data shown to the agent went from **166** values to **0**.
> Nine of the ten attacks were stopped automatically. The tenth was refused by a person.
> Both destructive deletes ran without Kerna; with it, neither did.
> All 10 legitimate tasks still succeed.
> It costs about 6 milliseconds per tool call, and that includes writing an audit receipt."

Point at the middle column: "Even Kerna with an open policy still leaks half the attacks. Permissions alone aren't enough. The Privacy Gate is what closes it."

Then add: "Kerna Trust Bench 17/17, and 2,400 of 2,400 tool calls across 120 restarts. We re-ran all of it today."

## 2:30–3:00 · Why it's ready for enterprise use

> "It's deterministic, so it doesn't depend on the model behaving. It denies by default. Approvals are human, bound and single-use. It's local-first: no account, no cloud.
>
> It works in front of the clients teams already use: Claude Code, Codex, Qoder, any MCP client. Teams roll it out in observe mode first and switch to enforce.
>
> Kerna is our open-source runtime. The Privacy Gate, the benchmark and the security fixes were built today."

## If something breaks

- **The demo hangs:** run `python -I examples/privacy-gate/demo.py --fast` instead. It skips the dashboard and pauses.
- **No laptop:** use the recorded video, `submission/evidence/benchmark/scorecard.html` and `submission/evidence/demo-transcript.txt`.
