//! End-to-end integration tests for the `recap` CLI.
//!
//! Each test runs the compiled `recap` binary through `assert_cmd` with a
//! fully isolated temp environment (see `tests/common/mod.rs`) and fixture
//! timestamps inside today's UTC day. The configured timezone is UTC, so the
//! day window is always `[00:00Z, 24:00Z)` and tests never depend on the
//! machine's local timezone.

mod common;

use chrono::{Datelike, Duration};
use common::{days_ago, today_utc, TestEnv, FAKE_SECRET};
use serde_json::{json, Value};
use std::process::Output;

/// Run `recap` with `args` and require a zero exit status.
fn run_ok(env: &TestEnv, args: &[&str]) -> Output {
    let output = env.cmd(args).output().expect("run recap binary");
    assert!(
        output.status.success(),
        "`recap {}` failed (status {:?})\n--- stdout ---\n{}\n--- stderr ---\n{}",
        args.join(" "),
        output.status.code(),
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

/// Remove the wall-clock `generated_at` field from a daily report value.
fn without_generated_at(mut report: Value) -> Value {
    if let Some(obj) = report.as_object_mut() {
        obj.remove("generated_at");
    }
    report
}

// ---------------------------------------------------------------------------
// 1. doctor
// ---------------------------------------------------------------------------

#[test]
fn doctor_reports_paths_and_database() {
    // Arrange
    let env = TestEnv::new();

    // Act
    let output = run_ok(&env, &["doctor"]);
    let stdout = stdout_of(&output);

    // Assert
    assert!(
        stdout.contains("recap "),
        "doctor should print the binary version:\n{stdout}"
    );
    let config_path = env.config_dir.join("config.toml").display().to_string();
    assert!(
        stdout.contains(&config_path),
        "doctor should print the config path {config_path}:\n{stdout}"
    );
    let db_path = env.db_path().display().to_string();
    assert!(
        stdout.contains(&db_path),
        "doctor should print the database path {db_path}:\n{stdout}"
    );
    for section in ["Claude Code", "OpenCode", "Git", "Chrome"] {
        assert!(
            stdout.contains(section),
            "doctor should report the {section} section:\n{stdout}"
        );
    }
}

// ---------------------------------------------------------------------------
// 2. config
// ---------------------------------------------------------------------------

#[test]
fn config_prints_effective_config() {
    // Arrange
    let env = TestEnv::new();

    // Act
    let output = run_ok(&env, &["config"]);
    let stdout = stdout_of(&output);

    // Assert
    assert!(
        stdout.contains("timezone = \"UTC\""),
        "effective config should show timezone = \"UTC\":\n{stdout}"
    );
    assert!(
        stdout.contains("provider = \"deterministic\""),
        "effective config should show the deterministic summarizer:\n{stdout}"
    );
}

// ---------------------------------------------------------------------------
// 3. today with Claude Code + Git
// ---------------------------------------------------------------------------

#[test]
fn today_with_claude_and_git() {
    // Arrange
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");

    // Act: raw rendering
    let raw_output = run_ok(&env, &["today", "--raw"]);
    let raw = stdout_of(&raw_output);
    let raw_stderr = stderr_of(&raw_output);

    // Assert: raw rendering
    assert!(raw.contains("demo-repo"), "expected project in raw output:\n{raw}");
    assert!(
        raw.contains("feat: add billing retry") || raw.contains("Fix the login redirect"),
        "expected commit subject or prompt in raw output:\n{raw}"
    );
    assert!(
        raw.contains("[evt_"),
        "expected at least one evt_ evidence line:\n{raw}"
    );
    assert!(
        !raw_stderr.to_lowercase().contains("error"),
        "stderr should not contain errors:\n{raw_stderr}"
    );

    // Act: JSON rendering
    let json_output = run_ok(&env, &["today", "--json"]);
    let report: Value =
        serde_json::from_str(&stdout_of(&json_output)).expect("--json must be valid JSON");

    // Assert: JSON rendering
    assert_eq!(
        report["projects"][0]["project"], "demo-repo",
        "first project should be demo-repo:\n{report:#}"
    );

    let mut bullets_checked = 0;
    for project in report["projects"].as_array().expect("projects array") {
        for section in ["completed", "in_progress", "loose_ends"] {
            let bullets = project[section].as_array().expect("bullet array");
            for bullet in bullets {
                bullets_checked += 1;
                let session_ids = bullet["session_ids"].as_array().expect("session_ids array");
                let event_ids = bullet["event_ids"].as_array().expect("event_ids array");
                assert!(
                    !session_ids.is_empty(),
                    "bullet should carry a session id: {bullet}"
                );
                assert!(
                    !event_ids.is_empty(),
                    "bullet should carry event ids: {bullet}"
                );
                for id in event_ids {
                    let id = id.as_str().expect("event id string");
                    assert_eq!(
                        env.event_count_for(id),
                        1,
                        "event id {id} referenced by a bullet must exist in the DB"
                    );
                }
            }
        }
    }
    assert!(
        bullets_checked > 0,
        "expected at least one report bullet:\n{report:#}"
    );
}

// ---------------------------------------------------------------------------
// 4. OpenCode v2 collector
// ---------------------------------------------------------------------------

#[test]
fn opencode_v2_activity_appears() {
    // Arrange: OpenCode v2 DB only (no Claude transcript)
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_opencode_v2_db(&repo, "Add billing webhook retry", "cargo test");

    // Act
    let output = run_ok(&env, &["today", "--raw"]);
    let raw = stdout_of(&output);

    // Assert
    assert!(raw.contains("demo-repo"), "expected project in raw output:\n{raw}");
    assert!(
        raw.contains("Add billing webhook retry")
            || raw.contains("cargo test")
            || raw.contains("Implemented retry"),
        "expected OpenCode activity in raw output:\n{raw}"
    );
}

// ---------------------------------------------------------------------------
// 5. Deterministic + idempotent reruns
// ---------------------------------------------------------------------------

#[test]
fn rerun_is_deterministic_and_idempotent() {
    // Arrange
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");

    // Act: two raw runs
    let first_raw = stdout_of(&run_ok(&env, &["today", "--raw"]));
    let count_after_first = env.event_count();
    assert!(count_after_first > 0, "expected events after first run");
    let second_raw = stdout_of(&run_ok(&env, &["today", "--raw"]));

    // Assert: raw output identical, no duplicate events
    assert_eq!(first_raw, second_raw, "raw output must be identical across runs");
    assert_eq!(
        env.event_count(),
        count_after_first,
        "second run must not duplicate events"
    );

    // Act: two JSON runs
    let json1: Value = serde_json::from_str(&stdout_of(&run_ok(&env, &["today", "--json"])))
        .expect("first --json is valid");
    let json2: Value = serde_json::from_str(&stdout_of(&run_ok(&env, &["today", "--json"])))
        .expect("second --json is valid");

    // Assert: report content is stable (generated_at is wall-clock time and is
    // covered by the ignored byte-identity test below).
    assert_eq!(
        without_generated_at(json1),
        without_generated_at(json2),
        "report content must be stable across runs"
    );
    assert_eq!(
        env.event_count(),
        count_after_first,
        "JSON runs must not duplicate events"
    );
}

/// `generated_at` is omitted from serialized reports, so two runs produce
/// byte-identical `--json` output even when they straddle a second.
#[test]
fn today_json_is_byte_identical_across_runs() {
    // Arrange
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");

    // Act
    let first = stdout_of(&run_ok(&env, &["today", "--json"]));
    let second = stdout_of(&run_ok(&env, &["today", "--json"]));

    // Assert
    assert_eq!(first, second, "--json output must be byte-identical across runs");
}

// ---------------------------------------------------------------------------
// 6. Project list, alias, rename, and --project filter
// ---------------------------------------------------------------------------

#[test]
fn project_filter_and_alias_rename() {
    // Arrange: seed events + projects
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    run_ok(&env, &["today"]);

    // Assert: projects lists demo-repo with a proj_ id
    let projects = stdout_of(&run_ok(&env, &["projects"]));
    assert!(projects.contains("demo-repo"), "projects output:\n{projects}");
    assert!(projects.contains("proj_"), "projects output:\n{projects}");

    // Act: add alias
    let alias_output = run_ok(&env, &["project", "alias", "demo-repo", "acme/demo"]);
    assert!(
        stdout_of(&alias_output).contains("acme/demo"),
        "alias command output:\n{}",
        stdout_of(&alias_output)
    );
    let projects = stdout_of(&run_ok(&env, &["projects"]));
    assert!(
        projects.contains("acme/demo"),
        "alias should be listed in projects:\n{projects}"
    );

    // Act: rename project
    run_ok(&env, &["project", "rename", "demo-repo", "Demo Repo"]);
    let projects = stdout_of(&run_ok(&env, &["projects"]));
    assert!(
        projects.contains("Demo Repo"),
        "renamed project should be listed:\n{projects}"
    );

    // Assert: --project resolves by new name
    let by_name = stdout_of(&run_ok(&env, &["today", "--project", "Demo Repo"]));
    assert!(
        by_name.contains("Demo Repo"),
        "--project by name should show the project:\n{by_name}"
    );
    assert!(
        by_name.contains("Fix the login redirect") || by_name.contains("feat: add billing retry"),
        "--project by name should include the project's bullets:\n{by_name}"
    );

    // Assert: --project resolves by alias
    let by_alias = stdout_of(&run_ok(&env, &["today", "--project", "acme/demo"]));
    assert!(
        by_alias.contains("Demo Repo"),
        "--project by alias should show the project:\n{by_alias}"
    );

    // Assert: unknown project fails with a clear error
    let missing = env
        .cmd(&["today", "--project", "nope"])
        .output()
        .expect("run recap");
    assert!(
        !missing.status.success(),
        "unknown --project must exit non-zero"
    );
    let stderr = stderr_of(&missing);
    assert!(
        stderr.contains("not found"),
        "unknown --project should explain the failure:\n{stderr}"
    );
}

// ---------------------------------------------------------------------------
// 7. reindex range idempotency
// ---------------------------------------------------------------------------

#[test]
fn reindex_range_is_idempotent() {
    // Arrange
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    let since = days_ago(1).format("%Y-%m-%d").to_string();
    let until = today_utc().format("%Y-%m-%d").to_string();

    // Act: first reindex
    let first = run_ok(&env, &["reindex", "--since", &since, "--until", &until]);
    let first_stdout = stdout_of(&first);
    let count_after_first = env.event_count();

    // Assert
    assert!(
        first_stdout.contains("events"),
        "reindex should summarize event counts:\n{first_stdout}"
    );
    assert!(count_after_first > 0, "expected events after reindex");

    // Act: second reindex over the same range
    let second = run_ok(&env, &["reindex", "--since", &since, "--until", &until]);
    let second_stdout = stdout_of(&second);

    // Assert: identical summary and no duplicate events
    assert_eq!(
        first_stdout, second_stdout,
        "reindex summary must be identical on rerun"
    );
    assert_eq!(
        env.event_count(),
        count_after_first,
        "second reindex must not duplicate events"
    );
}

// ---------------------------------------------------------------------------
// 8. timeline
// ---------------------------------------------------------------------------

#[test]
fn timeline_shows_sessions() {
    // Arrange
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");

    // Act: plain timeline
    let output = run_ok(&env, &["timeline"]);
    let stdout = stdout_of(&output);

    // Assert
    assert!(stdout.contains("demo-repo"), "timeline output:\n{stdout}");
    assert!(
        stdout.contains('['),
        "timeline should print a session short id:\n{stdout}"
    );

    // Act: JSON timeline
    let json_output = run_ok(&env, &["timeline", "--json"]);
    let payload: Value =
        serde_json::from_str(&stdout_of(&json_output)).expect("timeline --json must be valid");

    // Assert
    let days = payload["days"].as_array().expect("days array");
    assert!(!days.is_empty(), "timeline json should include today:\n{payload:#}");
    assert!(
        !days[0]["sessions"]
            .as_array()
            .expect("sessions array")
            .is_empty(),
        "timeline json should include sessions:\n{payload:#}"
    );
}

// ---------------------------------------------------------------------------
// 10. Secret redaction
// ---------------------------------------------------------------------------

#[test]
fn secrets_are_redacted() {
    // Arrange: fake key in the Claude prompt and the OpenCode command/input
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, &format!("Use key {FAKE_SECRET} to fix login"));
    env.add_opencode_v2_db(
        &repo,
        &format!("Add billing webhook retry with {FAKE_SECRET}"),
        &format!("curl -H 'Authorization: Bearer {FAKE_SECRET}' https://example.com"),
    );

    // Act + Assert: neither --raw nor --json leaks the key. The blocked Claude
    // session and the titled OpenCode session no longer surface the secret
    // text in the report at all, so redaction is verified where the value is
    // actually stored: the events table must hold [REDACTED], not the key.
    let cases: [&[&str]; 2] = [&["today", "--raw"], &["today", "--json"]];
    for args in cases {
        let output = run_ok(&env, args);
        let stdout = stdout_of(&output);
        assert!(
            !stdout.contains(FAKE_SECRET),
            "secret leaked in `recap {}` output:\n{stdout}",
            args.join(" ")
        );
    }

    // Assert: no full key stored in the events table, and the stored rows were
    // actually redacted (marker present) rather than merely dropped.
    assert_eq!(
        env.event_rows_containing(FAKE_SECRET),
        0,
        "secret leaked into the events table"
    );
    assert!(
        env.event_rows_containing("[REDACTED]") > 0,
        "expected stored events to contain redaction markers"
    );
}

// ---------------------------------------------------------------------------
// 11. Explicit date argument + blank day
// ---------------------------------------------------------------------------

#[test]
fn date_argument_and_blank_day() {
    // Arrange
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    let today = today_utc().format("%Y-%m-%d").to_string();
    let yesterday = days_ago(1).format("%Y-%m-%d").to_string();

    // Act: a day with no activity
    let blank = run_ok(&env, &[yesterday.as_str()]);
    let blank_stdout = stdout_of(&blank);

    // Assert
    assert!(
        blank_stdout.contains("No activity recorded for this day."),
        "blank day output:\n{blank_stdout}"
    );

    // Act: explicit today date vs `recap today`
    let explicit_today = stdout_of(&run_ok(&env, &[today.as_str()]));
    let today_cmd = stdout_of(&run_ok(&env, &["today"]));

    // Assert: identical plain output
    assert_eq!(
        explicit_today, today_cmd,
        "`recap <today>` should match `recap today`"
    );
}

// ---------------------------------------------------------------------------
// 11. GitLab activity via the glab CLI (M3)
// ---------------------------------------------------------------------------

/// GitLab `/events` fixture: four in-window events for project 42
/// (`royhananwar/demo-repo`) plus one out-of-window event that must be ignored.
fn gitlab_events_fixture() -> Value {
    let today = today_utc().format("%Y-%m-%d").to_string();
    let yesterday = days_ago(1).format("%Y-%m-%d").to_string();
    json!([
        {
            "id": 9001,
            "action_name": "pushed to",
            "target_type": "Project",
            "target_title": "demo-repo",
            "project_id": 42,
            "created_at": format!("{today}T11:00:00.000Z"),
            "push_data": {
                "commit_count": 1,
                "ref": "main",
                "commit_title": "feat: add billing retry",
                "commit_to": "abc123def456",
                "ref_type": "branch",
                "action": "pushed"
            }
        },
        {
            "id": 9002,
            "action_name": "accepted",
            "target_type": "MergeRequest",
            "target_iid": 7,
            "target_title": "Add billing retry",
            "project_id": 42,
            "created_at": format!("{today}T11:10:00.000Z")
        },
        {
            "id": 9003,
            "action_name": "closed",
            "target_type": "Issue",
            "target_iid": 3,
            "target_title": "Fix login redirect",
            "project_id": 42,
            "created_at": format!("{today}T11:20:00.000Z")
        },
        {
            "id": 9004,
            "action_name": "commented",
            "target_type": "Note",
            "target_title": "Add billing retry",
            "project_id": 42,
            "created_at": format!("{today}T11:30:00.000Z")
        },
        {
            "id": 9005,
            "action_name": "pushed to",
            "target_type": "Project",
            "target_title": "demo-repo",
            "project_id": 42,
            "created_at": format!("{yesterday}T11:00:00.000Z"),
            "push_data": {
                "commit_count": 1,
                "ref": "main",
                "commit_title": "old out of window commit",
                "commit_to": "deadbeef",
                "ref_type": "branch",
                "action": "pushed"
            }
        }
    ])
}

#[test]
fn gitlab_activity_appears_with_evidence() {
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.set_origin(&repo, "https://gitlab.com/royhananwar/demo-repo.git");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    let args_log = env.enable_fake_gitlab(gitlab_events_fixture(), false);

    let raw = stdout_of(&run_ok(&env, &["today", "--raw"]));

    // GitLab activity is rendered as bullets with commit titles and MR/issue text.
    assert!(
        raw.contains("GitLab: pushed to royhananwar/demo-repo:main — feat: add billing retry"),
        "raw output:\n{raw}"
    );
    assert!(raw.contains("GitLab: accepted MR !7: Add billing retry"), "raw output:\n{raw}");
    assert!(raw.contains("GitLab: closed issue #3: Fix login redirect"), "raw output:\n{raw}");
    assert!(
        raw.contains("GitLab: commented on Note: Add billing retry"),
        "raw output:\n{raw}"
    );
    // Evidence lines exist for the GitLab events.
    assert!(
        raw.lines().any(|l| l.trim_start().starts_with("- [evt_") && l.contains("gitlab_push")),
        "missing gitlab evidence line:\n{raw}"
    );
    // The out-of-window event is not collected.
    assert!(!raw.contains("old out of window commit"), "out-of-window event leaked:\n{raw}");
    assert_eq!(env.event_rows_containing("old out of window commit"), 0);

    // The fake glab was called with the events endpoint and the project lookup.
    let calls = std::fs::read_to_string(&args_log).expect("glab args log");
    assert!(calls.contains("events?"), "calls:\n{calls}");
    assert!(calls.contains("projects/42"), "calls:\n{calls}");
}

#[test]
fn gitlab_activity_is_assigned_to_project_by_origin_remote() {
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.set_origin(&repo, "https://gitlab.com/royhananwar/demo-repo.git");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    env.enable_fake_gitlab(gitlab_events_fixture(), false);

    let stdout = stdout_of(&run_ok(&env, &["today", "--json"]));
    let report: Value = serde_json::from_str(&stdout).expect("valid report JSON");
    let projects = report["projects"].as_array().expect("projects array");
    let demo = projects
        .iter()
        .find(|p| p["project"] == "demo-repo")
        .unwrap_or_else(|| panic!("demo-repo project missing from report:\n{stdout}"));
    let completed = demo["completed"].as_array().expect("completed array");
    let texts: Vec<&str> = completed.iter().filter_map(|b| b["text"].as_str()).collect();
    assert!(
        texts.iter().any(|t| t.starts_with("GitLab: pushed to royhananwar/demo-repo:main")),
        "GitLab push bullet not under demo-repo: {texts:?}"
    );
    assert!(
        texts.iter().any(|t| *t == "GitLab: accepted MR !7: Add billing retry"),
        "GitLab MR bullet not under demo-repo: {texts:?}"
    );
    // Every GitLab bullet carries its event id as evidence.
    for bullet in completed {
        if bullet["text"].as_str().unwrap_or("").starts_with("GitLab: ") {
            let ids = bullet["event_ids"].as_array().expect("event_ids");
            assert_eq!(ids.len(), 1, "expected one evidence id per activity bullet");
            assert!(ids[0].as_str().unwrap_or("").starts_with("evt_"));
            assert!(!bullet["session_ids"].as_array().expect("session_ids").is_empty());
        }
    }
    // Nothing GitLab-shaped leaked into Unassigned.
    if let Some(unassigned) = projects.iter().find(|p| p["project"] == "Unassigned") {
        let texts: Vec<&str> = unassigned["completed"]
            .as_array()
            .map(|a| a.iter().filter_map(|b| b["text"].as_str()).collect())
            .unwrap_or_default();
        assert!(
            !texts.iter().any(|t| t.starts_with("GitLab: ")),
            "GitLab bullet landed in Unassigned: {texts:?}"
        );
    }
}

#[test]
fn gitlab_rerun_is_idempotent() {
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.set_origin(&repo, "https://gitlab.com/royhananwar/demo-repo.git");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    env.enable_fake_gitlab(gitlab_events_fixture(), false);

    let first = stdout_of(&run_ok(&env, &["today", "--raw"]));
    let count_after_first = env.event_count();
    let second = stdout_of(&run_ok(&env, &["today", "--raw"]));
    let count_after_second = env.event_count();

    assert_eq!(first, second, "`recap today --raw` must be stable across runs");
    assert_eq!(count_after_second, count_after_first, "rerun must not duplicate events");
    // Four in-window GitLab events are stored exactly once each
    // (the out-of-window event with id 9005 is not collected).
    assert_eq!(env.event_count_for_source("gitlab"), 4);
}

#[test]
fn gitlab_failure_is_isolated() {
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    env.enable_fake_gitlab(json!([]), true);

    let output = run_ok(&env, &["today"]);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);

    assert!(
        stderr.contains("warning: gitlab:"),
        "expected isolated gitlab warning, stderr:\n{stderr}"
    );
    // Other sources still produce a report (git commit + Claude session).
    assert!(stdout.contains("demo-repo"), "report missing other sources:\n{stdout}");
    assert!(
        stdout.contains("feat: add billing retry") || stdout.contains("Fix the login redirect"),
        "report should still contain local activity:\n{stdout}"
    );
    // Doctor still works and reports GitLab as enabled.
    let doctor = stdout_of(&run_ok(&env, &["doctor"]));
    assert!(doctor.contains("GitLab:"), "doctor:\n{doctor}");
    assert!(doctor.contains("enabled: true"), "doctor:\n{doctor}");
}

