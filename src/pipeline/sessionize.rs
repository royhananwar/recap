//! Sessionization: group chronological project events into work sessions.

use crate::models::{Event, Session};
use crate::util::{format_rfc3339, now_rfc3339, parse_rfc3339, sha256_hex};
use chrono::{DateTime, Duration, Utc};
use std::collections::BTreeMap;

/// Group key used for events without a project assignment.
const UNASSIGNED_KEY: &str = "__unassigned__";

/// A valid event paired with its parsed timestamps.
struct Parsed<'a> {
    event: &'a Event,
    started: DateTime<Utc>,
    /// `max(ended_at, started_at)`.
    ended: DateTime<Utc>,
}

/// Group events into sessions per project (unassigned events form their own group).
///
/// Events are ordered chronologically by parsed `started_at` and `id`; events with
/// unparseable timestamps are skipped. A new session starts when the next event
/// begins more than `gap_minutes` after the latest activity end seen so far in the
/// current session (a gap exactly equal to `gap_minutes` stays in the same session).
/// Sessions are returned sorted by `started_at` (tie: `id`).
pub fn sessionize(events: &[Event], gap_minutes: u32) -> Vec<Session> {
    let mut parsed: Vec<Parsed> = events
        .iter()
        .filter_map(|event| {
            let started = parse_rfc3339(&event.started_at)?;
            let ended = event
                .ended_at
                .as_deref()
                .and_then(parse_rfc3339)
                .map(|end| if end > started { end } else { started })
                .unwrap_or(started);
            Some(Parsed {
                event,
                started,
                ended,
            })
        })
        .collect();
    parsed.sort_by(|a, b| {
        a.started
            .cmp(&b.started)
            .then_with(|| a.event.id.cmp(&b.event.id))
    });

    let mut groups: BTreeMap<String, Vec<Parsed>> = BTreeMap::new();
    for item in parsed {
        let key = item
            .event
            .project_id
            .clone()
            .unwrap_or_else(|| UNASSIGNED_KEY.to_string());
        groups.entry(key).or_default().push(item);
    }

    let gap = Duration::minutes(gap_minutes as i64);
    let mut sessions: Vec<Session> = Vec::new();
    for (group_key, group) in groups {
        if group.is_empty() {
            continue;
        }
        let mut start_idx = 0usize;
        let mut max_end = group[0].ended;
        for idx in 1..group.len() {
            let next = &group[idx];
            if next.started - max_end > gap {
                sessions.push(build_session(&group_key, &group[start_idx..idx], max_end));
                start_idx = idx;
                max_end = next.ended;
            } else if next.ended > max_end {
                max_end = next.ended;
            }
        }
        sessions.push(build_session(&group_key, &group[start_idx..], max_end));
    }

    sessions.sort_by(|a, b| {
        a.started_at
            .cmp(&b.started_at)
            .then_with(|| a.id.cmp(&b.id))
    });
    sessions
}

