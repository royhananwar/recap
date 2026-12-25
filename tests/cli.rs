//! End-to-end integration tests for the `recap` CLI.
//!
//! Each test runs the compiled `recap` binary through `assert_cmd` with a
//! fully isolated temp environment (see `tests/common/mod.rs`) and fixture
//! timestamps inside today's UTC day. The configured timezone is UTC, so the
//! day window is always `[00:00Z, 24:00Z)` and tests never depend on the
//! machine's local timezone.

mod common;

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
// 9. Stubbed future commands
// ---------------------------------------------------------------------------

#[test]
fn week_and_standup_are_stubbed() {
    // Arrange
    let env = TestEnv::new();

    // Act + Assert
    for args in [vec!["week"], vec!["standup"], vec!["export"]] {
        let output = env.cmd(&args).output().expect("run recap");
        assert!(
            !output.status.success(),
            "`recap {}` should exit non-zero",
            args.join(" ")
        );
        let stderr = stderr_of(&output);
        assert!(
            stderr.contains("later milestone"),
            "`recap {}` should mention a later milestone:\n{stderr}",
            args.join(" ")
        );
    }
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
