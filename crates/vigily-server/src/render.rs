//! What each kind of channel receives: one [`Message`] rendered as a Slack Block Kit message, a
//! Teams Adaptive Card, a Discord embed, vigily's webhook document or an e-mail.
//!
//! A prompt drift alert adds a prompt section: the name and versions, the label or pair compared,
//! the level or behavioural verdict, at most three explanation lines and a link to the diff. The
//! template text is never part of a message: prompts can be confidential, and a receiver that
//! needs it fetches the diff with a token.

use serde_json::{json, Value};
use vigily_api::evals::{Alert, AlertKind, Severity};
use vigily_api::notifications::{ChannelKind, WebhookAlert, WebhookPayload};
use vigily_api::prompt_drift::{BehaviourVerdict, DriftLevel};

/// An alert as people read it, whatever the channel.
#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub alert_id: String,
    /// `behaviour_drift`, `data_drift`, `schedule_failed`, `connector_failed`, or `test`.
    pub kind: String,
    /// `Evaluation regression`, `Data drift`, `Schedule failed`, `Connector failed`, `Test`.
    pub kind_label: String,
    /// `warning` or `critical`.
    pub severity: String,
    pub title: String,
    /// What changed: the metric, its value against the baseline.
    pub detail: String,
    pub suite: Option<String>,
    pub run_id: Option<String>,
    pub schedule: Option<String>,
    /// UTC microseconds.
    pub created_at: i64,
    pub dedupe: String,
    /// The alert's page in the web app, when the engine knows its address.
    pub link: Option<String>,
    pub test: bool,
    /// Prompt drift alerts: what changed.
    pub prompt: Option<PromptSection>,
    /// Slow drift: the run at the estimated change point.
    pub change_run: Option<String>,
    /// Slow drift on a prompt suite: the prompt's name.
    pub trend_prompt: Option<String>,
}

/// The prompt part of a prompt drift message.
#[derive(Clone, Debug, PartialEq)]
pub struct PromptSection {
    pub name: String,
    pub from: u32,
    pub to: u32,
    /// `previous`, `label:production`, `cumulative`.
    pub pair: String,
    pub level: Option<DriftLevel>,
    pub behaviour: Option<BehaviourVerdict>,
    /// At most three lines.
    pub explanation: Vec<String>,
}

impl PromptSection {
    /// `support/answer v7 → v8`.
    pub fn versions(&self) -> String {
        format!("{} v{} → v{}", self.name, self.from, self.to)
    }

    /// `production`, `previous version`, `cumulative`.
    pub fn compared_with(&self) -> String {
        match self.pair.as_str() {
            "previous" => "previous version".into(),
            p => p.strip_prefix("label:").unwrap_or(p).to_string(),
        }
    }

    /// `regressed`, or `not evaluated yet`.
    pub fn behaviour_text(&self) -> String {
        match self.behaviour {
            Some(BehaviourVerdict::NoChange) => "no change".into(),
            Some(b) => b.as_str().into(),
            None => "not evaluated yet".into(),
        }
    }
}

fn kind_name(k: AlertKind) -> &'static str {
    match k {
        AlertKind::BehaviourDrift => "behaviour_drift",
        AlertKind::DataDrift => "data_drift",
        AlertKind::ScheduleFailed => "schedule_failed",
        AlertKind::PromptDrift => "prompt_drift",
        AlertKind::ConnectorFailed => "connector_failed",
        AlertKind::Unknown => "unknown",
    }
}

fn kind_label(k: AlertKind) -> &'static str {
    match k {
        AlertKind::BehaviourDrift => "Evaluation regression",
        AlertKind::DataDrift => "Data drift",
        AlertKind::ScheduleFailed => "Schedule failed",
        AlertKind::PromptDrift => "Prompt change",
        AlertKind::ConnectorFailed => "Connector failed",
        AlertKind::Unknown => "Alert",
    }
}

