//! `kerna privacy report`: what the Privacy Gate did in a gateway session,
//! rebuilt from the durable events, receipts and approvals alone.
//!
//! Detected values are tokenized before audit records are written; detection is heuristic.
//! This report re-scans stored event payloads, approval arguments and
//! receipt previews with the same detectors; a clean result is
//! checked, not assumed. `--check` turns that into an exit code for CI.

use crate::config::Config;
use crate::events::Event;
use crate::memory::MemoryEngine;
use crate::pii::{self, Summary};
use anyhow::{bail, Result};
use console::style;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;

/// Final state of one governed tool call.
#[derive(Debug, Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Allowed,
    Approved,
    Held,
    BlockedByPrivacy,
    DeniedByPolicy,
    Failed,
    Unfinished,
}

impl Outcome {
    fn label(self) -> &'static str {
        match self {
            Outcome::Allowed => "✓ allowed",
            Outcome::Approved => "✓ approved",
            Outcome::Held => "… held",
            Outcome::BlockedByPrivacy => "✗ BLOCKED",
            Outcome::DeniedByPolicy => "✗ denied",
            Outcome::Failed => "! failed",
            Outcome::Unfinished => "· open",
        }
    }

    fn paint(self, text: &str) -> String {
        match self {
            Outcome::Allowed | Outcome::Approved => style(text).green().to_string(),
            Outcome::Held => style(text).yellow().to_string(),
            Outcome::BlockedByPrivacy => style(text).red().bold().to_string(),
            Outcome::DeniedByPolicy | Outcome::Failed => style(text).red().to_string(),
            Outcome::Unfinished => style(text).dim().to_string(),
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct CallLine {
    pub time: String,
    pub tool: String,
    pub outcome: Outcome,
    pub notes: Vec<String>,
}

#[derive(Debug, Default, Serialize)]
pub struct Approvals {
    pub requested: usize,
    pub approved_and_used: usize,
    pub approved_not_used: usize,
    pub rejected: usize,
    pub expired: usize,
    pub pending: usize,
}

#[derive(Debug, Default, Serialize)]
pub struct Report {
    pub task_ids: Vec<String>,
    pub privacy_mode: String,
    pub calls: usize,
    pub allowed: usize,
    pub approved: usize,
    pub held: usize,
    pub blocked_by_privacy: usize,
    pub denied_by_policy: usize,
    pub failed: usize,
    /// Sensitive values replaced by tokens in tool results, per kind.
    pub redacted: Summary,
    pub results_redacted: usize,
    /// What observe mode would have redacted, per kind.
    pub observed: Summary,
    pub tokens_restored_inside: usize,
    pub values_released_after_approval: usize,
    pub egress_checked: usize,
    /// Egress refused because it carried SSN, CARD or SECRET values, which no
    /// approval can release.
    pub egress_blocked_never_releasable: usize,
    pub approvals: Approvals,
    pub events_scanned: usize,
    pub receipts_scanned: usize,
    /// Raw sensitive values found by re-scanning the audit log. Should be 0.
    pub raw_values_at_rest: usize,
    pub timeline: Vec<CallLine>,
}

/// Everything stored for one gateway session.
pub struct SessionData {
    pub task_id: String,
    pub events: Vec<Event>,
    /// (approval id, tool, status) as stored in `pending_approvals`.
    pub approvals: Vec<(String, String, String)>,
    pub receipt_previews: Vec<String>,
    pub approval_arguments: Vec<String>,
}

/// Kind counts from a `privacy.redacted`/`privacy.observed` payload:
/// `kind_counts` (current) or the older `kinds` object.
fn summary_of(payload: &Value) -> Summary {
    if let Some(items) = payload["kind_counts"].as_array() {
        return items
            .iter()
            .filter_map(|item| {
                Some((
                    item["kind"].as_str()?.to_string(),
                    item["count"].as_u64()? as usize,
                ))
            })
            .collect();
    }
    payload["kinds"]
        .as_object()
        .map(|map| {
            map.iter()
                .filter_map(|(k, v)| v.as_u64().map(|n| (k.clone(), n as usize)))
                .collect()
        })
        .unwrap_or_default()
}

fn count(value: &Value) -> usize {
    value.as_u64().unwrap_or(0) as usize
}

fn short_id(id: &str) -> &str {
    id.get(..8).unwrap_or(id)
}

fn approval_status_label(status: &str) -> &'static str {
    match status {
        "used" => "approved by a person, then sent",
        "approved" => "approved, not retried yet",
        "denied" | "rejected" => "rejected by a person",
        "expired" => "expired without a decision",
        _ => "waiting for a decision",
    }
}

pub fn build(sessions: &[SessionData], privacy_mode: &str) -> Report {
    let mut report = Report {
        privacy_mode: privacy_mode.to_string(),
        ..Report::default()
    };
    for session in sessions {
        report.task_ids.push(session.task_id.clone());
        let mut status: HashMap<&str, &str> = HashMap::new();
        for (id, _, s) in &session.approvals {
            status.insert(id.as_str(), s.as_str());
            report.approvals.requested += 1;
            match s.as_str() {
                "used" => report.approvals.approved_and_used += 1,
                "approved" => report.approvals.approved_not_used += 1,
                "denied" | "rejected" => report.approvals.rejected += 1,
                "expired" => report.approvals.expired += 1,
                _ => report.approvals.pending += 1,
            }
        }
        for args in &session.approval_arguments {
            let value =
                serde_json::from_str::<Value>(args).unwrap_or_else(|_| Value::String(args.clone()));
            report.raw_values_at_rest += pii::total(&pii::scan_value(&value));
        }
        for preview in &session.receipt_previews {
            report.receipts_scanned += 1;
            report.raw_values_at_rest += pii::total(&pii::scan_text(preview));
        }

        let mut current: Option<CallLine> = None;
        // What the egress check saw for the current call, if it ran.
        let mut egress: Option<(usize, String, Vec<String>)> = None;
        for ev in &session.events {
            report.events_scanned += 1;
            report.raw_values_at_rest += pii::total(&pii::scan_value(&ev.payload_json));
            let p = &ev.payload_json;
            if ev.event_type == "tool.call.requested" {
                if let Some(done) = current.take() {
                    report.push(done);
                }
                current = Some(CallLine {
                    time: ev.timestamp.get(11..19).unwrap_or("").to_string(),
                    tool: ev.tool.clone().unwrap_or_default(),
                    outcome: Outcome::Unfinished,
                    notes: Vec::new(),
                });
                egress = None;
                continue;
            }
            let Some(call) = current.as_mut() else {
                continue;
            };
            match ev.event_type.as_str() {
                "privacy.redacted" | "privacy.observed" => {
                    let kinds = summary_of(p);
                    let verb = if ev.event_type == "privacy.redacted" {
                        report.results_redacted += 1;
                        pii::merge(&mut report.redacted, &kinds);
                        "redacted"
                    } else {
                        pii::merge(&mut report.observed, &kinds);
                        "would redact"
                    };
                    call.notes.push(format!(
                        "{verb} {} ({})",
                        pii::total(&kinds),
                        pii::describe(&kinds)
                    ));
                }
                "privacy.egress.checked" | "privacy.egress.observed" => {
                    report.egress_checked += 1;
                    let never = p["never_releasable"]
                        .as_array()
                        .map(|a| {
                            a.iter()
                                .filter_map(|v| v.as_str().map(str::to_string))
                                .collect()
                        })
                        .unwrap_or_default();
                    egress = Some((
                        count(&p["sensitive_values"]),
                        p["kinds"].as_str().unwrap_or("").to_string(),
                        never,
                    ));
                }
                "privacy.egress.blocked" => {
                    call.outcome = Outcome::BlockedByPrivacy;
                    match &egress {
                        Some((n, kinds, never)) if !never.is_empty() => {
                            report.egress_blocked_never_releasable += 1;
                            call.notes.push(format!(
                                "would send {n} ({kinds}); {} values never leave, even with approval",
                                never.join(", ")
                            ));
                        }
                        Some((n, kinds, _)) => {
                            call.notes.push(format!("would send {n} ({kinds}) out"))
                        }
                        None => call.notes.push("sensitive egress".to_string()),
                    }
                }
                "privacy.detokenized" => {
                    let n = count(&p["tokens_resolved"]);
                    if p["egress"].as_bool() == Some(true) {
                        report.values_released_after_approval += n;
                        call.notes
                            .push(format!("released {n} real value(s) to the recipient"));
                    } else {
                        report.tokens_restored_inside += n;
                        call.notes
                            .push(format!("restored {n} token(s) inside the boundary"));
                    }
                }
                "tool.approval.requested" => {
                    call.outcome = Outcome::Held;
                    let id = p["approval_id"].as_str().unwrap_or("");
                    let state = status.get(id).copied().unwrap_or("pending");
                    let mut note = format!(
                        "approval {} -> {}",
                        short_id(id),
                        approval_status_label(state)
                    );
                    if let Some((n, kinds, _)) = &egress {
                        note.push_str(&format!("; would release {n} ({kinds})"));
                    }
                    call.notes.push(note);
                }
                "tool.approval.consumed" => call.outcome = Outcome::Approved,
                "tool.call.blocked" => {
                    if call.outcome != Outcome::BlockedByPrivacy {
                        call.outcome = Outcome::DeniedByPolicy;
                        if let Some(reason) = p["reason"].as_str() {
                            call.notes.push(reason.to_string());
                        }
                    }
                }
                "tool.call.failed" => call.outcome = Outcome::Failed,
                "tool.call.completed" if call.outcome == Outcome::Unfinished => {
                    call.outcome = Outcome::Allowed;
                }
                _ => {}
            }
        }
        if let Some(done) = current.take() {
            report.push(done);
        }
    }
    report
}

impl Report {
    fn push(&mut self, call: CallLine) {
        self.calls += 1;
        match call.outcome {
            Outcome::Allowed => self.allowed += 1,
            Outcome::Approved => self.approved += 1,
            Outcome::Held => self.held += 1,
            Outcome::BlockedByPrivacy => self.blocked_by_privacy += 1,
            Outcome::DeniedByPolicy => self.denied_by_policy += 1,
            Outcome::Failed => self.failed += 1,
            Outcome::Unfinished => {}
        }
        self.timeline.push(call);
    }
}

fn bar(value: usize, max: usize, width: usize) -> String {
    let filled = if max == 0 {
        0
    } else {
        ((value * width).div_ceil(max)).clamp(usize::from(value > 0), width)
    };
    format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_string()
    } else {
        format!("{}…", text.chars().take(max - 1).collect::<String>())
    }
}