#[test]
fn gitlab_is_disabled_by_default_in_doctor() {
    let env = TestEnv::new();
    let doctor = stdout_of(&run_ok(&env, &["doctor"]));
    assert!(doctor.contains("GitLab:"), "doctor:\n{doctor}");
    let section = doctor
        .split("GitLab:")
        .nth(1)
        .and_then(|rest| rest.split("Git:").next())
        .unwrap_or("");
    assert!(
        section.contains("enabled: false"),
        "GitLab must be opt-in by default, doctor section:\n{section}"
    );
}

// ---------------------------------------------------------------------------
// 12. Optional LLM phrasing via OpenCode Go (M5) — mock server, no network
// ---------------------------------------------------------------------------

use common::{MockLlm, MockRequest};

/// Handler for a well-behaved fake OpenCode Go API.
/// - `/v1/usage` → the documented meter shape (30% / 10% / 25%)
/// - `/v1/models` → a Go model list containing `deepseek-v4.1-flash`
/// - `/chat/completions` → session rephrase or report bullet rephrase
fn standard_llm_handler() -> impl Fn(&str, &str) -> (u16, String) + Send + Sync + 'static {
    |path: &str, body: &str| -> (u16, String) {
        if path.ends_with("/v1/usage") {
            (
                200,
                json!({
                    "usage": {
                        "rolling": {"status": "ok", "percent": 30, "resetsAt": "2026-12-25T15:00:00.000Z"},
                        "weekly": {"status": "ok", "percent": 10, "resetsAt": "2026-12-28T00:00:00.000Z"},
                        "monthly": {"status": "ok", "percent": 25, "resetsAt": "2027-01-01T00:00:00.000Z"}
                    }
                })
                .to_string(),
            )
        } else if path.ends_with("/v1/models") {
            (
                200,
                json!({
                    "object": "list",
                    "data": [
                        {"id": "deepseek-v4.1-flash", "name": "DeepSeek V4.1 Flash 1214", "type": "chat",
                         "go": {"zdr": true, "training": false, "featured": true}},
                        {"id": "other-model", "name": "Other Model", "type": "chat",
                         "go": {"zdr": true, "training": false}}
                    ]
                })
                .to_string(),
            )
        } else if path.ends_with("/chat/completions") {
            // The model is handed the collated day digest (projects -> sessions ->
            // commits/files/activity) and returns the human-language recap.
            let parsed: Value = serde_json::from_str(body).unwrap_or(Value::Null);
            let system = parsed["messages"]
                .as_array()
                .and_then(|m| m.iter().find(|x| x["role"] == "system"))
                .and_then(|x| x["content"].as_str())
                .unwrap_or("")
                .to_string();
            let user = parsed["messages"]
                .as_array()
                .and_then(|m| m.iter().find(|x| x["role"] == "user"))
                .and_then(|x| x["content"].as_str())
                .unwrap_or("")
                .to_string();
            let content = if system.contains("daily recap from structured activity facts") {
                let digest: Value = serde_json::from_str(&user).unwrap_or(Value::Null);
                let projects: Vec<Value> = digest["projects"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|p| {
                        let name = p["project"].as_str().unwrap_or("unknown").to_string();
                        let sessions: Vec<String> = p["sessions"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default()
                            .iter()
                            .map(|s| s["session"].as_str().unwrap_or("").to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        let commit_total: i64 = p["sessions"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default()
                            .iter()
                            .map(|s| s["commit_count"].as_i64().unwrap_or(0))
                            .sum();
                        let count_note = format!(
                            "Collated {name}: {commit_total} commit(s) across {} session(s)",
                            sessions.len()
                        );
                        json!({
                            "project": name,
                            "bullets": [
                                {"text": count_note, "sessions": sessions.clone()},
                                {"text": format!("Wrapped up {name} work"), "sessions": sessions.clone()}
                            ]
                        })
                    })
                    .collect();
                json!({ "projects": projects }).to_string()
            } else if system.contains("weekly recap from structured activity facts") {
                let digest: Value = serde_json::from_str(&user).unwrap_or(Value::Null);
                let projects: Vec<Value> = digest["projects"]
                    .as_array()
                    .cloned()
                    .unwrap_or_default()
                    .iter()
                    .map(|p| {
                        let name = p["project"].as_str().unwrap_or("unknown").to_string();
                        let sessions: Vec<String> = p["sessions"]
                            .as_array()
                            .cloned()
                            .unwrap_or_default()
                            .iter()
                            .map(|s| s["session"].as_str().unwrap_or("").to_string())
                            .filter(|s| !s.is_empty())
                            .collect();
                        json!({
                            "project": name,
                            "theme": format!("Theme for {name}"),
                            "bullets": [{
                                "text": format!("Weekly summary for {name}"),
                                "sessions": sessions
                            }]
                        })
                    })
                    .collect();
                let next_project = digest["projects"]
                    .as_array()
                    .and_then(|p| p.first())
                    .and_then(|p| p["project"].as_str())
                    .unwrap_or("work")
                    .to_string();
                json!({
                    "projects": projects,
                    "recurring_blockers": [],
                    "next_week": [{
                        "text": format!("Continue {next_project} work"),
                        "kind": "continue"
                    }]
                })
                .to_string()
            } else if system.contains("standup update from structured activity facts") {
                let digest: Value = serde_json::from_str(&user).unwrap_or(Value::Null);
                let section = |key: &str| -> Vec<Value> {
                    digest[key]["projects"]
                        .as_array()
                        .cloned()
                        .unwrap_or_default()
                        .iter()
                        .map(|p| {
                            let name = p["project"].as_str().unwrap_or("unknown").to_string();
                            let sessions: Vec<String> = p["sessions"]
                                .as_array()
                                .cloned()
                                .unwrap_or_default()
                                .iter()
                                .map(|s| s["session"].as_str().unwrap_or("").to_string())
                                .filter(|s| !s.is_empty())
                                .collect();
                            json!({
                                "project": name,
                                "bullets": [{
                                    "text": format!("Standup {key} for {name}"),
                                    "sessions": sessions
                                }]
                            })
                        })
                        .collect()
                };
                json!({
                    "yesterday": section("yesterday"),
                    "today": section("today"),
                    "blockers": []
                })
                .to_string()
            } else {
                json!({
                    "goal": "Shipped demo-repo work",
                    "outcome": "Completed the planned change and verified it"
                })
                .to_string()
            };
            (
                200,
                json!({"choices": [{"message": {"role": "assistant", "content": content}}]})
                    .to_string(),
            )
        } else {
            (404, json!({"error": {"message": "not found"}}).to_string())
        }
    }
}

/// Configure the summarizer to use the fake Go endpoint with the pinned model.
fn append_go_summarizer(env: &TestEnv) {
    env.append_config(
        r#"[summarizer]
provider = "opencode-go"
endpoint = "https://opencode.ai/inference/go/openai/v1"
model = "deepseek-v4.1-flash"
fallback = "deterministic"
"#,
    );
}

fn go_env_cmd(env: &TestEnv, mock: &MockLlm, args: &[&str]) -> assert_cmd::Command {
    let mut cmd = env.cmd(args);
    cmd.env("RECAP_OPENCODE_GO_BASE", mock.base_url())
        .env("RECAP_KEYCHAIN_DISABLE", "1")
        .env_remove("OPENCODE_API_KEY");
    cmd
}

#[test]
fn llm_status_without_key_shows_deterministic_hint() {
    let env = TestEnv::new();
    let out = stdout_of(&run_ok(&env, &["llm", "status"]));
    assert!(out.contains("LLM phrasing"), "status:\n{out}");
    assert!(out.contains("provider: deterministic"), "status:\n{out}");
    assert!(out.contains("api key:  not found"), "status:\n{out}");
    assert!(out.contains("recap llm connect"), "status:\n{out}");
}

#[test]
fn doctor_shows_llm_summarizer_section() {
    let env = TestEnv::new();
    let out = stdout_of(&run_ok(&env, &["doctor"]));
    assert!(out.contains("LLM summarizer:"), "doctor:\n{out}");
    assert!(out.contains("provider: deterministic"), "doctor:\n{out}");
    assert!(
        out.contains("api key: not found (deterministic fallback)"),
        "doctor:\n{out}"
    );
}

#[test]
fn llm_connect_status_and_disconnect_with_mock_go() {
    let env = TestEnv::new();
    let mock = MockLlm::start(standard_llm_handler());
    let key = "oc_sk_test_fake_key_123";

    // Connect: the key arrives on stdin (piped), not as an argument.
    let output = go_env_cmd(&env, &mock, &["llm", "connect"])
        .write_stdin(format!("{key}\n"))
        .output()
        .expect("run recap llm connect");
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert!(output.status.success(), "connect failed:\n{stdout}\n{stderr}");
    assert!(stdout.contains("Connected to OpenCode Go"), "stdout:\n{stdout}");
    assert!(stdout.contains("model:    deepseek-v4.1-flash"), "stdout:\n{stdout}");
    assert!(stdout.contains("key:      key file"), "stdout:\n{stdout}");
    assert!(
        stdout.contains("usage:    rolling 30% · weekly 10% · monthly 25%"),
        "stdout:\n{stdout}"
    );

    // The key is validated against /v1/usage and sent as a bearer token.
    let reqs = mock.requests();
    let usage_req = reqs
        .iter()
        .find(|r| r.path.ends_with("/v1/usage"))
        .unwrap_or_else(|| panic!("no usage request: {reqs:?}"));
    assert_eq!(
        usage_req.headers.get("authorization").map(String::as_str),
        Some(format!("Bearer {key}").as_str())
    );

    // Config was patched (comments/sections preserved) and never contains the key.
    let cfg = std::fs::read_to_string(env.config_path()).expect("read config");
    assert!(cfg.contains("provider = \"opencode-go\""), "config:\n{cfg}");
    assert!(
        cfg.contains("endpoint = \"https://opencode.ai/inference/go/openai/v1\""),
        "config:\n{cfg}"
    );
    assert!(cfg.contains("model = \"deepseek-v4.1-flash\""), "config:\n{cfg}");
    assert!(!cfg.contains(key), "API key leaked into config.toml");
    assert!(cfg.contains("[collectors.claude_code]"), "config sections lost:\n{cfg}");

    // Key file fallback (Keychain disabled in tests): content + 0600 permissions.
    let key_file = env.config_dir.join("opencode-go.key");
    assert_eq!(std::fs::read_to_string(&key_file).unwrap(), key);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&key_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    // Status: provider, model, key source and usage meters.
    let status = stdout_of(&go_env_cmd(&env, &mock, &["llm", "status"]).output().unwrap());
    assert!(status.contains("provider: opencode-go"), "status:\n{status}");
    assert!(status.contains("model:    deepseek-v4.1-flash"), "status:\n{status}");
    assert!(status.contains("api key:  key file"), "status:\n{status}");
    assert!(status.contains("rolling 30%"), "status:\n{status}");
    assert!(!status.contains(key), "API key leaked into status output");

    // Disconnect: removes the key and switches the provider back.
    let out = run_ok(&env, &["llm", "disconnect"]);
    assert!(stdout_of(&out).contains("Disconnected: removed the stored OpenCode Go key."));
    assert!(!key_file.exists(), "key file should be deleted");
    let cfg = std::fs::read_to_string(env.config_path()).expect("read config");
    assert!(cfg.contains("provider = \"deterministic\""), "config:\n{cfg}");
    let status = stdout_of(&run_ok(&env, &["llm", "status"]));
    assert!(status.contains("provider: deterministic"), "status:\n{status}");
    assert!(status.contains("recap llm connect"), "status:\n{status}");
}

#[test]
fn llm_connect_rejects_bad_key_and_unknown_model() {
    // Rejected key: /v1/usage returns 401.
    let env = TestEnv::new();
    let reject = |path: &str, _body: &str| -> (u16, String) {
        if path.ends_with("/v1/usage") {
            (
                401,
                json!({"error": {"type": "authentication_error", "message": "Invalid API key"}})
                    .to_string(),
            )
        } else {
            (200, json!({"object": "list", "data": []}).to_string())
        }
    };
    let mock = MockLlm::start(reject);
    let output = go_env_cmd(&env, &mock, &["llm", "connect"])
        .write_stdin("oc_sk_bad_key\n")
        .output()
        .unwrap();
    let stderr = stderr_of(&output);
    assert!(!output.status.success(), "bad key must fail");
    assert!(stderr.contains("rejected"), "stderr:\n{stderr}");
    assert!(!env.config_dir.join("opencode-go.key").exists());
    let cfg = std::fs::read_to_string(env.config_path()).unwrap();
    assert!(!cfg.contains("opencode-go"), "config must be unchanged:\n{cfg}");

    // Unknown model: the live model list wins, nothing is stored.
    let env = TestEnv::new();
    let mock = MockLlm::start(standard_llm_handler());
    let output = go_env_cmd(&env, &mock, &["llm", "connect", "--model", "nope"])
        .write_stdin("oc_sk_test_fake_key_123\n")
        .output()
        .unwrap();
    let stderr = stderr_of(&output);
    assert!(!output.status.success(), "unknown model must fail");
    assert!(stderr.contains("not offered"), "stderr:\n{stderr}");
    assert!(!env.config_dir.join("opencode-go.key").exists());

    // Explicit override of a model that IS offered is honored and written to config.
    let output = go_env_cmd(&env, &mock, &["llm", "connect", "--model", "other-model"])
        .write_stdin("oc_sk_test_fake_key_123\n")
        .output()
        .unwrap();
    let stdout = stdout_of(&output);
    assert!(output.status.success(), "stdout:\n{stdout}\nstderr:\n{}", stderr_of(&output));
    assert!(stdout.contains("model:    other-model"), "stdout:\n{stdout}");
    let cfg = std::fs::read_to_string(env.config_path()).unwrap();
    assert!(cfg.contains("model = \"other-model\""), "config:\n{cfg}");
}

#[test]
fn today_uses_mock_llm_and_preserves_evidence() {
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    append_go_summarizer(&env);
    let mock = MockLlm::start(standard_llm_handler());
    let key = "oc_sk_test_fake_key_123";

    let output = env
        .cmd(&["today", "--raw"])
        .env("RECAP_OPENCODE_GO_BASE", mock.base_url())
        .env("RECAP_KEYCHAIN_DISABLE", "1")
        .env("OPENCODE_API_KEY", key)
        .output()
        .expect("run recap today");
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert!(output.status.success(), "today failed:\n{stderr}");

    // The LLM collates ALL facts for the day and writes the recap in one call;
    // its bullets replace the deterministic ones, not rephrase them.
    assert!(
        stdout.contains("Collated demo-repo: 1 commit(s) across 2 session(s)"),
        "composed recap bullet missing:\n{stdout}"
    );
    assert!(stdout.contains("Wrapped up demo-repo work"), "second composed bullet missing:\n{stdout}");
    assert!(
        !stdout.contains("feat: add billing retry — committed 1"),
        "deterministic bullet should have been replaced:\n{stdout}"
    );
    assert!(!stdout.contains("Blocked: permission denied"), "deterministic loose end should have been replaced:\n{stdout}");

    // Evidence lines and session ids survive composition (raw view traceable).
    assert!(
        stdout.lines().any(|l| l.trim_start().starts_with("- [evt_") && l.contains("git_commit")),
        "evidence lines missing:\n{stdout}"
    );
    let composed_line = stdout
        .lines()
        .find(|l| l.contains("Collated demo-repo"))
        .unwrap_or("");
    assert!(
        composed_line.contains('[') && composed_line.contains(']'),
        "session id tags missing on composed bullet: {composed_line}"
    );

    // Exactly one compose call, with Go-required headers and the collated digest.
    let chats: Vec<MockRequest> = mock
        .requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/chat/completions"))
        .collect();
    assert_eq!(chats.len(), 1, "expected a single recap composition call");
    let req = &chats[0];
    assert_eq!(
        req.headers.get("authorization").map(String::as_str),
        Some(format!("Bearer {key}").as_str()),
        "bearer auth header"
    );
    let session = req.headers.get("x-opencode-session").expect("x-opencode-session header");
    assert!(session.starts_with("ses_recap_"), "session header: {session}");
    let ua = req.headers.get("user-agent").expect("user-agent header");
    assert!(ua.starts_with("recap/"), "user-agent: {ua}");
    assert!(req.body.contains("\"model\":\"deepseek-v4.1-flash\""), "model in body");
    // The digest carries the collated facts (commits, files, session ids) ...
    assert!(req.body.contains("projects"), "digest projects missing");
    assert!(req.body.contains("commit_count"), "digest commit_count missing");
    assert!(req.body.contains("feat: add billing retry"), "commit subject missing from digest");
    assert!(req.body.contains("files_touched"), "digest files missing");
    assert!(req.body.contains("sessions"), "digest sessions missing");
    // ... and never raw event payloads.
    assert!(!req.body.contains("payload_json"), "raw payload leaked into request");
}

#[test]
fn no_llm_skips_the_provider() {
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    append_go_summarizer(&env);
    let mock = MockLlm::start(standard_llm_handler());

    let output = env
        .cmd(&["today", "--no-llm"])
        .env("RECAP_OPENCODE_GO_BASE", mock.base_url())
        .env("RECAP_KEYCHAIN_DISABLE", "1")
        .env("OPENCODE_API_KEY", "oc_sk_test_fake_key_123")
        .output()
        .expect("run recap today --no-llm");
    let stdout = stdout_of(&output);
    assert!(output.status.success(), "stderr:\n{}", stderr_of(&output));
    assert_eq!(mock.requests().len(), 0, "--no-llm must not call the LLM provider");
    assert!(stdout.contains("feat: add billing retry — committed 1"), "deterministic bullet missing:\n{stdout}");
    assert!(!stdout.contains("Polished"), "LLM phrasing must be bypassed:\n{stdout}");
}

#[test]
fn llm_http_failure_falls_back_to_deterministic() {
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    append_go_summarizer(&env);
    let failing = |_path: &str, _body: &str| -> (u16, String) {
        (500, json!({"error": {"message": "upstream down"}}).to_string())
    };
    let mock = MockLlm::start(failing);

    let output = env
        .cmd(&["today"])
        .env("RECAP_OPENCODE_GO_BASE", mock.base_url())
        .env("RECAP_KEYCHAIN_DISABLE", "1")
        .env("OPENCODE_API_KEY", "oc_sk_test_fake_key_123")
        .output()
        .expect("run recap today");
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert!(output.status.success(), "LLM failure must not fail the command:\n{stderr}");
    assert!(
        stderr.contains("warning: llm:") && stderr.contains("HTTP 500"),
        "expected one llm fallback warning, stderr:\n{stderr}"
    );
    // A single recap-composition call is attempted; one fallback warning.
    assert_eq!(stderr.matches("warning: llm:").count(), 1, "stderr:\n{stderr}");
    assert!(stdout.contains("feat: add billing retry — committed 1"), "deterministic bullet missing:\n{stdout}");
    assert!(!stdout.contains("Collated"), "no LLM recap expected:\n{stdout}");
    assert_eq!(mock.chat_request_count(), 1, "single recap composition attempt");
    assert!(!stderr.contains("oc_sk_test_fake_key_123"), "API key leaked into stderr");
}

#[test]
fn verbose_shows_llm_activity_on_stderr() {
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    append_go_summarizer(&env);
    let mock = MockLlm::start(standard_llm_handler());
    let key = "oc_sk_test_fake_key_123";

    let output = env
        .cmd(&["today", "--verbose"])
        .env("RECAP_OPENCODE_GO_BASE", mock.base_url())
        .env("RECAP_KEYCHAIN_DISABLE", "1")
        .env("OPENCODE_API_KEY", key)
        .output()
        .expect("run recap today --verbose");
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert!(output.status.success(), "stderr:\n{stderr}");

    // stdout stays the clean composed report: no debug lines.
    assert!(stdout.contains("Collated demo-repo: 1 commit(s) across 2 session(s)"));
    assert!(!stdout.contains("llm: "), "verbose logs must go to stderr only:\n{stdout}");

    // stderr: provider header + compose start/ok lines with timings.
    assert!(
        stderr.contains("llm: provider opencode-go · model deepseek-v4.1-flash · endpoint http://127.0.0.1:"),
        "stderr:\n{stderr}"
    );
    assert!(stderr.contains("· reasoning off"), "stderr:\n{stderr}");
    assert!(
        stderr.contains("llm: compose: 1 project(s), 2 session(s) of facts for the daily recap"),
        "stderr:\n{stderr}"
    );
    assert!(stderr.contains("llm: compose ok in "), "stderr:\n{stderr}");
    assert!(
        stderr.contains("(1 project(s), 2 bullet(s), human-language recap)"),
        "stderr:\n{stderr}"
    );
    assert!(!stderr.contains("llm: session "), "no per-session calls expected:\n{stderr}");
    // The verbose stream never contains the API key or fallback warnings on success.
    assert!(!stderr.contains(key), "API key leaked into verbose output");
    assert!(!stderr.contains("warning: llm:"), "no fallback expected:\n{stderr}");

    // Without --verbose none of this is printed.
    let quiet = env
        .cmd(&["today"])
        .env("RECAP_OPENCODE_GO_BASE", mock.base_url())
        .env("RECAP_KEYCHAIN_DISABLE", "1")
        .env("OPENCODE_API_KEY", key)
        .output()
        .unwrap();
    assert!(!stderr_of(&quiet).contains("llm: "), "verbose logs must be opt-in");
}

#[test]
fn verbose_explains_when_no_llm_is_used() {
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");

    // Deterministic provider (default): one line explaining no LLM calls happen.
    let output = env.cmd(&["today", "--verbose"]).output().unwrap();
    let stderr = stderr_of(&output);
    assert!(output.status.success());
    assert!(
        stderr.contains("llm: provider deterministic (no LLM calls"),
        "stderr:\n{stderr}"
    );
    assert!(!stderr.contains("llm: session "), "no session calls expected:\n{stderr}");

    // --no-llm: explicit skip notice even when a provider is configured.
    append_go_summarizer(&env);
    let output = env.cmd(&["today", "--verbose", "--no-llm"]).output().unwrap();
    let stderr = stderr_of(&output);
    assert!(output.status.success());
    assert!(
        stderr.contains("llm: skipped (--no-llm; using deterministic summaries)"),
        "stderr:\n{stderr}"
    );
    assert!(!stderr.contains("llm: session "), "no session calls expected:\n{stderr}");

    // Off by default: plain `recap today` prints no llm: lines at all.
    let output = env.cmd(&["today", "--no-llm"]).output().unwrap();
    assert!(!stderr_of(&output).contains("llm: "), "verbose must be opt-in");
}

#[test]
fn verbose_shows_fallback_reason_and_timing() {
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    append_go_summarizer(&env);
    let failing = |_path: &str, _body: &str| -> (u16, String) {
        (500, json!({"error": {"message": "upstream down"}}).to_string())
    };
    let mock = MockLlm::start(failing);

    let output = env
        .cmd(&["today", "--verbose"])
        .env("RECAP_OPENCODE_GO_BASE", mock.base_url())
        .env("RECAP_KEYCHAIN_DISABLE", "1")
        .env("OPENCODE_API_KEY", "oc_sk_test_fake_key_123")
        .output()
        .unwrap();
    let stderr = stderr_of(&output);
    assert!(output.status.success(), "stderr:\n{stderr}");
    assert!(stderr.contains("llm: provider opencode-go"), "stderr:\n{stderr}");
    assert!(
        stderr.contains("llm: compose: 1 project(s), 2 session(s) of facts"),
        "compose start line missing:\n{stderr}"
    );
    assert!(
        stderr.contains("llm: compose request failed in ")
            && stderr.contains("HTTP 500: upstream down → deterministic report"),
        "compose failure line missing:\n{stderr}"
    );
    assert_eq!(stderr.matches("→ deterministic report").count(), 1, "stderr:\n{stderr}");
    assert_eq!(stderr.matches("warning: llm:").count(), 1, "stderr:\n{stderr}");
    assert_eq!(mock.chat_request_count(), 1, "single compose attempt");
}

// ---------------------------------------------------------------------------
// 13. M4: week / standup / export
// ---------------------------------------------------------------------------

#[test]
fn week_report_for_current_week() {
    // Arrange: today's git commit + Claude session in demo-repo
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    let today = today_utc();
    let monday = today - Duration::days(i64::from(today.weekday().num_days_from_monday()));
    let sunday = monday + Duration::days(6);
    let monday_s = monday.format("%Y-%m-%d").to_string();
    let sunday_s = sunday.format("%Y-%m-%d").to_string();

    // Act: plain markdown
    let stdout = stdout_of(&run_ok(&env, &["week"]));

    // Assert: markdown structure
    assert!(
        stdout.starts_with("# Recap — Week "),
        "week output should start with the week header:\n{stdout}"
    );
    assert!(
        stdout.contains(&monday_s),
        "week should include Monday {monday_s}:\n{stdout}"
    );
    assert!(
        stdout.contains(&sunday_s),
        "week should include Sunday {sunday_s}:\n{stdout}"
    );
    assert!(stdout.contains("## Themes"), "week output:\n{stdout}");
    assert!(stdout.contains("## Projects"), "week output:\n{stdout}");
    assert!(stdout.contains("### demo-repo"), "week output:\n{stdout}");
    assert!(
        stdout
            .lines()
            .any(|l| l.starts_with("- ") && l.contains('[') && l.contains(']')),
        "expected a bullet with a session tag:\n{stdout}"
    );
    assert!(stdout.contains("## Next week"), "week output:\n{stdout}");

    // Act: JSON
    let report: Value = serde_json::from_str(&stdout_of(&run_ok(&env, &["week", "--json"])))
        .expect("week --json must be valid JSON");

    // Assert: JSON shape
    assert_eq!(report["range_start"], monday_s.as_str());
    assert_eq!(report["range_end"], sunday_s.as_str());
    assert_eq!(report["timezone"], "UTC");
    let projects = report["projects"].as_array().expect("projects array");
    let demo = projects
        .iter()
        .find(|p| p["project"] == "demo-repo")
        .unwrap_or_else(|| panic!("demo-repo missing from week report:\n{report:#}"));
    assert!(
        demo["sessions"].as_u64().unwrap_or(0) >= 1,
        "expected at least one session: {demo:#}"
    );
    assert!(
        demo["commits"].as_u64().unwrap_or(0) >= 1,
        "expected at least one commit: {demo:#}"
    );
    assert!(
        !demo["outcomes"].as_array().expect("outcomes array").is_empty(),
        "expected non-empty outcomes: {demo:#}"
    );

    // Act: raw
    let raw = stdout_of(&run_ok(&env, &["week", "--raw"]));

    // Assert: evidence lines under outcome bullets
    assert!(
        raw.lines().any(|l| l.trim_start().starts_with("- [evt_")),
        "expected at least one evidence line:\n{raw}"
    );
    assert!(
        raw.contains("git_commit"),
        "expected git_commit evidence in raw week output:\n{raw}"
    );
}

#[test]
fn week_since_until_and_project_filter() {
    // Arrange
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    let today = today_utc().format("%Y-%m-%d").to_string();

    // Act: single-day range
    let report: Value = serde_json::from_str(&stdout_of(&run_ok(
        &env,
        &["week", "--since", &today, "--until", &today, "--json"],
    )))
    .expect("week --json must be valid JSON");

    // Assert: range matches the explicit dates
    assert_eq!(report["range_start"], today.as_str());
    assert_eq!(report["range_end"], today.as_str());
    assert!(
        report["projects"]
            .as_array()
            .expect("projects array")
            .iter()
            .any(|p| p["project"] == "demo-repo"),
        "demo-repo missing:\n{report:#}"
    );

    // Act: project filter
    let filtered: Value = serde_json::from_str(&stdout_of(&run_ok(
        &env,
        &[
            "week",
            "--since",
            &today,
            "--until",
            &today,
            "--project",
            "demo-repo",
            "--json",
        ],
    )))
    .expect("filtered week --json must be valid JSON");

    // Assert: only the requested project remains
    let projects = filtered["projects"].as_array().expect("projects array");
    assert_eq!(projects.len(), 1, "filtered report:\n{filtered:#}");
    assert_eq!(projects[0]["project"], "demo-repo");

    // Act: unknown project
    let missing = env
        .cmd(&["week", "--project", "nope"])
        .output()
        .expect("run recap");

    // Assert: clear error
    assert!(
        !missing.status.success(),
        "unknown --project must exit non-zero"
    );
    assert!(
        stderr_of(&missing).contains("not found"),
        "stderr:\n{}",
        stderr_of(&missing)
    );
}

#[test]
fn standup_shows_yesterday_today_and_blockers() {
    // Arrange: yesterday activity in yesterday-repo, today activity in demo-repo
    let env = TestEnv::new();
    let today = today_utc();
    let yesterday = days_ago(1);
    let today_s = today.format("%Y-%m-%d").to_string();
    let yesterday_s = yesterday.format("%Y-%m-%d").to_string();

    let yesterday_repo = env.create_git_repo_on("yesterday-repo", yesterday, "feat: yesterday work");
    env.add_claude_transcript_at(
        &yesterday_repo,
        "Yesterday session prompt",
        yesterday,
        "yesterday-session",
        10,
        false,
    );
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");

    // Act: plain standup
    let stdout = stdout_of(&run_ok(&env, &["standup"]));

    // Assert: headers and sections
    assert!(
        stdout.contains(&format!("# Standup — {today_s} (UTC)")),
        "standup header missing:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!("## Yesterday — {yesterday_s}")),
        "yesterday header missing:\n{stdout}"
    );
    assert!(
        stdout.contains(&format!("## Today — {today_s}")),
        "today header missing:\n{stdout}"
    );
    assert!(stdout.contains("## Blockers"), "blockers header missing:\n{stdout}");

    let yesterday_section = stdout.split("## Today —").next().unwrap_or("");
    assert!(
        yesterday_section.contains("### yesterday-repo"),
        "yesterday section:\n{yesterday_section}"
    );
    assert!(
        yesterday_section.contains("feat: yesterday work"),
        "yesterday section should include yesterday's commit:\n{yesterday_section}"
    );

    let today_section = stdout
        .split("## Today —")
        .nth(1)
        .and_then(|rest| rest.split("## Blockers").next())
        .unwrap_or("");
    assert!(
        today_section.contains("demo-repo"),
        "today section:\n{today_section}"
    );

    let blockers = stdout.split("## Blockers").nth(1).unwrap_or("");
    assert!(
        blockers.contains("Blocked: permission denied"),
        "blockers should include the permission error:\n{blockers}"
    );
    assert!(
        blockers
            .lines()
            .any(|l| l.starts_with("- [demo-repo] Blocked: permission denied")),
        "blocker should be prefixed with the project:\n{blockers}"
    );
    assert!(
        !blockers.contains("No blockers recorded."),
        "blockers should not be empty:\n{blockers}"
    );

    // Act: JSON
    let report: Value = serde_json::from_str(&stdout_of(&run_ok(&env, &["standup", "--json"])))
        .expect("standup --json must be valid JSON");

    // Assert: JSON shape and blocker evidence
    assert_eq!(report["date"], today_s.as_str());
    assert_eq!(report["yesterday"]["date"], yesterday_s.as_str());
    assert_eq!(report["today"]["date"], today_s.as_str());
    let blockers_json = report["blockers"].as_array().expect("blockers array");
    let denied = blockers_json
        .iter()
        .find(|b| {
            b["text"]
                .as_str()
                .unwrap_or("")
                .contains("permission denied")
        })
        .unwrap_or_else(|| panic!("permission denied blocker missing:\n{report:#}"));
    assert_eq!(denied["project"], "demo-repo");
    assert!(
        !denied["event_ids"].as_array().expect("event_ids").is_empty(),
        "blocker should carry event ids: {denied:#}"
    );
    assert!(
        !denied["session_ids"]
            .as_array()
            .expect("session_ids")
            .is_empty(),
        "blocker should carry session ids: {denied:#}"
    );

    // Act: blank standup in a fresh environment
    let empty_env = TestEnv::new();
    let empty = stdout_of(&run_ok(&empty_env, &["standup"]));

    // Assert: no-activity and no-blockers placeholders
    assert!(
        empty.contains(&format!("## Yesterday — {yesterday_s}")),
        "empty standup:\n{empty}"
    );
    assert!(
        empty.contains("No activity recorded."),
        "empty standup should say no activity:\n{empty}"
    );
    assert!(
        empty.contains("No blockers recorded."),
        "empty standup should say no blockers:\n{empty}"
    );
}

#[test]
fn week_uses_mock_llm_recap() {
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    append_go_summarizer(&env);
    let mock = MockLlm::start(standard_llm_handler());
    let key = "oc_sk_test_fake_key_123";
    let run = |args: &[&str]| {
        env.cmd(args)
            .env("RECAP_OPENCODE_GO_BASE", mock.base_url())
            .env("RECAP_KEYCHAIN_DISABLE", "1")
            .env("OPENCODE_API_KEY", key)
            .output()
            .expect("run recap week")
    };

    // Plain markdown: weekly recap composed from the collated facts.
    let output = run(&["week"]);
    let stdout = stdout_of(&output);
    assert!(output.status.success(), "stderr:\n{}", stderr_of(&output));
    assert!(stdout.contains("Theme for demo-repo"), "composed theme missing:\n{stdout}");
    assert!(
        stdout.contains("Weekly summary for demo-repo"),
        "composed weekly bullet missing:\n{stdout}"
    );
    assert!(
        stdout.contains("Continue demo-repo work"),
        "composed next-week item missing:\n{stdout}"
    );
    assert!(
        !stdout.contains("committed 1"),
        "deterministic bullet should have been replaced:\n{stdout}"
    );

    // One weekly composition call with the 8000-token budget and range in the digest.
    assert_eq!(mock.chat_request_count(), 1, "single weekly composition call");
    let chats: Vec<MockRequest> = mock
        .requests()
        .into_iter()
        .filter(|r| r.path.ends_with("/chat/completions"))
        .collect();
    let req = &chats[0];
    assert!(req.body.contains("\"max_tokens\":8000"), "compose budget: {}", req.body);
    assert!(req.body.contains("range_start"), "weekly digest range_start missing");
    assert!(req.body.contains("range_end"), "weekly digest range_end missing");

    // JSON output carries the composed outcomes/theme/next-week items.
    let json_out = stdout_of(&run(&["week", "--json"]));
    let report: Value = serde_json::from_str(&json_out).expect("week --json must be valid JSON");
    let demo = report["projects"]
        .as_array()
        .expect("projects array")
        .iter()
        .find(|p| p["project"] == "demo-repo")
        .unwrap_or_else(|| panic!("demo-repo missing:\n{report:#}"));
    let outcomes = demo["outcomes"].as_array().expect("outcomes array");
    assert!(
        outcomes
            .iter()
            .any(|o| o["text"] == "Weekly summary for demo-repo"),
        "composed outcome missing:\n{report:#}"
    );
    assert!(
        outcomes
            .iter()
            .all(|o| !o["text"].as_str().unwrap_or("").contains("committed 1")),
        "deterministic outcome still present:\n{report:#}"
    );
    assert!(
        report["themes"]
            .as_array()
            .expect("themes array")
            .iter()
            .any(|t| t.as_str().unwrap_or("").contains("Theme for demo-repo")),
        "composed theme missing:\n{report:#}"
    );

    // Raw view keeps evidence lines under the composed bullets.
    let raw = stdout_of(&run(&["week", "--raw"]));
    assert!(raw.contains("Weekly summary for demo-repo"), "raw composed bullet missing:\n{raw}");
    assert!(
        raw.lines().any(|l| l.trim_start().starts_with("- [evt_")),
        "evidence lines missing:\n{raw}"
    );

    // --no-llm bypasses the provider and shows deterministic text.
    let before = mock.chat_request_count();
    let no_llm = stdout_of(&run(&["week", "--no-llm"]));
    assert_eq!(mock.chat_request_count(), before, "--no-llm must not call the LLM");
    assert!(no_llm.contains("committed 1"), "deterministic bullet missing:\n{no_llm}");
    assert!(!no_llm.contains("Weekly summary for demo-repo"));
}

#[test]
fn standup_uses_mock_llm_recap() {
    let env = TestEnv::new();
    let yesterday = days_ago(1);
    let yesterday_repo = env.create_git_repo_on("yesterday-repo", yesterday, "feat: yesterday work");
    env.add_claude_transcript_at(
        &yesterday_repo,
        "Yesterday session prompt",
        yesterday,
        "yesterday-session",
        10,
        false,
    );
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    append_go_summarizer(&env);
    let mock = MockLlm::start(standard_llm_handler());
    let key = "oc_sk_test_fake_key_123";
    let run = |args: &[&str]| {
        env.cmd(args)
            .env("RECAP_OPENCODE_GO_BASE", mock.base_url())
            .env("RECAP_KEYCHAIN_DISABLE", "1")
            .env("OPENCODE_API_KEY", key)
            .output()
            .expect("run recap standup")
    };

    let output = run(&["standup", "--verbose"]);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);
    assert!(output.status.success(), "standup failed:\n{stderr}");
    assert!(
        stdout.contains("Standup yesterday for yesterday-repo"),
        "mocked yesterday bullet missing:\n{stdout}"
    );
    assert!(
        stdout.contains("Standup today for demo-repo"),
        "mocked today bullet missing:\n{stdout}"
    );
    assert!(
        stdout.contains("No blockers recorded."),
        "composed empty blockers should clear blockers:\n{stdout}"
    );
    assert!(!stdout.contains("llm: "), "verbose logs must stay on stderr:\n{stdout}");
    assert!(
        stderr.contains("llm: compose: standup"),
        "verbose standup compose line missing:\n{stderr}"
    );
    assert!(
        stderr.contains("human-language standup"),
        "verbose standup ok line missing:\n{stderr}"
    );
    assert_eq!(mock.chat_request_count(), 1, "single standup composition call");

    // --no-llm bypasses the provider and shows deterministic text.
    let before = mock.chat_request_count();
    let no_llm = stdout_of(&run(&["standup", "--no-llm"]));
    assert_eq!(mock.chat_request_count(), before, "--no-llm must not call the LLM");
    assert!(
        no_llm.contains("feat: yesterday work"),
        "deterministic standup text missing:\n{no_llm}"
    );
    assert!(!no_llm.contains("Standup today for demo-repo"));
}

#[test]
fn export_markdown_to_stdout_and_file() {
    // Arrange
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    let today = today_utc().format("%Y-%m-%d").to_string();

    // Act: export to stdout vs `recap today --no-llm`
    let today_stdout = stdout_of(&run_ok(&env, &["today", "--no-llm"]));
    let export_stdout = stdout_of(&run_ok(&env, &["export"]));

    // Assert: deterministic single-day export matches today's markdown
    assert_eq!(
        export_stdout, today_stdout,
        "export stdout must match `recap today --no-llm`"
    );

    // Act: positional date argument
    let positional = stdout_of(&run_ok(&env, &["export", &today]));

    // Assert: positional date works and matches the default
    assert_eq!(
        positional, export_stdout,
        "`recap export <today>` must match `recap export`"
    );
    assert!(
        positional.contains(&format!("# Recap — {today}")),
        "positional export:\n{positional}"
    );

    // Act: export to a file (creating the parent directory)
    let out_path = env.root().join("out").join("report.md");
    let out_str = out_path.display().to_string();
    let file_out = run_ok(&env, &["export", &today, "-o", &out_str]);

    // Assert: stdout empty, stderr says wrote, file matches stdout export
    assert!(
        stdout_of(&file_out).is_empty(),
        "stdout must be empty with -o:\n{}",
        stdout_of(&file_out)
    );
    assert!(
        stderr_of(&file_out).contains("wrote"),
        "stderr:\n{}",
        stderr_of(&file_out)
    );
    let written = std::fs::read_to_string(&out_path).expect("exported file should exist");
    assert_eq!(written, export_stdout, "file content must equal stdout export");
    assert!(written.ends_with('\n'), "exported markdown must end with newline");

    // Act + Assert: unsupported format
    let bad_format = env
        .cmd(&["export", "--format", "json"])
        .output()
        .expect("run recap");
    assert!(!bad_format.status.success(), "--format json must fail");
    assert!(
        stderr_of(&bad_format).contains("unsupported export format"),
        "stderr:\n{}",
        stderr_of(&bad_format)
    );

    // Act + Assert: --json rejected
    let json_out = env.cmd(&["export", "--json"]).output().expect("run recap");
    assert!(!json_out.status.success(), "export --json must fail");
    assert!(
        stderr_of(&json_out).contains("--json"),
        "stderr:\n{}",
        stderr_of(&json_out)
    );

    // Act + Assert: invalid date
    let bad_date = env
        .cmd(&["export", "2026-13-40"])
        .output()
        .expect("run recap");
    assert!(!bad_date.status.success(), "invalid date must fail");
    assert!(
        stderr_of(&bad_date).contains("invalid date"),
        "stderr:\n{}",
        stderr_of(&bad_date)
    );
}

#[test]
fn export_range_with_since_until() {
    // Arrange: activity today only; yesterday is blank
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    let today = today_utc().format("%Y-%m-%d").to_string();
    let yesterday = days_ago(1).format("%Y-%m-%d").to_string();

    // Act
    let stdout = stdout_of(&run_ok(
        &env,
        &["export", "--since", &yesterday, "--until", &today],
    ));

    // Assert: both day headers present, separated by a `---` line
    let y_header = format!("# Recap — {yesterday}");
    let t_header = format!("# Recap — {today}");
    let y_pos = stdout
        .find(&y_header)
        .unwrap_or_else(|| panic!("missing yesterday header:\n{stdout}"));
    let t_pos = stdout
        .find(&t_header)
        .unwrap_or_else(|| panic!("missing today header:\n{stdout}"));
    let sep_pos = stdout
        .find("\n---\n")
        .unwrap_or_else(|| panic!("missing range separator:\n{stdout}"));
    assert!(
        y_pos < sep_pos && sep_pos < t_pos,
        "sections must be separated by ---:\n{stdout}"
    );
    assert!(
        stdout.lines().any(|l| l == "---"),
        "expected a `---` separator line:\n{stdout}"
    );
    let yesterday_part = &stdout[..sep_pos];
    assert!(
        yesterday_part.contains("No activity recorded for this day."),
        "blank yesterday section:\n{yesterday_part}"
    );
}

// ---------------------------------------------------------------------------
// 14. M6: purge, timeline counts, single-fetch range collection
// ---------------------------------------------------------------------------

#[test]
fn purge_before_removes_old_activity_only() {
    // Arrange: yesterday activity in yesterday-repo, today activity in demo-repo
    let env = TestEnv::new();
    let today = today_utc().format("%Y-%m-%d").to_string();
    let yesterday = days_ago(1);
    let yesterday_s = yesterday.format("%Y-%m-%d").to_string();

    let yesterday_repo = env.create_git_repo_on("yesterday-repo", yesterday, "feat: yesterday work");
    env.add_claude_transcript_at(
        &yesterday_repo,
        "Yesterday session prompt",
        yesterday,
        "yesterday-session",
        10,
        false,
    );
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");

    // Populate both days (events, sessions and daily summaries).
    run_ok(&env, &[yesterday_s.as_str()]);
    run_ok(&env, &["today"]);
    assert!(
        env.event_rows_containing("yesterday work") > 0,
        "yesterday fixture should be stored before purge"
    );
    assert!(
        env.event_rows_containing("feat: add billing retry") > 0,
        "today fixture should be stored before purge"
    );

    // Act: purge before today
    let first_stdout = stdout_of(&run_ok(&env, &["purge", "--before", &today]));

    // Assert: summary line reports purged rows
    assert!(
        first_stdout.starts_with("Purged "),
        "purge output:\n{first_stdout}"
    );
    assert!(
        first_stdout.contains("event(s)"),
        "purge output:\n{first_stdout}"
    );
    assert!(
        !first_stdout.starts_with("Purged 0 event(s)"),
        "expected old events to be purged:\n{first_stdout}"
    );

    // Assert: old events gone, today's events kept
    assert_eq!(
        env.event_rows_containing("yesterday work"),
        0,
        "yesterday's commit should be purged"
    );
    assert!(
        env.event_rows_containing("feat: add billing retry") > 0,
        "today's commit must remain after purge"
    );

    // Act: second purge over the same cutoff
    let second_stdout = stdout_of(&run_ok(&env, &["purge", "--before", &today]));

    // Assert: idempotent
    assert!(
        second_stdout.contains("Purged 0 event(s), 0 session(s), 0 summary(ies)"),
        "second purge should remove nothing:\n{second_stdout}"
    );

    // Act: JSON counts
    let counts: Value = serde_json::from_str(&stdout_of(&run_ok(
        &env,
        &["purge", "--before", &today, "--json"],
    )))
    .expect("purge --json must be valid JSON");

    // Assert: all counts zero after the previous purge
    for key in ["events", "sessions", "summaries", "session_events"] {
        assert_eq!(
            counts[key], 0,
            "expected {key} == 0 after purge:\n{counts:#}"
        );
    }

    // Act + Assert: missing --before
    let missing = env.cmd(&["purge"]).output().expect("run recap");
    assert!(!missing.status.success(), "purge without --before must fail");
    assert!(
        stderr_of(&missing).contains("--before"),
        "stderr:\n{}",
        stderr_of(&missing)
    );

    // Act + Assert: invalid date
    let bad = env
        .cmd(&["purge", "--before", "garbage"])
        .output()
        .expect("run recap");
    assert!(!bad.status.success(), "purge with invalid date must fail");
    assert!(
        stderr_of(&bad).contains("invalid"),
        "stderr:\n{}",
        stderr_of(&bad)
    );
}

#[test]
fn timeline_shows_session_counts() {
    // Arrange
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    run_ok(&env, &["today"]);

    // Act: plain timeline
    let stdout = stdout_of(&run_ok(&env, &["timeline"]));

    // Assert: session lines carry event and commit counts plus a short id
    let counted = stdout
        .lines()
        .find(|l| l.contains(" events, ") && l.contains(" commits)") && l.contains('['))
        .unwrap_or_else(|| panic!("expected a session line with counts:\n{stdout}"));
    assert!(
        counted.contains("(1 events, 1 commits)"),
        "git commit session line missing counts:\n{stdout}"
    );
    assert!(
        stdout.contains("(4 events, 0 commits)"),
        "claude session line missing counts:\n{stdout}"
    );

    // Act: JSON timeline
    let payload: Value = serde_json::from_str(&stdout_of(&run_ok(&env, &["timeline", "--json"])))
        .expect("timeline --json must be valid JSON");

    // Assert: numeric counts on every session; commit session has commit_count >= 1
    let sessions = payload["days"][0]["sessions"]
        .as_array()
        .expect("sessions array");
    assert!(!sessions.is_empty(), "timeline json:\n{payload:#}");
    let mut saw_commit_session = false;
    for session in sessions {
        assert!(
            session["event_count"].is_u64(),
            "event_count must be numeric: {session:#}"
        );
        assert!(
            session["commit_count"].is_u64(),
            "commit_count must be numeric: {session:#}"
        );
        if session["commit_count"].as_u64().unwrap_or(0) >= 1 {
            saw_commit_session = true;
            assert!(
                session["event_count"].as_u64().unwrap_or(0) >= 1,
                "commit session should have events: {session:#}"
            );
        }
    }
    assert!(
        saw_commit_session,
        "expected a session with commit_count >= 1:\n{payload:#}"
    );
}

#[test]
fn range_collection_fetches_gitlab_once() {
    // Arrange
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.set_origin(&repo, "https://gitlab.com/royhananwar/demo-repo.git");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    let args_log = env.enable_fake_gitlab(gitlab_events_fixture(), false);
    let since = days_ago(2).format("%Y-%m-%d").to_string();
    let until = today_utc().format("%Y-%m-%d").to_string();
    let events_calls = || -> usize {
        std::fs::read_to_string(&args_log)
            .unwrap_or_default()
            .lines()
            .filter(|l| l.contains("events?"))
            .count()
    };

    // Act: 3-day timeline range
    run_ok(&env, &["timeline", "--since", &since, "--until", &until]);

    // Assert: exactly one GitLab events fetch for the whole range
    assert_eq!(
        events_calls(),
        1,
        "timeline must fetch GitLab once for the whole range:\n{}",
        std::fs::read_to_string(&args_log).unwrap_or_default()
    );

    // Act: 3-day week range
    run_ok(&env, &["week", "--since", &since, "--until", &until]);

    // Assert: one more fetch (not one per day)
    assert_eq!(
        events_calls(),
        2,
        "week must add exactly one GitLab fetch for the whole range:\n{}",
        std::fs::read_to_string(&args_log).unwrap_or_default()
    );
}

// ---------------------------------------------------------------------------
// 15. Quality debt: session project inheritance, duplicate goal time ranges
// ---------------------------------------------------------------------------

#[test]
fn unassigned_ambient_events_inherit_session_project() {
    // Arrange: one OpenCode session launched in the temp root that edits files
    // inside demo-repo. Prompt/shell/text have no project signal; the writes do.
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    let ambient_dir = env.root().to_path_buf();
    env.add_opencode_v2_ambient_db(
        &repo,
        &ambient_dir,
        "Add billing webhook retry",
        "cargo test",
    );

    // Act: JSON report
    let report: Value = serde_json::from_str(&stdout_of(&run_ok(&env, &["today", "--json"])))
        .expect("today --json must be valid JSON");

    // Assert: no Unassigned project; ambient session folds into demo-repo
    let projects = report["projects"].as_array().expect("projects array");
    assert!(
        !projects.iter().any(|p| p["project"] == "Unassigned"),
        "ambient events should fold into demo-repo:\n{report:#}"
    );
    let demo = projects
        .iter()
        .find(|p| p["project"] == "demo-repo")
        .unwrap_or_else(|| panic!("demo-repo missing:\n{report:#}"));
    let texts: Vec<String> = ["completed", "in_progress", "loose_ends"]
        .iter()
        .flat_map(|section| {
            demo[*section]
                .as_array()
                .cloned()
                .unwrap_or_default()
                .into_iter()
                .filter_map(|b| b["text"].as_str().map(str::to_string))
                .collect::<Vec<_>>()
        })
        .collect();
    assert!(
        texts.iter().any(|t| t.contains("Ambient billing work")),
        "ambient session bullet missing under demo-repo: {texts:?}"
    );

    // Act: plain report
    let plain = stdout_of(&run_ok(&env, &["today"]));

    // Assert: no flat Unassigned section
    assert!(
        !plain.contains("## Unassigned"),
        "plain output must not have an Unassigned section:\n{plain}"
    );

    // Assert: ambient events were persisted with the inherited project
    assert_eq!(
        env.events_without_project_containing("cargo test"),
        0,
        "ambient shell event should inherit demo-repo"
    );
    assert_eq!(
        env.events_without_project_containing("Add billing webhook retry"),
        0,
        "ambient prompt should inherit demo-repo"
    );
}

#[test]
fn duplicate_goal_titles_get_time_ranges() {
    // Arrange: two successful Claude sessions in demo-repo with the same prompt,
    // separated by more than the 25-minute session gap.
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript_at(
        &repo,
        "Fix the redirect",
        today_utc(),
        "dup-session-a",
        10,
        false,
    );
    env.add_claude_transcript_at(
        &repo,
        "Fix the redirect",
        today_utc(),
        "dup-session-b",
        11,
        false,
    );

    // Act
    let stdout = stdout_of(&run_ok(&env, &["today"]));

    // Assert: both duplicate goals carry their local time range
    assert!(
        stdout.contains("Fix the redirect (10:00–10:02)"),
        "first duplicate goal should carry its time range:\n{stdout}"
    );
    assert!(
        stdout.contains("Fix the redirect (11:00–11:02)"),
        "second duplicate goal should carry its time range:\n{stdout}"
    );
}

// ---------------------------------------------------------------------------
// 16. --verbose pipeline tracing (stderr only, off by default)
// ---------------------------------------------------------------------------

#[test]
fn verbose_traces_pipeline_interactions() {
    // Arrange: repo + Claude transcript + fake GitLab (all three collectors).
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.set_origin(&repo, "https://gitlab.com/royhananwar/demo-repo.git");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    env.enable_fake_gitlab(gitlab_events_fixture(), false);

    // Act
    let output = run_ok(&env, &["today", "--verbose"]);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);

    // Assert: every pipeline stage is traced on stderr.
    for needle in [
        "config: loaded ",
        "range: ",
        "config: provider=",
        "collect: claude_code: ",
        "collect: gitlab: ",
        "collect: git: ",
        "collect: done: ",
        "glab: ",
        "glab: events: ",
        "glab: projects: ",
        "db: upsert ",
        "db: loaded ",
        "db: day ",
        "db: replace sessions",
        "infer: ",
        "inference:",
        "seed_projects:",
        "session inheritance:",
        "sessionize: ",
        "summarize: ",
        "report: daily ",
        "report: day ",
        "db: saved summary ",
    ] {
        assert!(
            stderr.contains(needle),
            "expected `{needle}` on verbose stderr:\n{stderr}"
        );
    }
    // The glab interactions name the endpoints, and git names repos/counts.
    assert!(stderr.contains("events?"), "glab events call missing:\n{stderr}");
    assert!(stderr.contains("projects/42"), "glab project call missing:\n{stderr}");
    assert!(stderr.contains("git: "), "git trace missing:\n{stderr}");
    assert!(stderr.contains(" event(s)"), "event count trace missing:\n{stderr}");
    assert!(stderr.contains("repo(s)"), "repo count trace missing:\n{stderr}");

    // Assert: trace lines never leak into stdout.
    for trace_line in ["collect: ", "glab: ", "db: ", "infer: ", "sessionize: ", "report: daily "] {
        assert!(
            !stdout.contains(trace_line),
            "trace `{trace_line}` leaked into stdout:\n{stdout}"
        );
    }
    assert!(stdout.contains("demo-repo"), "report content missing:\n{stdout}");
}