/// A path segment with everything but unreserved characters percent-encoded.
pub fn segment(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

impl Message {
    /// The message of `alert`, linking into the web app at `base` (without a trailing slash).
    pub fn of(alert: &Alert, base: Option<&str>) -> Self {
        let prompt = match (&alert.prompt, alert.prompt_versions, &alert.prompt_drift) {
            (Some(name), Some(v), Some(d)) => Some(PromptSection {
                name: name.clone(),
                from: v.from,
                to: v.to,
                pair: d.pair.clone(),
                level: d.level,
                behaviour: d.behaviour,
                explanation: d.explanation.iter().take(3).cloned().collect(),
            }),
            _ => None,
        };
        let trend = alert.trend == Some(true);
        let trend_prompt = alert.prompt.clone().filter(|_| trend);
        let path = match (&alert.suite, &alert.schedule, alert.kind, &prompt) {
            _ if trend_prompt.is_some() => {
                format!(
                    "/prompts/{}",
                    segment(trend_prompt.as_deref().unwrap_or_default())
                )
            }
            (_, _, AlertKind::PromptDrift, Some(p)) => format!(
                "/prompts/{}/diff?from={}&to={}",
                segment(&p.name),
                p.from,
                p.to
            ),
            (_, Some(s), AlertKind::ScheduleFailed, _) => format!("/schedules/{}", segment(s)),
            (Some(k), _, _, _) => format!("/drift/{}", segment(k)),
            _ => "/alerts".to_string(),
        };
        let kind_label = match (&prompt, alert.kind) {
            (Some(p), AlertKind::PromptDrift)
                if p.behaviour == Some(BehaviourVerdict::Regressed) =>
            {
                "Prompt regression"
            }
            _ if trend => "Slow drift",
            _ => kind_label(alert.kind),
        };
        Message {
            alert_id: alert.id.clone(),
            kind: kind_name(alert.kind).into(),
            kind_label: kind_label.into(),
            severity: match alert.severity {
                Severity::Warning => "warning".into(),
                Severity::Critical => "critical".into(),
            },
            title: alert.title.clone(),
            detail: alert.detail.clone(),
            suite: alert.suite.clone(),
            run_id: alert.run_id.clone(),
            schedule: alert.schedule.clone(),
            created_at: alert.created_at,
            dedupe: alert.dedupe.clone(),
            link: base.map(|b| format!("{}{path}", b.trim_end_matches('/'))),
            test: false,
            prompt,
            change_run: alert
                .change_point
                .as_ref()
                .filter(|_| trend)
                .map(|c| c.run_id.clone()),
            trend_prompt,
        }
    }

    /// A test message for channel `name`.
    pub fn test(name: &str, base: Option<&str>, now: i64) -> Self {
        Message {
            alert_id: "test".into(),
            kind: "test".into(),
            kind_label: "Test".into(),
            severity: "warning".into(),
            title: format!("Test alert for {name}"),
            detail: "This is a test sent from vigily to check that the channel works. Real alerts \
                     name what changed, such as a score against its baseline."
                .into(),
            suite: None,
            run_id: None,
            schedule: None,
            created_at: now,
            dedupe: format!("test/{now}"),
            link: base.map(|b| format!("{}/alerts", b.trim_end_matches('/'))),
            test: true,
            prompt: None,
            change_run: None,
            trend_prompt: None,
        }
    }

    /// `2026-11-16 09:30:00 UTC`.
    pub fn time(&self) -> String {
        chrono::DateTime::from_timestamp_micros(self.created_at)
            .map(|d| d.format("%Y-%m-%d %H:%M:%S UTC").to_string())
            .unwrap_or_default()
    }

    /// RFC 3339 in UTC.
    pub fn rfc3339(&self) -> String {
        chrono::DateTime::from_timestamp_micros(self.created_at)
            .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
            .unwrap_or_default()
    }

    fn severity_label(&self) -> &'static str {
        if self.severity == "critical" {
            "Critical"
        } else {
            "Warning"
        }
    }

    /// The names that place the alert: suite, run, schedule.
    pub fn facts(&self) -> Vec<(&'static str, String)> {
        let mut f = vec![
            ("Severity", self.severity_label().to_string()),
            ("Kind", self.kind_label.clone()),
        ];
        if let Some(s) = &self.suite {
            f.push(("Suite", s.clone()));
        }
        if let Some(r) = &self.run_id {
            f.push(("Run", r.clone()));
        }
        if let Some(s) = &self.schedule {
            f.push(("Schedule", s.clone()));
        }
        if let Some(c) = &self.change_run {
            f.push(("Change point", c.clone()));
        }
        if let Some(p) = &self.trend_prompt {
            f.push(("Prompt", p.clone()));
        }
        if let Some(p) = &self.prompt {
            f.push(("Prompt", p.versions()));
            f.push(("Compared with", p.compared_with()));
            if let Some(l) = p.level {
                f.push(("Level", l.as_str().into()));
            }
            f.push(("Behaviour", p.behaviour_text()));
        }
        f.push(("Time", self.time()));
        f
    }

    /// The explanation lines of a prompt drift alert.
    pub fn explanation(&self) -> &[String] {
        self.prompt
            .as_ref()
            .map_or(&[], |p| p.explanation.as_slice())
    }

    /// `[vigily] Critical: <title>`.
    pub fn subject(&self) -> String {
        format!("[vigily] {}: {}", self.severity_label(), self.title)
    }

    /// The plain-text form (e-mail).
    pub fn text(&self) -> String {
        let mut s = format!("{}\n\n{}\n\n", self.title, self.detail);
        for l in self.explanation() {
            s.push_str(&format!("- {l}\n"));
        }
        if !self.explanation().is_empty() {
            s.push('\n');
        }
        for (k, v) in self.facts() {
            s.push_str(&format!("{k}: {v}\n"));
        }
        if let Some(l) = &self.link {
            s.push_str(&format!("\nOpen in vigily: {l}\n"));
        }
        s
    }

    /// A simple HTML form (e-mail).
    pub fn html(&self) -> String {
        let e = escape_html;
        let color = if self.severity == "critical" {
            "#b42318"
        } else {
            "#b54708"
        };
        let rows: String = self
            .facts()
            .iter()
            .map(|(k, v)| {
                format!(
                    "<tr><td style=\"padding:2px 12px 2px 0;color:#555\">{}</td><td>{}</td></tr>",
                    e(k),
                    e(v)
                )
            })
            .collect();
        let link = self
            .link
            .as_ref()
            .map(|l| format!("<p><a href=\"{}\">Open in vigily</a></p>", e(l)))
            .unwrap_or_default();
        let lines: String = if self.explanation().is_empty() {
            String::new()
        } else {
            let items: String = self
                .explanation()
                .iter()
                .map(|l| format!("<li>{}</li>", e(l)))
                .collect();
            format!("<ul>{items}</ul>")
        };
        format!(
            "<!doctype html><html><body style=\"font-family:sans-serif;font-size:14px;color:#111\">\
             <p style=\"color:{color};font-weight:600;margin:0 0 4px\">{}</p>\
             <h2 style=\"margin:0 0 12px;font-size:18px\">{}</h2><p>{}</p>{lines}\
             <table style=\"border-collapse:collapse\">{rows}</table>{link}</body></html>",
            e(self.severity_label()),
            e(&self.title),
            e(&self.detail)
        )
    }

    pub fn webhook(&self) -> WebhookPayload {
        WebhookPayload {
            event: "vigily.alert".into(),
            schema: "vigily.alert/1".into(),
            test: self.test,
            alert: WebhookAlert {
                id: self.alert_id.clone(),
                kind: self.kind.clone(),
                severity: self.severity.clone(),
                title: self.title.clone(),
                detail: self.detail.clone(),
                suite: self.suite.clone(),
                run_id: self.run_id.clone(),
                schedule: self.schedule.clone(),
                created_at: self.created_at,
                time: self.rfc3339(),
                dedupe: self.dedupe.clone(),
                prompt: self
                    .prompt
                    .as_ref()
                    .map(|p| p.name.clone())
                    .or_else(|| self.trend_prompt.clone()),
                from_version: self.prompt.as_ref().map(|p| p.from),
                to_version: self.prompt.as_ref().map(|p| p.to),
                level: self
                    .prompt
                    .as_ref()
                    .and_then(|p| p.level)
                    .map(|l| l.as_str().into()),
                behaviour: self
                    .prompt
                    .as_ref()
                    .and_then(|p| p.behaviour)
                    .map(|b| b.as_str().into()),
                trend: self.change_run.is_some().then_some(true),
                change_run: self.change_run.clone(),
            },
            url: self.link.clone(),
        }
    }

    pub fn slack(&self) -> Value {
        let emoji = if self.severity == "critical" {
            ":red_circle:"
        } else {
            ":large_orange_circle:"
        };
        let fields: Vec<Value> = self
            .facts()
            .iter()
            .map(|(k, v)| json!({"type": "mrkdwn", "text": format!("*{k}*\n{}", slack_escape(v))}))
            .collect();
        let mut blocks = vec![
            json!({"type": "header", "text": {"type": "plain_text", "text": clip(&self.title, 150), "emoji": false}}),
            json!({"type": "section", "text": {"type": "mrkdwn", "text": format!("{emoji} {}", clip(&slack_escape(&self.detail), 2900))}}),
            json!({"type": "section", "fields": fields.into_iter().take(10).collect::<Vec<_>>()}),
        ];
        if !self.explanation().is_empty() {
            let text: Vec<String> = self
                .explanation()
                .iter()
                .map(|l| format!("• {}", slack_escape(l)))
                .collect();
            blocks.insert(
                2,
                json!({"type": "section", "text": {"type": "mrkdwn", "text": clip(&text.join("\n"), 2900)}}),
            );
        }
        if let Some(l) = &self.link {
            blocks.push(json!({"type": "actions", "elements": [
                {"type": "button", "text": {"type": "plain_text", "text": "Open in vigily"}, "url": l}
            ]}));
        }
        json!({
            "text": format!("{}: {}", self.severity_label(), self.title),
            "blocks": blocks,
        })
    }

    pub fn teams(&self) -> Value {
        let facts: Vec<Value> = self
            .facts()
            .iter()
            .map(|(k, v)| json!({"title": k, "value": v}))
            .collect();
        let mut card = json!({
            "$schema": "http://adaptivecards.io/schemas/adaptive-card.json",
            "type": "AdaptiveCard",
            "version": "1.4",
            "body": [
                {"type": "TextBlock", "text": self.severity_label(), "weight": "Bolder",
                 "color": if self.severity == "critical" { "Attention" } else { "Warning" }},
                {"type": "TextBlock", "text": self.title, "size": "Large", "weight": "Bolder", "wrap": true},
                {"type": "TextBlock", "text": self.detail, "wrap": true},
                {"type": "FactSet", "facts": facts},
            ],
        });
        if !self.explanation().is_empty() {
            let text: Vec<String> = self
                .explanation()
                .iter()
                .map(|l| format!("- {l}"))
                .collect();
            if let Some(body) = card["body"].as_array_mut() {
                body.insert(
                    3,
                    json!({"type": "TextBlock", "text": text.join("\r"), "wrap": true}),
                );
            }
        }
        if let Some(l) = &self.link {
            card["actions"] =
                json!([{"type": "Action.OpenUrl", "title": "Open in vigily", "url": l}]);
        }
        json!({
            "type": "message",
            "attachments": [{
                "contentType": "application/vnd.microsoft.card.adaptive",
                "contentUrl": null,
                "content": card,
            }],
        })
    }

    pub fn discord(&self) -> Value {
        let fields: Vec<Value> = self
            .facts()
            .iter()
            .filter(|(k, _)| *k != "Time")
            .map(|(k, v)| json!({"name": k, "value": clip(v, 1024), "inline": true}))
            .collect();
        let mut description = self.detail.clone();
        for l in self.explanation() {
            description.push_str(&format!("\n• {l}"));
        }
        let mut embed = json!({
            "title": clip(&self.title, 256),
            "description": clip(&description, 4000),
            "color": if self.severity == "critical" { 0xB4_23_18 } else { 0xB5_47_08 },
            "fields": fields,
            "timestamp": self.rfc3339(),
            "footer": {"text": "vigily"},
        });
        if let Some(l) = &self.link {
            embed["url"] = json!(l);
        }
        json!({
            "username": "vigily",
            "content": format!("{}: {}", self.severity_label(), clip(&self.title, 1800)),
            "embeds": [embed],
            "allowed_mentions": {"parse": []},
        })
    }

    /// The JSON body an HTTP channel of `kind` posts.
    pub fn body(&self, kind: ChannelKind) -> Value {
        match kind {
            ChannelKind::Slack => self.slack(),
            ChannelKind::Teams => self.teams(),
            ChannelKind::Discord => self.discord(),
            ChannelKind::Webhook | ChannelKind::Email => {
                serde_json::to_value(self.webhook()).unwrap_or_default()
            }
        }
    }
}

