//! What the schedules linked to a prompt did for each of its versions, and the pending slots of
//! linked schedules that were busy when a version arrived. The engine starts and queues the
//! schedules (`vigily-server`'s `prompt_watch`); this module keeps their records.
//!
//! **Keys.** `prl/{name}/{version:010}` holds a [`LinkedVersion`]. `prq/{schedule}/{name}` holds a
//! schedule's pending slot for a prompt ([`Pending`]): the one version that waits for the schedule's
//! current run to end. A newer change replaces it, and the version it held is marked
//! `superseded`. Names are stored with each `/` written as `%2F`.
//!
//! Records written before pending slots existed hold only `{at, runs}`; they read as `started`
//! with their runs, or, without runs, as `not_started` (a linked schedule was running then and the
//! version was not queued).

use serde::{Deserialize, Serialize};
use serde_json::Value;
use vigily_api::prompts::{LinkedSchedule, LinkedState, LinkedVersion};

use crate::{RecordStore, Result};

fn esc(name: &str) -> String {
    name.replace('/', "%2F")
}

/// The key of version `version`'s record.
pub fn version_key(name: &str, version: u32) -> String {
    format!("prl/{}/{version:010}", esc(name))
}

fn versions_prefix(name: &str) -> String {
    format!("prl/{}/", esc(name))
}

/// The key of `schedule`'s pending slot for prompt `name`.
pub fn slot_key(schedule: &str, name: &str) -> String {
    format!("prq/{}/{}", esc(schedule), esc(name))
}

/// The prefix of every pending slot.
pub const SLOTS: &str = "prq/";

/// A version waiting for a busy linked schedule.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Pending {
    pub schedule: String,
    pub prompt: String,
    pub version: u32,
    /// When it started to wait (UTC microseconds).
    pub at: i64,
}

/// A record as stored: the current shape, or the one written before pending slots existed.
#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Current(LinkedVersion),
    Legacy {
        at: i64,
        #[serde(default)]
        runs: Vec<(String, String)>,
    },
}

/// Reads a stored record; `None` when it cannot be read.
pub fn parse(v: Value) -> Option<LinkedVersion> {
    match serde_json::from_value::<Stored>(v).ok()? {
        Stored::Current(l) => Some(l),
        Stored::Legacy { at, runs } => {
            let mut l = LinkedVersion {
                state: LinkedState::NotStarted,
                at,
                schedules: runs
                    .into_iter()
                    .map(|(schedule, run)| LinkedSchedule {
                        schedule,
                        state: LinkedState::Started,
                        run: Some(run),
                        superseded_by: None,
                        at,
                    })
                    .collect(),
                superseded_by: None,
                note: String::new(),
            };
            summarize(&mut l);
            if l.schedules.is_empty() {
                l.note =
                    "No linked schedule started: one was running when this version arrived.".into();
            }
            Some(l)
        }
    }
}

/// The record of version `version`, when it has one.
pub async fn get(rs: &dyn RecordStore, name: &str, version: u32) -> Result<Option<LinkedVersion>> {
    Ok(rs.get(&version_key(name, version)).await?.and_then(parse))
}

/// Every version's record, by version.
pub async fn all(
    rs: &dyn RecordStore,
    name: &str,
) -> Result<std::collections::BTreeMap<u32, LinkedVersion>> {
    let prefix = versions_prefix(name);
    let mut out = std::collections::BTreeMap::new();
    for (k, v) in rs.scan(&prefix).await? {
        let Ok(version) = k[prefix.len()..].parse::<u32>() else {
            continue;
        };
        if let Some(l) = parse(v) {
            out.insert(version, l);
        }
    }
    Ok(out)
}