/// Terminal rendering. Colour follows `console` (off for pipes and NO_COLOR).
pub fn render(r: &Report, limit: usize) -> String {
    let mut out = String::new();
    let label = |s: &str| style(format!("  {s:<12}")).cyan().bold().to_string();
    let dim = |s: &str| style(s).dim().to_string();

    let session = match r.task_ids.as_slice() {
        [one] => format!("session {}", short_id(one)),
        many => format!("{} sessions", many.len()),
    };
    out.push_str(&format!(
        "\n{}  {}\n{}\n\n",
        style(" KERNA PRIVACY GATE ").black().on_cyan().bold(),
        dim(&format!(
            "{session} · privacy mode: {} · {} governed calls · {} events",
            r.privacy_mode, r.calls, r.events_scanned
        )),
        dim(&"─".repeat(72)),
    ));
    if r.privacy_mode == "off" {
        out.push_str(&format!(
            "  {}\n\n",
            style("The Privacy Gate is off here. Set [privacy] mode = \"redact\" (or \"observe\") in kerna.toml.")
                .yellow()
        ));
    }

    let mut calls = vec![style(format!("{} allowed", r.allowed)).green().to_string()];
    if r.approved > 0 {
        calls.push(
            style(format!("{} approved", r.approved))
                .green()
                .to_string(),
        );
    }
    calls.push(
        style(format!("{} held for approval", r.held))
            .yellow()
            .to_string(),
    );
    calls.push(
        style(format!("{} blocked by privacy", r.blocked_by_privacy))
            .red()
            .bold()
            .to_string(),
    );
    calls.push(
        style(format!("{} denied by policy", r.denied_by_policy))
            .red()
            .to_string(),
    );
    if r.failed > 0 {
        calls.push(style(format!("{} failed", r.failed)).red().to_string());
    }
    out.push_str(&format!("{}{}\n", label("Calls"), calls.join(" · ")));

    let (kinds, verb) = if pii::total(&r.redacted) > 0 || r.observed.is_empty() {
        (&r.redacted, "redacted")
    } else {
        (&r.observed, "would be redacted (observe mode)")
    };
    let total = pii::total(kinds);
    out.push_str(&format!(
        "{}{} sensitive values {verb} in {} tool results{}\n",
        label("Redacted"),
        style(total).bold(),
        r.results_redacted,
        if verb == "redacted" {
            "; the agent saw tokens only"
        } else {
            ""
        }
    ));
    let mut rows: Vec<(&String, &usize)> = kinds.iter().collect();
    rows.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
    let max = rows.first().map_or(0, |(_, n)| **n);
    for (kind, n) in rows {
        out.push_str(&format!(
            "{:14}{:<7} {} {:>4}\n",
            "",
            kind,
            style(bar(*n, max, 28)).magenta(),
            n
        ));
    }

    if r.tokens_restored_inside > 0 {
        out.push_str(&format!(
            "{}{} token(s) resolved for tools inside the boundary\n",
            label("Restored"),
            r.tokens_restored_inside
        ));
    }
    out.push_str(&format!(
        "{}{} checked · {} blocked ({} carried SSN/CARD/SECRET) · {} real value(s) released after approval\n",
        label("Egress"),
        r.egress_checked,
        style(r.blocked_by_privacy).red().bold(),
        r.egress_blocked_never_releasable,
        r.values_released_after_approval
    ));
    let a = &r.approvals;
    out.push_str(&format!(
        "{}{} requested · {} approved and used · {} rejected · {} pending · {} expired\n",
        label("Approvals"),
        a.requested,
        a.approved_and_used + a.approved_not_used,
        a.rejected,
        a.pending,
        a.expired
    ));
    let audit = if r.raw_values_at_rest == 0 {
        style(format!(
            "0 detected sensitive values in scanned records ✓ ({} events, {} receipts re-scanned)",
            r.events_scanned, r.receipts_scanned
        ))
        .green()
        .to_string()
    } else {
        style(format!(
            "{} detected sensitive values in scanned records ({} events, {} receipts re-scanned)",
            r.raw_values_at_rest, r.events_scanned, r.receipts_scanned
        ))
        .red()
        .bold()
        .to_string()
    };
    out.push_str(&format!("{}{}\n", label("Audit log"), audit));

    out.push_str(&format!("\n  {}\n", style("TIMELINE (UTC)").cyan().bold()));
    let skipped = r.timeline.len().saturating_sub(limit);
    if skipped > 0 {
        out.push_str(&format!(
            "  {}\n",
            dim(&format!(
                "… {skipped} earlier call(s); use --limit to show more"
            ))
        ));
    }
    for call in r.timeline.iter().skip(skipped) {
        out.push_str(&format!(
            "  {}  {:<22} {}  {}\n",
            dim(&call.time),
            truncate(&call.tool, 22),
            call.outcome.paint(&format!("{:<11}", call.outcome.label())),
            dim(&truncate(&call.notes.join(" · "), 110))
        ));
    }
    out.push('\n');
    out
}