/// At most `n` characters, with `…` when cut.
fn clip(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut t: String = s.chars().take(n.saturating_sub(1)).collect();
        t.push('…');
        t
    }
}

/// Slack's mrkdwn escapes: `&`, `<` and `>`.
fn slack_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
}

fn escape_html(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&#39;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use vigily_api::prompt_drift::{PromptAlert, VersionPair};

    fn prompt_alert() -> Alert {
        Alert {
            id: "00001796000000000000-abcdef".into(),
            kind: AlertKind::PromptDrift,
            severity: Severity::Critical,
            title: "support/answer v8: major change against production v7".into(),
            detail: "support/answer v7 → v8 (production): major change; variable {{tone}} was \
                     removed; not evaluated yet."
                .into(),
            suite: None,
            run_id: None,
            schedule: None,
            created_at: 1_796_000_000_000_000,
            acknowledged_at: None,
            dedupe: "prompt/support/answer/7->8/static".into(),
            delivered: None,
            deliveries: None,
            experiment: None,
            suite_name: None,
            consecutive: None,
            prompt: Some("support/answer".into()),
            prompt_versions: Some(VersionPair { from: 7, to: 8 }),
            prompt_drift: Some(PromptAlert {
                pair: "label:production".into(),
                level: Some(DriftLevel::Major),
                behaviour: None,
                summary: String::new(),
                explanation: vec![
                    "Variable {{tone}} was removed; callers that pass it now lose it.".into(),
                    "System message rewritten: 18 % of its words changed.".into(),
                    "top_p 1.0 → 0.9.".into(),
                ],
            }),
            trend: None,
            change_point: None,
        }
    }

    #[test]
    fn prompt_alerts_carry_a_prompt_section_in_every_channel() {
        let m = Message::of(&prompt_alert(), Some("https://vigily.example.com/"));
        assert_eq!(m.kind, "prompt_drift");
        assert_eq!(
            m.link.as_deref(),
            Some("https://vigily.example.com/prompts/support%2Fanswer/diff?from=7&to=8")
        );
        let facts = m.facts();
        assert!(facts.contains(&("Prompt", "support/answer v7 → v8".into())));
        assert!(facts.contains(&("Compared with", "production".into())));
        assert!(facts.contains(&("Behaviour", "not evaluated yet".into())));
        let slack = m.slack().to_string();
        assert!(slack.contains("• top_p 1.0 → 0.9."), "{slack}");
        let teams = m.teams().to_string();
        assert!(teams.contains("- Variable {{tone}} was removed"), "{teams}");
        let discord = m.discord().to_string();
        assert!(discord.contains("• System message rewritten"), "{discord}");
        assert!(m.text().contains("- top_p 1.0 → 0.9.\n"));
        assert!(m.html().contains("<li>top_p 1.0 → 0.9.</li>"));
        let hook = serde_json::to_value(m.webhook()).unwrap();
        assert_eq!(hook["alert"]["prompt"], "support/answer");
        assert_eq!(hook["alert"]["from_version"], 7);
        assert_eq!(hook["alert"]["to_version"], 8);
        assert_eq!(hook["alert"]["level"], "major");
        assert!(hook["alert"].get("behaviour").is_none());
    }

    #[test]
    fn a_regression_is_labelled_as_one() {
        let mut a = prompt_alert();
        if let Some(d) = a.prompt_drift.as_mut() {
            d.behaviour = Some(BehaviourVerdict::Regressed);
        }
        let m = Message::of(&a, None);
        assert_eq!(m.kind_label, "Prompt regression");
        let hook = serde_json::to_value(m.webhook()).unwrap();
        assert_eq!(hook["alert"]["behaviour"], "regressed");
    }

    #[test]
    fn other_alerts_have_no_prompt_fields() {
        let mut a = prompt_alert();
        a.kind = AlertKind::BehaviourDrift;
        a.prompt = None;
        a.prompt_versions = None;
        a.prompt_drift = None;
        a.suite = Some("916d93593f1a".into());
        let m = Message::of(&a, Some("http://localhost:5800"));
        assert!(m.prompt.is_none());
        let hook = serde_json::to_value(m.webhook()).unwrap();
        assert!(hook["alert"].get("prompt").is_none());
        assert_eq!(
            m.link.as_deref(),
            Some("http://localhost:5800/drift/916d93593f1a")
        );
    }

    #[test]
    fn trend_alerts_name_their_change_point_and_prompt() {
        let mut a = prompt_alert();
        a.kind = AlertKind::BehaviourDrift;
        a.prompt_drift = None;
        a.suite = Some("0123456789ab".into());
        a.trend = Some(true);
        a.change_point = Some(vigily_api::evals::ChangePoint {
            run_id: "run-010".into(),
            created_at: 1_796_000_000_000_000,
            version: Some(10),
        });
        let m = Message::of(&a, Some("https://vigily.example.com"));
        assert_eq!(m.kind_label, "Slow drift");
        assert_eq!(
            m.link.as_deref(),
            Some("https://vigily.example.com/prompts/support%2Fanswer")
        );
        assert!(m.facts().contains(&("Change point", "run-010".into())));
        let w = serde_json::to_value(m.webhook()).unwrap();
        assert_eq!(w["alert"]["trend"], true);
        assert_eq!(w["alert"]["change_run"], "run-010");
        assert_eq!(w["alert"]["prompt"], "support/answer");
        // A suite's trend links to its drift page.
        a.prompt = None;
        a.prompt_versions = None;
        let m = Message::of(&a, Some("https://vigily.example.com"));
        assert_eq!(
            m.link.as_deref(),
            Some("https://vigily.example.com/drift/0123456789ab")
        );
        assert!(
            serde_json::to_value(Message::of(&prompt_alert(), None).webhook()).unwrap()["alert"]
                .get("trend")
                .is_none()
        );
    }
}