/// Sets the overall state, `superseded_by` and the note from the schedules' states. A
/// `first_version` record keeps its state and note.
pub fn summarize(l: &mut LinkedVersion) {
    if l.state == LinkedState::FirstVersion {
        l.note = "No earlier version to compare, so no linked schedule started.".into();
        l.superseded_by = None;
        return;
    }
    let any = |s: LinkedState| l.schedules.iter().any(|x| x.state == s);
    l.state = if any(LinkedState::Pending) {
        LinkedState::Pending
    } else if any(LinkedState::Started) {
        LinkedState::Started
    } else if any(LinkedState::Superseded) {
        LinkedState::Superseded
    } else {
        LinkedState::NotStarted
    };
    l.superseded_by = if l.state == LinkedState::Superseded {
        l.schedules.iter().filter_map(|x| x.superseded_by).max()
    } else {
        None
    };
    let lines: Vec<String> = l
        .schedules
        .iter()
        .map(|x| {
            let s = &x.schedule;
            match x.state {
                LinkedState::Started => match &x.run {
                    Some(r) => format!("{s} started (run {r})."),
                    None => format!("{s} started."),
                },
                LinkedState::Pending => {
                    format!("{s} was running; this version starts when that run ends.")
                }
                LinkedState::Superseded => format!(
                    "{s} did not run for this version: v{} took its place while {s} was running.",
                    x.superseded_by.unwrap_or_default()
                ),
                LinkedState::NotStarted | LinkedState::FirstVersion => {
                    format!("{s} did not start: it is disabled or no longer configured.")
                }
            }
        })
        .collect();
    l.note = lines.join(" ");
}

/// Stores records and slots together, and deletes the slots in `remove`, in one write.
pub async fn save(
    rs: &dyn RecordStore,
    name: &str,
    versions: &[(u32, &LinkedVersion)],
    slots: &[&Pending],
    remove: Vec<String>,
) -> Result<()> {
    let mut rows = Vec::new();
    for (version, l) in versions {
        rows.push((version_key(name, *version), to_value(*l)?));
    }
    for p in slots {
        rows.push((slot_key(&p.schedule, &p.prompt), to_value(*p)?));
    }
    if !rows.is_empty() {
        rs.put(rows).await?;
    }
    if !remove.is_empty() {
        rs.delete(remove).await?;
    }
    rs.flush().await
}

fn to_value<T: Serialize>(v: &T) -> Result<Value> {
    serde_json::to_value(v).map_err(|e| crate::Error::Storage(e.to_string()))
}

/// Every pending slot.
pub async fn slots(rs: &dyn RecordStore) -> Result<Vec<Pending>> {
    Ok(rs
        .scan(SLOTS)
        .await?
        .into_iter()
        .filter_map(|(_, v)| serde_json::from_value(v).ok())
        .collect())
}

/// Removes the records and pending slots of prompt `name` (when it is deleted).
pub async fn forget(rs: &dyn RecordStore, name: &str) -> Result<()> {
    let mut keys = rs.keys(&versions_prefix(name)).await?;
    keys.extend(
        slots(rs)
            .await?
            .into_iter()
            .filter(|p| p.prompt == name)
            .map(|p| slot_key(&p.schedule, &p.prompt)),
    );
    if !keys.is_empty() {
        rs.delete(keys).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn legacy_records_read_as_started_or_not_started() {
        let l = parse(json!({"at": 5, "runs": [["evals", "r1"]]})).unwrap();
        assert_eq!(l.state, LinkedState::Started);
        assert_eq!(l.schedules[0].run.as_deref(), Some("r1"));
        let l = parse(json!({"at": 5, "runs": []})).unwrap();
        assert_eq!(l.state, LinkedState::NotStarted);
        assert!(l.note.contains("was running"), "{}", l.note);
    }

    #[test]
    fn the_overall_state_follows_the_schedules() {
        let entry = |state, by| LinkedSchedule {
            schedule: "evals".into(),
            state,
            run: None,
            superseded_by: by,
            at: 1,
        };
        let mut l = LinkedVersion {
            state: LinkedState::NotStarted,
            at: 1,
            schedules: vec![entry(LinkedState::Superseded, Some(4))],
            superseded_by: None,
            note: String::new(),
        };
        summarize(&mut l);
        assert_eq!(
            (l.state, l.superseded_by),
            (LinkedState::Superseded, Some(4))
        );
        assert!(l.note.contains("v4 took its place"), "{}", l.note);
        l.schedules.push(entry(LinkedState::Pending, None));
        summarize(&mut l);
        assert_eq!((l.state, l.superseded_by), (LinkedState::Pending, None));
        l.state = LinkedState::FirstVersion;
        summarize(&mut l);
        assert_eq!(l.state, LinkedState::FirstVersion);
        assert!(l.note.starts_with("No earlier version to compare"));
    }
}
