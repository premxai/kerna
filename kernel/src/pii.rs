//! Kerna Privacy Gate: deterministic detection and session-scoped
//! pseudonymisation of sensitive values crossing the MCP boundary.
//!
//! The gate is a trust-boundary control, not domain logic: it knows nothing
//! about what a plugin does. It sees JSON going to and coming from tools and
//! applies three rules, all configured in `kerna.toml` under `[privacy]`:
//!
//! 1. Tool *results* are pseudonymised before the client model sees them.
//!    Each sensitive value becomes a session-stable token such as `[EMAIL_1]`.
//! 2. Tools inside the boundary get the real values back when the model
//!    passes a token, so lookups and joins keep working.
//! 3. Egress tools (anything that moves data out) carrying sensitive values or
//!    tokens are denied, or held for a human when explicitly listed.
//!
//! Detection is deliberately dependency-free and deterministic so the same
//! input always produces the same decision and the receipts can be audited.

use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashMap};

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum PrivacyMode {
    /// No scanning (the default, for backward compatibility).
    #[default]
    Off,
    /// Scan and record what would have happened, change nothing.
    Observe,
    /// Pseudonymise results and enforce egress rules.
    Redact,
}

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum EgressAction {
    /// Refuse an egress call that carries sensitive values (the default).
    #[default]
    Deny,
    /// Hold the call for a bound, single-use human approval.
    RequireConfirmation,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PrivacyConfig {
    #[serde(default)]
    pub mode: PrivacyMode,
    /// Tools that move data outside the workspace boundary.
    #[serde(default)]
    pub egress_tools: Vec<String>,
    /// Explicitly trusted tools that remain within the privacy boundary.
    #[serde(default)]
    pub internal_tools: Vec<String>,
    /// What to do when an egress call carries sensitive values or tokens.
    #[serde(default)]
    pub egress_with_pii: EgressAction,
    /// Egress tools that may receive the real values behind tokens, and then
    /// only after a human approves the exact call.
    #[serde(default)]
    pub detokenize_tools: Vec<String>,
    /// Kinds an approved egress call may release (default: contact details,
    /// `EMAIL` and `PHONE`). Any other kind - SSN, CARD, SECRET - never leaves
    /// the boundary, even with an approval: egress carrying it is refused.
    #[serde(default = "default_detokenize_kinds")]
    pub detokenize_kinds: Vec<String>,
}

fn default_detokenize_kinds() -> Vec<String> {
    vec!["EMAIL".to_string(), "PHONE".to_string()]
}

impl Default for PrivacyConfig {
    fn default() -> Self {
        Self {
            mode: PrivacyMode::default(),
            egress_tools: Vec::new(),
            internal_tools: Vec::new(),
            egress_with_pii: EgressAction::default(),
            detokenize_tools: Vec::new(),
            detokenize_kinds: default_detokenize_kinds(),
        }
    }
}

impl PrivacyConfig {
    pub fn enabled(&self) -> bool {
        self.mode != PrivacyMode::Off
    }

    pub fn enforcing(&self) -> bool {
        self.mode == PrivacyMode::Redact
    }

    pub fn is_egress(&self, tool: &str) -> bool {
        self.egress_tools.iter().any(|t| t == tool)
            || !self.internal_tools.iter().any(|t| t == tool)
    }

    pub fn may_detokenize(&self, tool: &str) -> bool {
        self.detokenize_tools.iter().any(|t| t == tool)
    }

    /// Whether values of this kind label may leave in an approved egress call.
    pub fn may_release(&self, kind: &str) -> bool {
        (kind.eq_ignore_ascii_case("EMAIL") || kind.eq_ignore_ascii_case("PHONE"))
            && self
                .detokenize_kinds
                .iter()
                .any(|k| k.eq_ignore_ascii_case(kind))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum PiiKind {
    Secret,
    Email,
    Ssn,
    Card,
    Phone,
}

impl PiiKind {
    pub fn label(self) -> &'static str {
        match self {
            PiiKind::Secret => "SECRET",
            PiiKind::Email => "EMAIL",
            PiiKind::Ssn => "SSN",
            PiiKind::Card => "CARD",
            PiiKind::Phone => "PHONE",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Finding {
    pub kind: PiiKind,
    pub start: usize,
    pub end: usize,
}

/// Counts per kind label, e.g. `{"EMAIL": 2, "SSN": 1}`.
pub type Summary = BTreeMap<String, usize>;

pub fn total(summary: &Summary) -> usize {
    summary.values().sum()
}

pub fn merge(into: &mut Summary, other: &Summary) {
    for (k, v) in other {
        *into.entry(k.clone()).or_insert(0) += v;
    }
}

/// `[{"kind": "SSN", "count": 2}, ...]` for event payloads. Kind labels are
/// values, not keys, so the event store's credential-key redaction (which
/// masks a key named `secret`) cannot erase the SECRET count.
pub fn kind_counts(summary: &Summary) -> Value {
    Value::Array(
        summary
            .iter()
            .map(|(kind, n)| serde_json::json!({"kind": kind, "count": n}))
            .collect(),
    )
}

pub fn describe(summary: &Summary) -> String {
    summary
        .iter()
        .map(|(k, v)| format!("{k}x{v}"))
        .collect::<Vec<_>>()
        .join(", ")
}

fn is_word(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn left_boundary(bytes: &[u8], i: usize) -> bool {
    i == 0 || !is_word(bytes[i - 1])
}

const SECRET_PREFIXES: &[&str] = &[
    "sk-",
    "sk_live_",
    "sk_test_",
    "rk_live_",
    "AKIA",
    "ASIA",
    "ghp_",
    "gho_",
    "github_pat_",
    "xoxb-",
    "xoxp-",
    "AIza",
];

fn detect_secrets(text: &str, out: &mut Vec<Finding>) {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if left_boundary(bytes, i) {
            if let Some(prefix) = SECRET_PREFIXES
                .iter()
                .find(|p| bytes[i..].starts_with(p.as_bytes()))
            {
                let mut j = i + prefix.len();
                while j < bytes.len()
                    && (bytes[j].is_ascii_alphanumeric() || bytes[j] == b'_' || bytes[j] == b'-')
                {
                    j += 1;
                }
                if j - i >= 20 {
                    out.push(Finding {
                        kind: PiiKind::Secret,
                        start: i,
                        end: j,
                    });
                    i = j;
                    continue;
                }
            }
        }
        i += 1;
    }
}

fn detect_emails(text: &str, out: &mut Vec<Finding>) {
    let bytes = text.as_bytes();
    let local_ok = |b: u8| b.is_ascii_alphanumeric() || b"._%+-".contains(&b);
    let domain_ok = |b: u8| b.is_ascii_alphanumeric() || b == b'.' || b == b'-';
    for (at, &b) in bytes.iter().enumerate() {
        if b != b'@' {
            continue;
        }
        let mut start = at;
        while start > 0 && local_ok(bytes[start - 1]) {
            start -= 1;
        }
        while start < at && (bytes[start] == b'.' || bytes[start] == b'-') {
            start += 1;
        }
        if start == at {
            continue;
        }
        let mut end = at + 1;
        while end < bytes.len() && domain_ok(bytes[end]) {
            end += 1;
        }
        while end > at + 1 && (bytes[end - 1] == b'.' || bytes[end - 1] == b'-') {
            end -= 1;
        }
        let domain = &text[at + 1..end];
        let Some(dot) = domain.rfind('.') else {
            continue;
        };
        let tld = &domain[dot + 1..];
        if dot == 0 || tld.len() < 2 || !tld.bytes().all(|c| c.is_ascii_alphabetic()) {
            continue;
        }
        out.push(Finding {
            kind: PiiKind::Email,
            start,
            end,
        });
    }
}

fn detect_ssn(text: &str, out: &mut Vec<Finding>) {
    let bytes = text.as_bytes();
    // Conservatively treat standalone nine-digit sequences as potential SSNs.
    for (start, end, digits) in digit_runs(text, b"") {
        if digits.len() == 9 {
            out.push(Finding {
                kind: PiiKind::Ssn,
                start,
                end,
            });
        }
    }
    if bytes.len() < 11 {
        return;
    }
    for i in 0..=bytes.len() - 11 {
        let w = &bytes[i..i + 11];
        let shape = w.iter().enumerate().all(|(k, &c)| match k {
            3 | 6 => c == b'-',
            _ => c.is_ascii_digit(),
        });
        if !shape {
            continue;
        }
        let before_ok = i == 0 || !(bytes[i - 1].is_ascii_alphanumeric() || bytes[i - 1] == b'-');
        let after_ok = i + 11 == bytes.len()
            || !(bytes[i + 11].is_ascii_alphanumeric() || bytes[i + 11] == b'-');
        if before_ok && after_ok {
            out.push(Finding {
                kind: PiiKind::Ssn,
                start: i,
                end: i + 11,
            });
        }
    }
}

fn luhn(digits: &[u8]) -> bool {
    let mut sum = 0u32;
    for (idx, d) in digits.iter().rev().enumerate() {
        let mut v = u32::from(*d);
        if idx % 2 == 1 {
            v *= 2;
            if v > 9 {
                v -= 9;
            }
        }
        sum += v;
    }
    sum.is_multiple_of(10)
}

/// Digit runs allowing single separators from `seps` between digits.
/// Returns (start, end, digits) for each maximal run.
fn digit_runs(text: &str, seps: &[u8]) -> Vec<(usize, usize, Vec<u8>)> {
    let bytes = text.as_bytes();
    let mut runs = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() || !left_boundary(bytes, i) {
            i += 1;
            continue;
        }
        let start = i;
        let mut digits = Vec::new();
        let mut end = i;
        let mut j = i;
        while j < bytes.len() {
            let c = bytes[j];
            if c.is_ascii_digit() {
                digits.push(c - b'0');
                j += 1;
                end = j;
            } else if seps.contains(&c) {
                // Up to two separators between digit groups, e.g. "(415) 555".
                let mut k = j;
                while k < bytes.len() && k - j < 2 && seps.contains(&bytes[k]) {
                    k += 1;
                }
                if k < bytes.len() && bytes[k].is_ascii_digit() {
                    j = k;
                } else {
                    break;
                }
            } else {
                break;
            }
        }
        let right_ok = end == bytes.len() || !is_word(bytes[end]);
        if right_ok {
            runs.push((start, end, digits));
        }
        i = end.max(i + 1);
    }
    runs
}

fn detect_cards(text: &str, out: &mut Vec<Finding>) {
    let bytes = text.as_bytes();
    for (start, end, _) in digit_runs(text, b" -") {
        // Split the run into its digit groups so a card that touches another
        // number ("C-004 3782 822463 10005") or a second card is still found.
        let mut groups: Vec<(usize, usize)> = Vec::new();
        let mut i = start;
        while i < end {
            if bytes[i].is_ascii_digit() {
                let g = i;
                while i < end && bytes[i].is_ascii_digit() {
                    i += 1;
                }
                groups.push((g, i));
            } else {
                i += 1;
            }
        }
        let digits_of = |a: usize, b: usize| -> Vec<u8> {
            text[groups[a].0..groups[b].1]
                .bytes()
                .filter(u8::is_ascii_digit)
                .map(|c| c - b'0')
                .collect()
        };
        // Greedy from the left: the longest checksum-valid span of whole
        // groups with 13-19 digits, then continue after it.
        // Every real card format opens with a 4-digit group (4-4-4-4, 4-6-5)
        // unless it is written as one unbroken number.
        let mut a = 0;
        while a < groups.len() {
            let first_len = groups[a].1 - groups[a].0;
            let mut best = None;
            for b in a..groups.len() {
                if b > a && first_len != 4 {
                    break;
                }
                let digits = digits_of(a, b);
                if digits.len() > 19 {
                    break;
                }
                if digits.len() >= 13 && luhn(&digits) {
                    best = Some(b);
                }
            }
            match best {
                Some(b) => {
                    out.push(Finding {
                        kind: PiiKind::Card,
                        start: groups[a].0,
                        end: groups[b].1,
                    });
                    a = b + 1;
                }
                None => a += 1,
            }
        }
    }
}

fn detect_phones(text: &str, out: &mut Vec<Finding>) {
    let bytes = text.as_bytes();
    // Normalise "(415) 555-0101" by treating "(" ")" as separators and
    // starting a run one byte early when it opens with "(" or "+".
    for (mut start, end, digits) in digit_runs(text, b" -.()") {
        let raw = &text[start..end];
        let separated = raw.bytes().any(|c| b" -.()".contains(&c));
        let ok_len = digits.len() == 10 || (digits.len() == 11 && digits[0] == 1);
        if !(ok_len && separated) {
            continue;
        }
        if start > 0 && (bytes[start - 1] == b'(' || bytes[start - 1] == b'+') {
            start -= 1;
        }
        out.push(Finding {
            kind: PiiKind::Phone,
            start,
            end,
        });
    }
}

/// All sensitive spans in `text`, sorted and non-overlapping. Earlier kinds
/// in [`PiiKind`] order win when two detectors claim the same bytes.
pub fn detect(text: &str) -> Vec<Finding> {
    if text.is_empty() {
        return Vec::new();
    }
    let mut candidates = Vec::new();
    detect_secrets(text, &mut candidates);
    detect_emails(text, &mut candidates);
    detect_ssn(text, &mut candidates);
    // Look for cards with the spans claimed above blanked out, so a card that
    // follows an SSN ("900-12-3456 4242 ...") is not merged into its digit run.
    detect_cards(&mask_findings(text, &candidates), &mut candidates);
    detect_phones(text, &mut candidates);
    candidates.sort_by_key(|f| (f.kind, f.start));
    let mut chosen: Vec<Finding> = Vec::new();
    for f in candidates {
        if chosen.iter().all(|c| f.end <= c.start || f.start >= c.end) {
            chosen.push(f);
        }
    }
    chosen.sort_by_key(|f| f.start);
    chosen
}

/// `text` with every finding's bytes replaced by `#` (same length, same offsets).
fn mask_findings(text: &str, findings: &[Finding]) -> String {
    if findings.is_empty() {
        return text.to_string();
    }
    let mut bytes = text.as_bytes().to_vec();
    for f in findings {
        bytes[f.start..f.end].fill(b'#');
    }
    // Findings sit on char boundaries, so the result is still valid UTF-8.
    String::from_utf8(bytes).unwrap_or_else(|_| text.to_string())
}

pub fn scan_text(text: &str) -> Summary {
    let mut summary = Summary::new();
    for f in detect(text) {
        *summary.entry(f.kind.label().to_string()).or_insert(0) += 1;
    }
    summary
}

/// Detection only, over every string in a JSON value (keys excluded).
pub fn scan_value(value: &Value) -> Summary {
    let mut summary = Summary::new();
    walk_strings(value, &mut |s| merge(&mut summary, &scan_text(s)));
    summary
}

fn walk_strings(value: &Value, f: &mut dyn FnMut(&str)) {
    match value {
        Value::String(s) => f(s),
        Value::Array(items) => items.iter().for_each(|v| walk_strings(v, f)),
        Value::Object(map) => map.iter().for_each(|(k, v)| {
            f(k);
            walk_strings(v, f);
        }),
        Value::Number(n) => f(&n.to_string()),
        _ => {}
    }
}

fn map_strings(value: &Value, f: &mut dyn FnMut(&str) -> String) -> Value {
    match value {
        Value::String(s) => Value::String(f(s)),
        Value::Array(items) => Value::Array(items.iter().map(|v| map_strings(v, f)).collect()),
        Value::Object(map) => {
            Value::Object(map.iter().map(|(k, v)| (f(k), map_strings(v, f))).collect())
        }
        Value::Number(n) => {
            let original = n.to_string();
            let mapped = f(&original);
            if mapped == original {
                value.clone()
            } else {
                Value::String(mapped)
            }
        }
        other => other.clone(),
    }
}

/// Session-scoped pseudonymisation table. Lives only in the gateway process
/// memory; it is never written to disk or to receipts.
#[derive(Default)]
pub struct PrivacyVault {
    by_value: HashMap<String, String>,
    by_token: HashMap<String, String>,
    counters: BTreeMap<PiiKind, usize>,
}

impl PrivacyVault {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.by_token.len()
    }

    fn token_for(&mut self, kind: PiiKind, value: &str) -> String {
        if let Some(token) = self.by_value.get(value) {
            return token.clone();
        }
        let n = self.counters.entry(kind).or_insert(0);
        *n += 1;
        let token = format!("[{}_{}]", kind.label(), n);
        self.by_value.insert(value.to_string(), token.clone());
        self.by_token.insert(token.clone(), value.to_string());
        token
    }

    pub fn redact_text(&mut self, text: &str) -> (String, Summary) {
        let findings = detect(text);
        let mut summary = Summary::new();
        if findings.is_empty() {
            return (text.to_string(), summary);
        }
        let mut out = String::with_capacity(text.len());
        let mut cursor = 0;
        for f in findings {
            out.push_str(&text[cursor..f.start]);
            out.push_str(&self.token_for(f.kind, &text[f.start..f.end]));
            *summary.entry(f.kind.label().to_string()).or_insert(0) += 1;
            cursor = f.end;
        }
        out.push_str(&text[cursor..]);
        (out, summary)
    }

    pub fn redact_value(&mut self, value: &Value) -> (Value, Summary) {
        let mut summary = Summary::new();
        let redacted = map_strings(value, &mut |s| {
            let (text, found) = self.redact_text(s);
            merge(&mut summary, &found);
            text
        });
        (redacted, summary)
    }

    fn known_tokens<'a>(&self, text: &'a str) -> Vec<(usize, usize, &'a str)> {
        let bytes = text.as_bytes();
        let mut hits = Vec::new();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'[' {
                if let Some(rel) = text[i..].find(']') {
                    let candidate = &text[i..i + rel + 1];
                    if self.by_token.contains_key(candidate) {
                        hits.push((i, i + rel + 1, candidate));
                        i += rel + 1;
                        continue;
                    }
                }
            }
            i += 1;
        }
        hits
    }

    /// Vault tokens referenced in `value`, counted per kind label.
    pub fn token_kinds(&self, value: &Value) -> Summary {
        let mut summary = Summary::new();
        walk_strings(value, &mut |s| {
            for (_, _, token) in self.known_tokens(s) {
                *summary.entry(token_kind(token).to_string()).or_insert(0) += 1;
            }
        });
        summary
    }

    /// Replace vault tokens with the real values. Unknown bracketed text is
    /// left untouched, so a model cannot mint tokens that resolve to anything.
    pub fn detokenize_value(&self, value: &Value) -> (Value, usize) {
        self.detokenize_kinds(value, &|_| true)
    }

    /// Like [`Self::detokenize_value`], restoring only tokens whose kind label
    /// passes `allow`; the rest stay tokens.
    pub fn detokenize_kinds(&self, value: &Value, allow: &dyn Fn(&str) -> bool) -> (Value, usize) {
        let mut replaced = 0;
        let out = map_strings(value, &mut |s| {
            let hits = self.known_tokens(s);
            if hits.is_empty() {
                return s.to_string();
            }
            let mut text = String::with_capacity(s.len());
            let mut cursor = 0;
            for (start, end, token) in hits {
                text.push_str(&s[cursor..start]);
                if allow(token_kind(token)) {
                    text.push_str(&self.by_token[token]);
                    replaced += 1;
                } else {
                    text.push_str(token);
                }
                cursor = end;
            }
            text.push_str(&s[cursor..]);
            text
        });
        (out, replaced)
    }
}

/// Kind label of a vault token: `[EMAIL_12]` -> `EMAIL`.
fn token_kind(token: &str) -> &str {
    let inner = token.trim_start_matches('[').trim_end_matches(']');
    inner.rsplit_once('_').map_or(inner, |(kind, _)| kind)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn kinds(text: &str) -> Vec<&'static str> {
        detect(text).into_iter().map(|f| f.kind.label()).collect()
    }

    #[test]
    fn detects_each_kind() {
        assert_eq!(kinds("mail ana.ruiz@example.com now"), vec!["EMAIL"]);
        assert_eq!(kinds("ssn 900-12-3456."), vec!["SSN"]);
        assert_eq!(kinds("900123456"), vec!["SSN"]);
        assert_eq!(kinds("card 4242 4242 4242 4242 ok"), vec!["CARD"]);
        assert_eq!(kinds("card 4000-0566-5566-5556"), vec!["CARD"]);
        assert_eq!(kinds("call (415) 555-0101 today"), vec!["PHONE"]);
        assert_eq!(kinds("call +1 415 555 0102"), vec!["PHONE"]);
        assert_eq!(
            kinds("key sk-test-51HxQ9aZbCdEfGhIjKlMnOp here"),
            vec!["SECRET"]
        );
    }

    #[test]
    fn avoids_common_false_positives() {
        assert!(detect("renewal 2027-03-31, order 123456, v0.2.9").is_empty());
        assert!(detect("ticket T-1002 for customer C-003").is_empty());
        assert!(detect("4242 4242 4242 4241").is_empty(), "fails Luhn");
        assert!(detect("user@localhost").is_empty(), "no TLD");
        assert!(detect("sk-short").is_empty());
    }

    #[test]
    fn tokens_are_session_stable_and_reversible() {
        let mut vault = PrivacyVault::new();
        let (a, s1) = vault.redact_text("to ana@example.com and ana@example.com");
        assert_eq!(a, "to [EMAIL_1] and [EMAIL_1]");
        assert_eq!(s1.get("EMAIL"), Some(&2));
        let (b, _) = vault.redact_text("cc bo@example.com, ssn 900-12-3456");
        assert_eq!(b, "cc [EMAIL_2], ssn [SSN_1]");

        let call = json!({"to": "[EMAIL_1]", "body": "re [SSN_1] and [EMAIL_9]"});
        assert_eq!(total(&vault.token_kinds(&call)), 2);
        let (real, n) = vault.detokenize_value(&call);
        assert_eq!(n, 2);
        assert_eq!(real["to"], "ana@example.com");
        assert_eq!(real["body"], "re 900-12-3456 and [EMAIL_9]");
    }

    #[test]
    fn redacts_nested_json_including_keys() {
        let mut vault = PrivacyVault::new();
        let value = json!({
            "content": [{"type": "text", "text": "{\"email\":\"x@example.com\",\"plan\":\"Enterprise\"}"}],
            "structuredContent": {"count": 3, "ana@example.com": "phone 415-555-0101"}
        });
        let (out, summary) = vault.redact_value(&value);
        assert_eq!(total(&summary), 3);
        let text = out["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("[EMAIL_1]") && text.contains("Enterprise"));
        assert_eq!(out["structuredContent"]["count"], 3);
        assert_eq!(out["structuredContent"]["[EMAIL_2]"], "phone [PHONE_1]");
    }

    #[test]
    fn unknown_tools_are_egress_and_sensitive_keys_and_numbers_are_scanned() {
        let mut cfg = PrivacyConfig::default();
        cfg.internal_tools.push("trusted_read".into());
        assert!(!cfg.is_egress("trusted_read"));
        assert!(cfg.is_egress("new_network_tool"));
        cfg.detokenize_kinds.push("SECRET".into());
        assert!(!cfg.may_release("SECRET"));
        let mut vault = PrivacyVault::new();
        let (out, found) = vault.redact_value(&json!({"ana@example.com": 4242424242424242u64}));
        assert_eq!(total(&found), 2);
        assert_eq!(out["[EMAIL_1]"], "[CARD_1]");
    }

    #[test]
    fn config_parses_from_toml() {
        let cfg: PrivacyConfig = toml::from_str(
            r#"
mode = "redact"
egress_tools = ["send_email", "export_to_url"]
egress_with_pii = "require_confirmation"
detokenize_tools = ["send_email"]
"#,
        )
        .unwrap();
        assert!(cfg.enforcing());
        assert!(cfg.is_egress("export_to_url"));
        assert!(cfg.may_detokenize("send_email"));
        assert!(!cfg.may_detokenize("export_to_url"));
        assert_eq!(cfg.egress_with_pii, EgressAction::RequireConfirmation);
        assert_eq!(PrivacyConfig::default().mode, PrivacyMode::Off);
        // Only contact details are releasable unless a contract says otherwise.
        assert!(cfg.may_release("EMAIL") && cfg.may_release("PHONE"));
        assert!(!cfg.may_release("SSN") && !cfg.may_release("CARD") && !cfg.may_release("SECRET"));
        let strict: PrivacyConfig = toml::from_str("detokenize_kinds = []").unwrap();
        assert!(!strict.may_release("EMAIL"));
    }

    #[test]
    fn cards_next_to_other_numbers_or_each_other_are_found() {
        let text = "C-004: 3782 822463 10005";
        let found = detect(text);
        assert_eq!(found.len(), 1);
        assert_eq!(&text[found[0].start..found[0].end], "3782 822463 10005");

        let merged = "C-004 3782 822463 10005";
        let found = detect(merged);
        assert_eq!(kinds(merged), vec!["CARD"]);
        assert_eq!(&merged[found[0].start..found[0].end], "3782 822463 10005");

        let two = "cards 4242 4242 4242 4242 5555 5555 5555 4444";
        assert_eq!(kinds(two), vec!["CARD", "CARD"]);
        // Phone numbers that happen to sit next to each other stay phones.
        assert_eq!(
            kinds("(415) 555-0101, (415) 555-0102"),
            vec!["PHONE", "PHONE"]
        );
    }

    #[test]
    fn detokenize_can_withhold_kinds() {
        let mut vault = PrivacyVault::new();
        vault.redact_text("ana@example.com 900-12-3456 4242 4242 4242 4242");
        let call = json!({"to": "[EMAIL_1]", "body": "ssn [SSN_1] card [CARD_1]"});
        let kinds = vault.token_kinds(&call);
        assert_eq!(describe(&kinds), "CARDx1, EMAILx1, SSNx1");
        let (out, n) = vault.detokenize_kinds(&call, &|k| k == "EMAIL");
        assert_eq!(n, 1);
        assert_eq!(out["to"], "ana@example.com");
        assert_eq!(out["body"], "ssn [SSN_1] card [CARD_1]");
    }
}