fn build_session(group_key: &str, slice: &[Parsed<'_>], max_end: DateTime<Utc>) -> Session {
    let first = &slice[0];
    let id = format!(
        "ses_{}",
        &sha256_hex(&format!("{}|{}", first.event.id, group_key))[..12]
    );
    let project_id = if group_key == UNASSIGNED_KEY {
        None
    } else {
        first.event.project_id.clone()
    };
    Session {
        id,
        started_at: format_rfc3339(first.started),
        ended_at: format_rfc3339(max_end),
        project_id,
        summary: None,
        created_at: now_rfc3339(),
        event_ids: slice.iter().map(|p| p.event.id.clone()).collect(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::util::parse_rfc3339 as parse_ts;

    fn event(id: &str, project_id: Option<&str>, started_at: &str, ended_at: Option<&str>) -> Event {
        Event {
            id: id.to_string(),
            source: "claude_code".to_string(),
            kind: "prompt".to_string(),
            started_at: started_at.to_string(),
            ended_at: ended_at.map(str::to_string),
            project_id: project_id.map(str::to_string),
            title: None,
            payload_json: "{}".to_string(),
            confidence: 0.0,
            created_at: now_rfc3339(),
        }
    }

    fn expected_id(first_event_id: &str, group_key: &str) -> String {
        format!(
            "ses_{}",
            &sha256_hex(&format!("{first_event_id}|{group_key}"))[..12]
        )
    }

    #[test]
    fn empty_input_returns_no_sessions() {
        assert!(sessionize(&[], 25).is_empty());
    }

    #[test]
    fn gap_equal_to_threshold_stays_in_same_session() {
        // e1 ends 10:05, e2 starts 10:30 -> exactly 25 minutes.
        let events = vec![
            event("evt_1", Some("proj_a"), "2026-12-25T10:00:00Z", Some("2026-12-25T10:05:00Z")),
            event("evt_2", Some("proj_a"), "2026-12-25T10:30:00Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].event_ids, vec!["evt_1", "evt_2"]);
        assert_eq!(sessions[0].started_at, "2026-12-25T10:00:00Z");
        assert_eq!(sessions[0].ended_at, "2026-12-25T10:30:00Z");
        assert_eq!(sessions[0].project_id.as_deref(), Some("proj_a"));
    }

    #[test]
    fn gap_below_threshold_stays_in_same_session() {
        let events = vec![
            event("evt_1", Some("proj_a"), "2026-12-25T10:00:00Z", Some("2026-12-25T10:05:00Z")),
            event("evt_2", Some("proj_a"), "2026-12-25T10:29:59Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].event_ids, vec!["evt_1", "evt_2"]);
    }

    #[test]
    fn gap_above_threshold_starts_new_session() {
        let events = vec![
            event("evt_1", Some("proj_a"), "2026-12-25T10:00:00Z", Some("2026-12-25T10:05:00Z")),
            event("evt_2", Some("proj_a"), "2026-12-25T10:30:01Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].event_ids, vec!["evt_1"]);
        assert_eq!(sessions[0].started_at, "2026-12-25T10:00:00Z");
        assert_eq!(sessions[0].ended_at, "2026-12-25T10:05:00Z");
        assert_eq!(sessions[1].event_ids, vec!["evt_2"]);
        assert_eq!(sessions[1].started_at, "2026-12-25T10:30:01Z");
        assert_eq!(sessions[1].ended_at, "2026-12-25T10:30:01Z");
        assert_eq!(sessions[0].id, expected_id("evt_1", "proj_a"));
        assert_eq!(sessions[1].id, expected_id("evt_2", "proj_a"));
        assert_ne!(sessions[0].id, sessions[1].id);
    }

    #[test]
    fn gap_measured_from_ended_at_not_started_at() {
        // e1 lasts an hour; e2 starts 20 min after e1 ends -> same session.
        let events = vec![
            event("evt_1", Some("proj_a"), "2026-12-25T10:00:00Z", Some("2026-12-25T11:00:00Z")),
            event("evt_2", Some("proj_a"), "2026-12-25T11:20:00Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].event_ids, vec!["evt_1", "evt_2"]);
        assert_eq!(sessions[0].ended_at, "2026-12-25T11:20:00Z");
    }

    #[test]
    fn max_end_is_tracked_across_events_in_session() {
        // e2 extends the window to 11:00; e3 at 11:20 is still within 25 min.
        let events = vec![
            event("evt_1", Some("proj_a"), "2026-12-25T10:00:00Z", Some("2026-12-25T10:10:00Z")),
            event("evt_2", Some("proj_a"), "2026-12-25T10:20:00Z", Some("2026-12-25T11:00:00Z")),
            event("evt_3", Some("proj_a"), "2026-12-25T11:20:00Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].event_ids, vec!["evt_1", "evt_2", "evt_3"]);
        assert_eq!(sessions[0].ended_at, "2026-12-25T11:20:00Z");
    }

    #[test]
    fn earlier_ended_at_does_not_shrink_max_end() {
        // e2 is shorter than e1's ended_at; e3's gap is measured from e1's end.
        let events = vec![
            event("evt_1", Some("proj_a"), "2026-12-25T10:00:00Z", Some("2026-12-25T10:30:00Z")),
            event("evt_2", Some("proj_a"), "2026-12-25T10:05:00Z", Some("2026-12-25T10:06:00Z")),
            event("evt_3", Some("proj_a"), "2026-12-25T10:55:00Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].event_ids, vec!["evt_1", "evt_2", "evt_3"]);
        assert_eq!(sessions[0].ended_at, "2026-12-25T10:55:00Z");

        // 10:55:01 would be 25m01s after 10:30 -> new session.
        let events = vec![
            event("evt_1", Some("proj_a"), "2026-12-25T10:00:00Z", Some("2026-12-25T10:30:00Z")),
            event("evt_2", Some("proj_a"), "2026-12-25T10:05:00Z", Some("2026-12-25T10:06:00Z")),
            event("evt_3", Some("proj_a"), "2026-12-25T10:55:01Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].event_ids, vec!["evt_1", "evt_2"]);
        assert_eq!(sessions[0].ended_at, "2026-12-25T10:30:00Z");
        assert_eq!(sessions[1].event_ids, vec!["evt_3"]);
    }

    #[test]
    fn events_from_different_projects_never_merge() {
        let events = vec![
            event("evt_a1", Some("proj_a"), "2026-12-25T10:00:00Z", None),
            event("evt_b1", Some("proj_b"), "2026-12-25T10:01:00Z", None),
            event("evt_a2", Some("proj_a"), "2026-12-25T10:02:00Z", None),
            event("evt_b2", Some("proj_b"), "2026-12-25T10:03:00Z", None),
        ];
        let sessions = sessionize(&events, 60);
        assert_eq!(sessions.len(), 2);
        let a = sessions
            .iter()
            .find(|s| s.project_id.as_deref() == Some("proj_a"))
            .unwrap();
        let b = sessions
            .iter()
            .find(|s| s.project_id.as_deref() == Some("proj_b"))
            .unwrap();
        assert_eq!(a.event_ids, vec!["evt_a1", "evt_a2"]);
        assert_eq!(a.ended_at, "2026-12-25T10:02:00Z");
        assert_eq!(b.event_ids, vec!["evt_b1", "evt_b2"]);
        assert_eq!(b.ended_at, "2026-12-25T10:03:00Z");
    }

    #[test]
    fn unassigned_events_group_under_none_project() {
        let events = vec![
            event("evt_1", None, "2026-12-25T10:00:00Z", None),
            event("evt_2", None, "2026-12-25T10:10:00Z", None),
            event("evt_3", Some("proj_a"), "2026-12-25T10:05:00Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 2);
        let unassigned = sessions.iter().find(|s| s.project_id.is_none()).unwrap();
        assert_eq!(unassigned.event_ids, vec!["evt_1", "evt_2"]);
        assert_eq!(unassigned.id, expected_id("evt_1", "__unassigned__"));
        assert_eq!(unassigned.started_at, "2026-12-25T10:00:00Z");
        assert_eq!(unassigned.ended_at, "2026-12-25T10:10:00Z");
        let assigned = sessions
            .iter()
            .find(|s| s.project_id.as_deref() == Some("proj_a"))
            .unwrap();
        assert_eq!(assigned.event_ids, vec!["evt_3"]);
    }

    #[test]
    fn shuffled_input_is_sorted_chronologically() {
        let events = vec![
            event("evt_3", Some("proj_a"), "2026-12-25T10:30:00Z", None),
            event("evt_1", Some("proj_a"), "2026-12-25T10:00:00Z", None),
            event("evt_2", Some("proj_a"), "2026-12-25T10:10:00Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].event_ids, vec!["evt_1", "evt_2", "evt_3"]);
        assert_eq!(sessions[0].id, expected_id("evt_1", "proj_a"));
        assert_eq!(sessions[0].started_at, "2026-12-25T10:00:00Z");
    }

    #[test]
    fn sessions_are_sorted_by_started_at() {
        let events = vec![
            event("evt_b", Some("proj_b"), "2026-12-25T10:00:00Z", None),
            event("evt_a", Some("proj_a"), "2026-12-25T09:00:00Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 2);
        assert_eq!(sessions[0].project_id.as_deref(), Some("proj_a"));
        assert_eq!(sessions[1].project_id.as_deref(), Some("proj_b"));
        let mut expected = sessions.clone();
        expected.sort_by(|a, b| {
            a.started_at
                .cmp(&b.started_at)
                .then_with(|| a.id.cmp(&b.id))
        });
        assert_eq!(sessions, expected);
    }

    #[test]
    fn same_started_at_breaks_ties_by_event_id() {
        let events = vec![
            event("evt_z", Some("proj_a"), "2026-12-25T10:00:00Z", None),
            event("evt_a", Some("proj_a"), "2026-12-25T10:00:00Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].event_ids, vec!["evt_a", "evt_z"]);
        assert_eq!(sessions[0].id, expected_id("evt_a", "proj_a"));
    }

    #[test]
    fn timestamps_are_normalized_to_utc() {
        let events = vec![event(
            "evt_1",
            Some("proj_a"),
            "2026-12-25T17:00:00+07:00",
            Some("2026-12-25T17:10:00+07:00"),
        )];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].started_at, "2026-12-25T10:00:00Z");
        assert_eq!(sessions[0].ended_at, "2026-12-25T10:10:00Z");
    }

    #[test]
    fn sessions_have_shape_defaults_and_valid_created_at() {
        let events = vec![event(
            "evt_1",
            Some("proj_a"),
            "2026-12-25T10:00:00Z",
            Some("2026-12-25T10:05:00Z"),
        )];
        let sessions = sessionize(&events, 25);
        let session = &sessions[0];
        assert!(session.id.starts_with("ses_"));
        assert_eq!(session.id.len(), 4 + 12);
        assert!(session.summary.is_none());
        assert!(parse_ts(&session.created_at).is_some());
        assert!(parse_ts(&session.started_at).is_some());
        assert!(parse_ts(&session.ended_at).is_some());
        assert!(session.ended_at >= session.started_at);
    }

    #[test]
    fn invalid_timestamps_are_skipped() {
        let events = vec![
            event("evt_bad", Some("proj_a"), "not-a-timestamp", None),
            event("evt_good", Some("proj_a"), "2026-12-25T10:00:00Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].event_ids, vec!["evt_good"]);
    }

    #[test]
    fn unparseable_ended_at_falls_back_to_started_at() {
        let events = vec![
            event("evt_1", Some("proj_a"), "2026-12-25T10:00:00Z", Some("garbage")),
            event("evt_2", Some("proj_a"), "2026-12-25T10:20:00Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].event_ids, vec!["evt_1", "evt_2"]);
    }

    #[test]
    fn ended_at_before_started_at_is_ignored() {
        let events = vec![
            event("evt_1", Some("proj_a"), "2026-12-25T10:00:00Z", Some("2026-12-25T09:00:00Z")),
            event("evt_2", Some("proj_a"), "2026-12-25T10:20:00Z", None),
        ];
        let sessions = sessionize(&events, 25);
        assert_eq!(sessions.len(), 1);
        assert_eq!(sessions[0].ended_at, "2026-12-25T10:20:00Z");
    }
}