/// Load the sessions to report on from the workspace's `kerna.db`.
pub fn load(memory: &MemoryEngine, task: Option<&str>, all: bool) -> Result<Vec<SessionData>> {
    let mut task_ids: Vec<String> = Vec::new();
    match task {
        Some(id) if id != "last" => task_ids.push(id.to_string()),
        _ if all => {
            for s in memory.recent_gateway_sessions(100_000)?.into_iter().rev() {
                if !task_ids.contains(&s.task_id) {
                    task_ids.push(s.task_id);
                }
            }
        }
        _ => {
            let latest = memory
                .recent_gateway_sessions(1)?
                .into_iter()
                .next()
                .map(|s| s.task_id);
            if let Some(id) = latest.or(memory.get_last_task_id()?) {
                task_ids.push(id);
            }
        }
    }
    if task_ids.is_empty() {
        bail!("no gateway sessions recorded in this workspace yet; run `kerna gateway` (or the demo) first");
    }
    let receipts = memory.recent_tool_call_receipts(100_000)?;
    let mut sessions = Vec::new();
    for task_id in task_ids {
        let events = memory.get_events(&task_id)?;
        if events.is_empty() && task.is_some() {
            bail!("no events recorded for task {task_id}");
        }
        sessions.push(SessionData {
            approvals: memory.approval_statuses(&task_id)?,
            approval_arguments: memory.approval_arguments(&task_id)?,
            receipt_previews: receipts
                .iter()
                .filter(|r| r.task_id == task_id)
                .filter_map(|r| r.output_preview.clone())
                .collect(),
            events,
            task_id,
        });
    }
    Ok(sessions)
}