#[test]
fn verbose_trace_is_off_by_default() {
    // Arrange: same env/fixtures as the verbose test.
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.set_origin(&repo, "https://gitlab.com/royhananwar/demo-repo.git");
    env.add_claude_transcript(&repo, "Fix the login redirect");
    env.enable_fake_gitlab(gitlab_events_fixture(), false);

    // Act: no --verbose
    let output = run_ok(&env, &["today"]);
    let stdout = stdout_of(&output);
    let stderr = stderr_of(&output);

    // Assert: no pipeline trace lines appear without --verbose.
    for trace_line in [
        "collect: ",
        "glab: ",
        "db: ",
        "infer: ",
        "sessionize: ",
        "report: daily ",
    ] {
        assert!(
            !stderr.contains(trace_line),
            "trace `{trace_line}` must be opt-in:\n{stderr}"
        );
    }
    // The deterministic report is still produced.
    assert!(
        stdout.contains("feat: add billing retry — committed 1"),
        "deterministic bullet missing:\n{stdout}"
    );
}

#[test]
fn verbose_trace_for_range_commands() {
    // Arrange: repo + Claude transcript (no need for GitLab here).
    let env = TestEnv::new();
    let repo = env.create_git_repo("demo-repo");
    env.add_claude_transcript(&repo, "Fix the login redirect");

    // Act: `week --verbose` collects once and summarizes each day.
    let week = run_ok(&env, &["week", "--verbose"]);
    let week_out = stdout_of(&week);
    let week_err = stderr_of(&week);

    // Assert: week traces on stderr, report stays on stdout.
    for needle in [
        "collect: claude_code: ",
        "collect: git: ",
        "db: day ",
        "report: daily ",
        "week: range ",
        "report: week: ",
    ] {
        assert!(
            week_err.contains(needle),
            "expected `{needle}` in week verbose stderr:\n{week_err}"
        );
    }
    assert!(week_err.contains(" event(s)"), "week event trace:\n{week_err}");
    assert!(week_err.contains("repo(s)"), "week repo trace:\n{week_err}");
    assert!(
        !week_out.contains("collect: ") && !week_out.contains("db: "),
        "week trace leaked to stdout:\n{week_out}"
    );

    // Act: `timeline --verbose`
    let timeline = run_ok(&env, &["timeline", "--verbose"]);
    let timeline_out = stdout_of(&timeline);
    let timeline_err = stderr_of(&timeline);

    // Assert: timeline range/summary and sessionization traces on stderr.
    assert!(
        timeline_err.contains("timeline: range "),
        "timeline range trace missing:\n{timeline_err}"
    );
    assert!(
        timeline_err.contains("sessionize: "),
        "timeline sessionize trace missing:\n{timeline_err}"
    );
    assert!(
        timeline_err.contains("session(s) across "),
        "timeline summary trace missing:\n{timeline_err}"
    );
    assert!(
        !timeline_out.contains("timeline: ") && !timeline_out.contains("sessionize: "),
        "timeline trace leaked to stdout:\n{timeline_out}"
    );
}