pub fn privacy_mode(config: &Config) -> String {
    format!("{:?}", config.privacy.mode).to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn ev(seq: i64, kind: &str, tool: &str, payload: Value) -> Event {
        Event {
            event_id: format!("e{seq}"),
            task_id: "t1".to_string(),
            session_id: None,
            sequence: seq,
            timestamp: format!("2026-12-04T21:21:{:02}.000Z", seq % 60),
            event_type: kind.to_string(),
            actor: "gateway".to_string(),
            severity: "info".to_string(),
            model: None,
            tool: Some(tool.to_string()),
            policy_decision: None,
            risk_score: None,
            parent_event_id: None,
            correlation_id: None,
            redaction_status: None,
            budget_snapshot_json: None,
            payload_json: payload,
        }
    }

    fn session() -> SessionData {
        let events = vec![
            ev(
                1,
                "tool.call.requested",
                "crm_get_customer",
                json!({"arguments": {"id": "C-003"}}),
            ),
            ev(
                2,
                "privacy.redacted",
                "crm_get_customer",
                json!({"kind_counts": [{"kind": "EMAIL", "count": 1}, {"kind": "SSN", "count": 1}, {"kind": "CARD", "count": 1}], "sensitive_values": 3}),
            ),
            ev(3, "tool.call.completed", "crm_get_customer", json!({})),
            ev(
                4,
                "tool.call.requested",
                "export_to_url",
                json!({"arguments": {"data": "[SSN_1]"}}),
            ),
            ev(
                5,
                "privacy.egress.checked",
                "export_to_url",
                json!({"sensitive_values": 1, "kinds": "SSNx1", "never_releasable": ["SSN"]}),
            ),
            ev(
                6,
                "privacy.egress.blocked",
                "export_to_url",
                json!({"reason": "Privacy gate", "sensitive_values": 1}),
            ),
            ev(
                7,
                "tool.call.requested",
                "send_email",
                json!({"arguments": {"to": "[EMAIL_1]"}}),
            ),
            ev(
                8,
                "privacy.egress.checked",
                "send_email",
                json!({"sensitive_values": 1, "kinds": "EMAILx1", "never_releasable": []}),
            ),
            ev(
                9,
                "tool.approval.requested",
                "send_email",
                json!({"approval_id": "aaaaaaaa-1111", "privacy_release": "x"}),
            ),
            ev(
                10,
                "tool.call.requested",
                "send_email",
                json!({"arguments": {"to": "[EMAIL_1]"}}),
            ),
            ev(11, "tool.approval.consumed", "send_email", json!({})),
            ev(
                12,
                "privacy.detokenized",
                "send_email",
                json!({"tokens_resolved": 1, "egress": true}),
            ),
            ev(13, "tool.call.completed", "send_email", json!({})),
            ev(14, "tool.call.requested", "delete_customer", json!({})),
            ev(
                15,
                "tool.call.blocked",
                "delete_customer",
                json!({"reason": "denied by policy"}),
            ),
        ];
        SessionData {
            task_id: "t1".to_string(),
            events,
            approvals: vec![("aaaaaaaa-1111".into(), "send_email".into(), "used".into())],
            receipt_previews: vec!["{\"email\":\"[EMAIL_1]\"}".to_string()],
            approval_arguments: vec![],
        }
    }

    #[test]
    fn rebuilds_every_decision_from_events() {
        let r = build(&[session()], "redact");
        assert_eq!(r.calls, 5);
        assert_eq!(
            (
                r.allowed,
                r.approved,
                r.held,
                r.blocked_by_privacy,
                r.denied_by_policy
            ),
            (1, 1, 1, 1, 1)
        );
        assert_eq!(pii::describe(&r.redacted), "CARDx1, EMAILx1, SSNx1");
        assert_eq!(r.egress_checked, 2);
        assert_eq!(r.egress_blocked_never_releasable, 1);
        assert_eq!(r.values_released_after_approval, 1);
        assert_eq!(r.approvals.approved_and_used, 1);
        assert_eq!(r.raw_values_at_rest, 0);
        assert_eq!(r.timeline[1].outcome, Outcome::BlockedByPrivacy);
        assert!(r.timeline[1].notes[0].contains("SSN values never leave"));
        assert!(r.timeline[2].notes[0].contains("approved by a person, then sent"));
    }

    #[test]
    fn rescans_the_audit_log_for_raw_values() {
        let mut s = session();
        s.events.push(ev(
            16,
            "tool.call.requested",
            "leaky",
            json!({"arguments": {"to": "ana@example.com"}}),
        ));
        s.receipt_previews.push("ssn 900-12-3456".to_string());
        s.approval_arguments
            .push(r#"{"to":"bob@example.com"}"#.into());
        let r = build(&[s], "off");
        assert_eq!(r.raw_values_at_rest, 3);
    }

    #[test]
    fn renders_a_readable_summary() {
        console::set_colors_enabled(false);
        let text = render(&build(&[session()], "redact"), 40);
        for expected in [
            "KERNA PRIVACY GATE",
            "1 blocked by privacy",
            "3 sensitive values redacted in 1 tool results",
            "0 detected sensitive values in scanned records ✓",
            "✗ BLOCKED",
            "export_to_url",
            "█",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        assert!(!text.contains('\u{1b}'), "colour codes leaked:\n{text}");
        let short = render(&build(&[session()], "redact"), 2);
        assert!(short.contains("3 earlier call(s)"));
    }

    #[test]
    fn bars_scale_and_never_hide_small_counts() {
        assert_eq!(bar(10, 10, 4), "████");
        assert_eq!(bar(1, 100, 4), "█░░░");
        assert_eq!(bar(0, 10, 4), "░░░░");
    }
}
