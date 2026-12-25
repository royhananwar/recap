//! Shared fixture and isolation helpers for the `recap` integration tests.
//!
//! Every test gets a fresh temp directory and an environment that never touches
//! real user data:
//! - `RECAP_CONFIG_DIR`, `RECAP_DATA_DIR` point inside the temp dir.
//! - `CLAUDE_CONFIG_DIR`, `OPENCODE_DB`, `XDG_DATA_HOME`, `HOME` are isolated.
//! - Git never reads global/system config.
//! - Config pins `timezone = "UTC"` and `collectors.git.scan_roots = []`.
//!
//! Fixture timestamps are built inside *today's* UTC day, and the report
//! window is the whole UTC day, so tests never depend on wall-clock time.

#![allow(dead_code)]

use chrono::{Datelike, Duration, NaiveDate, TimeZone, Utc};
use rusqlite::{params, Connection};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration as StdDuration;
use tempfile::TempDir;

/// A fake OpenAI-style key that matches the project's redaction patterns.
pub const FAKE_SECRET: &str = "sk-abcdefghijklmnopqrstuvwxyz123456";

/// Minimal OpenCode v2 schema, mirrored from the collector's queries.
/// NOTE: the real `session_part` table has no `id` column (PK is message_id + ordinal).
const OPENCODE_V2_DDL: &str = r#"
CREATE TABLE project (
    id TEXT PRIMARY KEY,
    worktree TEXT
);
CREATE TABLE session_v2 (
    id TEXT PRIMARY KEY,
    project_id TEXT,
    directory TEXT,
    title TEXT,
    time_created INTEGER,
    time_updated INTEGER
);
CREATE TABLE session_message (
    id TEXT PRIMARY KEY,
    session_id TEXT,
    type TEXT,
    seq INTEGER,
    time_created INTEGER,
    time_updated INTEGER,
    data TEXT
);
CREATE TABLE session_part (
    message_id TEXT NOT NULL,
    session_id TEXT,
    ordinal INTEGER NOT NULL,
    type TEXT,
    call_id TEXT,
    time_created INTEGER,
    time_updated INTEGER,
    data TEXT,
    PRIMARY KEY (message_id, ordinal)
);
"#;

/// Today's date in UTC (the configured timezone of the test config).
pub fn today_utc() -> NaiveDate {
    Utc::now().date_naive()
}

pub fn days_ago(days: i64) -> NaiveDate {
    today_utc() - Duration::days(days)
}

/// Isolated test environment rooted at a fresh temp directory.
pub struct TestEnv {
    tmp: TempDir,
    pub home: PathBuf,
    pub config_dir: PathBuf,
    pub data_dir: PathBuf,
    pub claude_dir: PathBuf,
    pub opencode_db: PathBuf,
    pub xdg_dir: PathBuf,
}

impl TestEnv {
    pub fn new() -> Self {
        let tmp = tempfile::tempdir().expect("create temp dir");
        let root = tmp.path().to_path_buf();
        let home = root.join("home");
        let config_dir = root.join("config");
        let data_dir = root.join("data");
        let claude_dir = root.join("claude");
        let xdg_dir = root.join("xdg");
        let opencode_db = root.join("opencode.db");
        for dir in [&home, &config_dir, &claude_dir, &xdg_dir] {
            fs::create_dir_all(dir).expect("create fixture dir");
        }
        let config = r#"[general]
timezone = "UTC"
session_gap_minutes = 25

[collectors.claude_code]
enabled = true

[collectors.opencode]
enabled = true

[collectors.git]
enabled = true
scan_roots = []

[collectors.chrome]
enabled = false
"#;
        fs::write(config_dir.join("config.toml"), config).expect("write config.toml");
        Self {
            tmp,
            home,
            config_dir,
            data_dir,
            claude_dir,
            opencode_db,
            xdg_dir,
        }
    }

    pub fn root(&self) -> &Path {
        self.tmp.path()
    }

    pub fn db_path(&self) -> PathBuf {
        self.data_dir.join("recap.db")
    }

    /// Build an `assert_cmd::Command` for `recap` with the isolated environment.
    pub fn cmd(&self, args: &[&str]) -> assert_cmd::Command {
        let mut cmd = assert_cmd::Command::cargo_bin("recap").expect("recap binary should build");
        cmd.args(args)
            .env("RECAP_CONFIG_DIR", &self.config_dir)
            .env("RECAP_DATA_DIR", &self.data_dir)
            .env("CLAUDE_CONFIG_DIR", &self.claude_dir)
            .env("OPENCODE_DB", &self.opencode_db)
            .env("XDG_DATA_HOME", &self.xdg_dir)
            .env("HOME", &self.home)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env("GIT_TERMINAL_PROMPT", "0")
            .env("TZ", "UTC")
            .env("RECAP_LOG", "error")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE");
        cmd
    }

    // ------------------------------------------------------------- fixtures

    /// Create a real git repo at `<tmp>/work/<name>` with one commit today at 09:00Z.
    pub fn create_git_repo(&self, name: &str) -> PathBuf {
        self.create_git_repo_on(name, today_utc(), "feat: add billing retry")
    }

    /// Create a real git repo at `<tmp>/work/<name>` with one commit at 09:00Z on `date`.
    pub fn create_git_repo_on(&self, name: &str, date: NaiveDate, message: &str) -> PathBuf {
        let repo = self.root().join("work").join(name);
        fs::create_dir_all(repo.join("src")).expect("create repo src dir");
        fs::write(repo.join("src/login.rs"), "pub fn login() {}\n").expect("write login.rs");
        fs::write(repo.join("README.md"), "# demo\n").expect("write README");

        run_git(&repo, &["init", "-b", "main"]).expect("git init");
        run_git(&repo, &["add", "-A"]).expect("git add");

        let date = format!("{}T09:00:00Z", date.format("%Y-%m-%d"));
        let output = StdCommand::new("git")
            .current_dir(&repo)
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.com",
                "commit",
                "-m",
                message,
            ])
            .env("GIT_AUTHOR_DATE", &date)
            .env("GIT_COMMITTER_DATE", &date)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_SYSTEM", "/dev/null")
            .env_remove("GIT_DIR")
            .env_remove("GIT_WORK_TREE")
            .env_remove("GIT_INDEX_FILE")
            .output()
            .expect("git should be installed");
        assert!(
            output.status.success(),
            "git commit failed: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        repo
    }

    /// Write a Claude Code JSONL transcript under `<CLAUDE_CONFIG_DIR>/projects`.
    /// Timeline: prompt 10:00, Edit tool_use 10:01, assistant text 10:02,
    /// failing tool_result 10:03 (all UTC today).
    pub fn add_claude_transcript(&self, repo: &Path, prompt: &str) -> PathBuf {
        self.add_claude_transcript_at(
            repo,
            prompt,
            today_utc(),
            "11111111-2222-3333-4444-555555555555",
            10,
            true,
        )
    }

    /// Write a Claude Code transcript for `repo` on `date`, starting at
    /// `start_hour`:00 UTC: prompt, Edit tool_use (+1 min), assistant text
    /// (+2 min), and — when `blocked` is true — a failing tool_result
    /// (`permission denied`) at +3 min. `file_stem` must be unique per
    /// transcript so session ids and event ids do not collide.
    pub fn add_claude_transcript_at(
        &self,
        repo: &Path,
        prompt: &str,
        date: NaiveDate,
        file_stem: &str,
        start_hour: u32,
        blocked: bool,
    ) -> PathBuf {
        let dir = self.claude_dir.join("projects").join("-tmp-demo");
        fs::create_dir_all(&dir).expect("create claude projects dir");
        let path = dir.join(format!("{file_stem}.jsonl"));
        let day = date.format("%Y-%m-%d").to_string();
        let repo_str = repo.to_string_lossy().into_owned();
        let login_rs = repo.join("src").join("login.rs").to_string_lossy().into_owned();
        let session_id = file_stem.to_string();
        let ts = |minute: u32| format!("{day}T{start_hour:02}:{minute:02}:00.000Z");

        let mut lines = vec![
            serde_json::json!({
                "type": "user",
                "timestamp": ts(0),
                "uuid": format!("{file_stem}-u1"),
                "sessionId": session_id,
                "cwd": repo_str,
                "gitBranch": "main",
                "isMeta": false,
                "message": {"role": "user", "content": prompt}
            })
            .to_string(),
            serde_json::json!({
                "type": "assistant",
                "timestamp": ts(1),
                "uuid": format!("{file_stem}-u2"),
                "sessionId": session_id,
                "cwd": repo_str,
                "gitBranch": "main",
                "message": {
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "call_edit_1",
                        "name": "Edit",
                        "input": {"file_path": login_rs}
                    }]
                }
            })
            .to_string(),
            serde_json::json!({
                "type": "assistant",
                "timestamp": ts(2),
                "uuid": format!("{file_stem}-u3"),
                "sessionId": session_id,
                "cwd": repo_str,
                "gitBranch": "main",
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Updated redirect handling"}]
                }
            })
            .to_string(),
        ];
        if blocked {
            lines.push(
                serde_json::json!({
                    "type": "user",
                    "timestamp": ts(3),
                    "uuid": format!("{file_stem}-u4"),
                    "sessionId": session_id,
                    "cwd": repo_str,
                    "gitBranch": "main",
                    "message": {
                        "role": "user",
                        "content": [{
                            "type": "tool_result",
                            "tool_use_id": "call_edit_1",
                            "is_error": true,
                            "content": "permission denied"
                        }]
                    }
                })
                .to_string(),
            );
        }

        fs::write(&path, lines.join("\n") + "\n").expect("write claude transcript");
        path
    }

    /// Build an OpenCode v2 SQLite database at `OPENCODE_DB` for `repo`:
    /// a project, one session, a user prompt, and an assistant message with a
    /// `shell` tool part plus a text part (all UTC today, 12:10–12:13 so the
    /// session stays separate from the Claude fixture's 10:00–10:03 session).
    pub fn add_opencode_v2_db(&self, repo: &Path, prompt: &str, command: &str) {
        let conn = Connection::open(&self.opencode_db).expect("open fixture opencode db");
        conn.execute_batch(OPENCODE_V2_DDL)
            .expect("create opencode v2 schema");

        let today = today_utc();
        let ms = |hour: u32, minute: u32| {
            Utc.with_ymd_and_hms(today.year(), today.month(), today.day(), hour, minute, 0)
                .single()
                .expect("valid local UTC time")
                .timestamp_millis()
        };
        let repo_str = repo.to_string_lossy().into_owned();

        conn.execute(
            "INSERT INTO project (id, worktree) VALUES (?1, ?2)",
            params!["prj_demo", repo_str],
        )
        .expect("insert project");

        conn.execute(
            "INSERT INTO session_v2 (id, project_id, directory, title, time_created, time_updated) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                "ses_oc_1",
                "prj_demo",
                repo_str,
                "Billing retry",
                ms(11, 30),
                ms(12, 30)
            ],
        )
        .expect("insert session_v2");

        let user_data = serde_json::json!({
            "text": prompt,
            "time": {"created": ms(12, 10)}
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_message \
             (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            params!["msg_u1", "ses_oc_1", "user", 0, ms(12, 10), user_data],
        )
        .expect("insert user message");

        conn.execute(
            "INSERT INTO session_message \
             (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            params![
                "msg_a1",
                "ses_oc_1",
                "assistant",
                1,
                ms(12, 11),
                serde_json::json!({ "content": [] }).to_string()
            ],
        )
        .expect("insert assistant message");

        let shell_data = serde_json::json!({
            "type": "tool",
            "name": "shell",
            "state": {
                "status": "completed",
                "input": {"command": command}
            }
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_part \
             (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)",
            params![
                "msg_a1",
                "ses_oc_1",
                0,
                "tool",
                "call_shell_1",
                ms(12, 12),
                shell_data
            ],
        )
        .expect("insert shell part");

        let text_data = serde_json::json!({
            "type": "text",
            "text": "Implemented retry with backoff"
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_part \
             (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)",
            params![
                "msg_a1",
                "ses_oc_1",
                1,
                "text",
                None::<String>,
                ms(12, 13),
                text_data
            ],
        )
        .expect("insert text part");
    }

    /// Add an OpenCode v2 session whose working directory is `ambient_dir`
    /// (outside the repo) but which edits files inside `repo` (13:00–13:04 UTC
    /// today). The prompt, shell command and assistant text carry no project
    /// signal; the two file writes resolve to the repo's project, so
    /// session-level inheritance must fold the ambient events into it.
    pub fn add_opencode_v2_ambient_db(
        &self,
        repo: &Path,
        ambient_dir: &Path,
        prompt: &str,
        command: &str,
    ) {
        let conn = Connection::open(&self.opencode_db).expect("open fixture opencode db");
        conn.execute_batch(OPENCODE_V2_DDL)
            .expect("create opencode v2 schema");

        let today = today_utc();
        let ms = |hour: u32, minute: u32| {
            Utc.with_ymd_and_hms(today.year(), today.month(), today.day(), hour, minute, 0)
                .single()
                .expect("valid local UTC time")
                .timestamp_millis()
        };
        let repo_str = repo.to_string_lossy().into_owned();
        let ambient_str = ambient_dir.to_string_lossy().into_owned();

        conn.execute(
            "INSERT INTO session_v2 (id, project_id, directory, title, time_created, time_updated) \
             VALUES (?1, NULL, ?2, ?3, ?4, ?5)",
            params![
                "ses_oc_ambient",
                ambient_str,
                "Ambient billing work",
                ms(13, 0),
                ms(13, 10)
            ],
        )
        .expect("insert ambient session_v2");

        let user_data = serde_json::json!({
            "text": prompt,
            "time": {"created": ms(13, 0)}
        })
        .to_string();
        conn.execute(
            "INSERT INTO session_message \
             (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            params!["msg_amb_u1", "ses_oc_ambient", "user", 0, ms(13, 0), user_data],
        )
        .expect("insert ambient user message");

        conn.execute(
            "INSERT INTO session_message \
             (id, session_id, type, seq, time_created, time_updated, data) \
             VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
            params![
                "msg_amb_a1",
                "ses_oc_ambient",
                "assistant",
                1,
                ms(13, 1),
                serde_json::json!({ "content": [] }).to_string()
            ],
        )
        .expect("insert ambient assistant message");

        let write_part = |path: &str| {
            serde_json::json!({
                "type": "tool",
                "name": "write",
                "state": {
                    "status": "completed",
                    "input": {"filePath": path}
                }
            })
            .to_string()
        };
        let shell_part = serde_json::json!({
            "type": "tool",
            "name": "shell",
            "state": {
                "status": "completed",
                "input": {"command": command}
            }
        })
        .to_string();
        let text_part = serde_json::json!({
            "type": "text",
            "text": "Implemented retry with backoff"
        })
        .to_string();

        let parts: [(&str, &str, i64, String); 4] = [
            (
                "tool",
                "call_write_1",
                ms(13, 1),
                write_part(&repo.join("src").join("redirect.rs").to_string_lossy()),
            ),
            (
                "tool",
                "call_write_2",
                ms(13, 2),
                write_part(&repo.join("README.md").to_string_lossy()),
            ),
            ("tool", "call_shell_1", ms(13, 3), shell_part),
            ("text", "", ms(13, 4), text_part),
        ];
        for (ordinal, (part_type, call_id, ts, data)) in parts.iter().enumerate() {
            conn.execute(
                "INSERT INTO session_part \
                 (message_id, session_id, ordinal, type, call_id, time_created, time_updated, data) \
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?6, ?7)",
                params![
                    "msg_amb_a1",
                    "ses_oc_ambient",
                    ordinal as i64,
                    part_type,
                    if call_id.is_empty() { None } else { Some(*call_id) },
                    ts,
                    data
                ],
            )
            .expect("insert ambient session part");
        }
    }

    // ------------------------------------------------------------ fake glab

    /// Add an `origin` remote to a git repo fixture.
    pub fn set_origin(&self, repo: &Path, url: &str) {
        run_git(repo, &["remote", "add", "origin", url]).expect("add origin remote");
    }

    /// Enable the GitLab collector with a fake `glab` shim (no network).
    ///
    /// - `events` is returned for `events?...` calls.
    /// - `projects/42` returns `path_with_namespace = royhananwar/demo-repo`;
    ///   other project ids fail (the collector falls back to `target_title`).
    /// - every invocation's arguments are appended to `<root>/glab_args.log`.
    /// - when `fail` is true the shim exits 1 with an error on stderr.
    ///
    /// Returns the path of the args log.
    pub fn enable_fake_gitlab(&self, events: Value, fail: bool) -> PathBuf {
        let events_path = self.root().join("gitlab_events.json");
        fs::write(&events_path, events.to_string()).expect("write gitlab events fixture");
        let project_path = self.root().join("gitlab_project.json");
        fs::write(
            &project_path,
            r#"{"path_with_namespace":"royhananwar/demo-repo","web_url":"https://gitlab.com/royhananwar/demo-repo"}"#,
        )
        .expect("write gitlab project fixture");
        let args_log = self.root().join("glab_args.log");
        let script = self.root().join("fake-glab.sh");
        let body = if fail {
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\necho 'not logged in to gitlab' >&2\nexit 1\n",
                args_log.display()
            )
        } else {
            format!(
                "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nendpoint=\"\"\nfor a in \"$@\"; do endpoint=\"$a\"; done\ncase \"$endpoint\" in\n  events\\?*) cat '{}' ;;\n  projects/42) cat '{}' ;;\n  *) echo \"unexpected endpoint: $endpoint\" >&2; exit 2 ;;\nesac\n",
                args_log.display(),
                events_path.display(),
                project_path.display()
            )
        };
        fs::write(&script, body).expect("write fake glab script");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&script, fs::Permissions::from_mode(0o755))
                .expect("chmod fake glab script");
        }
        let cfg_path = self.config_dir.join("config.toml");
        let mut cfg = fs::read_to_string(&cfg_path).expect("read config");
        cfg.push_str(&format!(
            "\n[collectors.gitlab]\nenabled = true\nbinary = \"{}\"\n",
            script.display()
        ));
        fs::write(&cfg_path, cfg).expect("append gitlab config");
        args_log
    }

    // ------------------------------------------------------------- DB checks

    /// Total number of rows in the `events` table.
    pub fn event_count(&self) -> i64 {
        let conn = Connection::open(self.db_path()).expect("open recap db");
        conn.query_row("SELECT COUNT(*) FROM events", [], |row| row.get(0))
            .expect("count events")
    }

    /// Append raw TOML to the test config (e.g. a `[summarizer]` section).
    pub fn append_config(&self, extra: &str) {
        let cfg_path = self.config_dir.join("config.toml");
        let mut cfg = fs::read_to_string(&cfg_path).expect("read config");
        cfg.push('\n');
        cfg.push_str(extra);
        cfg.push('\n');
        fs::write(&cfg_path, cfg).expect("write config");
    }

    /// Path of the config file (useful to assert what `recap llm connect` wrote).
    pub fn config_path(&self) -> PathBuf {
        self.config_dir.join("config.toml")
    }

    /// Number of `events` rows from a given source (e.g. "gitlab").
    pub fn event_count_for_source(&self, source: &str) -> i64 {
        let conn = Connection::open(self.db_path()).expect("open recap db");
        conn.query_row(
            "SELECT COUNT(*) FROM events WHERE source = ?1",
            params![source],
            |row| row.get(0),
        )
        .expect("count events by source")
    }

    /// Number of `events` rows with the given id (0 or 1).
    pub fn event_count_for(&self, id: &str) -> i64 {
        let conn = Connection::open(self.db_path()).expect("open recap db");
        conn.query_row(
            "SELECT COUNT(*) FROM events WHERE id = ?1",
            params![id],
            |row| row.get(0),
        )
        .expect("count event by id")
    }

    /// Count rows in `events` whose title/payload mention `needle`.
    pub fn event_rows_containing(&self, needle: &str) -> i64 {
        let conn = Connection::open(self.db_path()).expect("open recap db");
        let pattern = format!("%{needle}%");
        conn.query_row(
            "SELECT COUNT(*) FROM events \
             WHERE COALESCE(title, '') LIKE ?1 OR payload_json LIKE ?1",
            params![pattern],
            |row| row.get(0),
        )
        .expect("search events for secret")
    }

    /// Count rows in `events` mentioning `needle` that have no project assigned.
    pub fn events_without_project_containing(&self, needle: &str) -> i64 {
        let conn = Connection::open(self.db_path()).expect("open recap db");
        let pattern = format!("%{needle}%");
        conn.query_row(
            "SELECT COUNT(*) FROM events \
             WHERE project_id IS NULL \
               AND (COALESCE(title, '') LIKE ?1 OR payload_json LIKE ?1)",
            params![pattern],
            |row| row.get(0),
        )
        .expect("count unassigned events")
    }
}

// ---------------------------------------------------------------- mock LLM

/// One request received by [`MockLlm`].
#[derive(Debug, Clone)]
pub struct MockRequest {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: String,
}

/// A tiny HTTP/1.1 mock server for the OpenCode Go endpoints (no network, no
/// external crates). Routes are resolved by the handler on `(path, body)`.
pub struct MockLlm {
    port: u16,
    requests: Arc<Mutex<Vec<MockRequest>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockLlm {
    pub fn start<F>(handler: F) -> Self
    where
        F: Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
    {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock llm server");
        listener
            .set_nonblocking(true)
            .expect("set mock listener nonblocking");
        let port = listener.local_addr().expect("mock addr").port();
        let requests: Arc<Mutex<Vec<MockRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let handler = Arc::new(handler);
        let reqs = Arc::clone(&requests);
        let stop_flag = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            while !stop_flag.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => handle_llm_conn(stream, &handler, &reqs),
                    // Transient accept errors (e.g. ECONNABORTED under load) must
                    // not kill the mock server; keep serving until stopped.
                    Err(_) => thread::sleep(StdDuration::from_millis(5)),
                }
            }
        });
        MockLlm {
            port,
            requests,
            stop,
            handle: Some(handle),
        }
    }

    /// Base URL to pass as `RECAP_OPENCODE_GO_BASE` (Go-style `.../openai/v1`).
    pub fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}/openai/v1", self.port)
    }

    pub fn requests(&self) -> Vec<MockRequest> {
        self.requests.lock().expect("lock mock requests").clone()
    }

    pub fn chat_request_count(&self) -> usize {
        self.requests()
            .iter()
            .filter(|r| r.path.ends_with("/chat/completions"))
            .count()
    }
}

impl Drop for MockLlm {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        // Wake the non-blocking accept loop so the thread can exit promptly.
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack.windows(needle.len()).position(|w| w == needle)
}

fn handle_llm_conn<F>(mut stream: TcpStream, handler: &Arc<F>, reqs: &Arc<Mutex<Vec<MockRequest>>>)
where
    F: Fn(&str, &str) -> (u16, String) + Send + Sync + 'static,
{
    // Accepted sockets must be blocking for the read loop below.
    let _ = stream.set_nonblocking(false);
    let _ = stream.set_read_timeout(Some(StdDuration::from_secs(5)));
    let mut buf: Vec<u8> = Vec::new();
    let mut tmp = [0u8; 4096];
    let header_end = loop {
        match stream.read(&mut tmp) {
            Ok(0) => return,
            Ok(n) => {
                buf.extend_from_slice(&tmp[..n]);
                if let Some(pos) = find_bytes(&buf, b"\r\n\r\n") {
                    break pos;
                }
            }
            Err(_) => return,
        }
    };
    let head = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = head.split("\r\n");
    let mut first = lines.next().unwrap_or("").split_whitespace();
    let method = first.next().unwrap_or("").to_string();
    let path = first.next().unwrap_or("").to_string();
    let mut headers = HashMap::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        }
    }
    let content_length: usize = headers
        .get("content-length")
        .and_then(|v| v.parse().ok())
        .unwrap_or(0);
    let mut body_bytes = buf[header_end + 4..].to_vec();
    while body_bytes.len() < content_length {
        match stream.read(&mut tmp) {
            Ok(0) => break,
            Ok(n) => body_bytes.extend_from_slice(&tmp[..n]),
            Err(_) => break,
        }
    }
    body_bytes.truncate(content_length);
    let body = String::from_utf8_lossy(&body_bytes).into_owned();
    let (status, resp_body) = handler(&path, &body);
    reqs.lock().expect("lock mock requests").push(MockRequest {
        method,
        path: path.clone(),
        headers,
        body,
    });
    let reason = match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        _ => "Status",
    };
    let response = format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        resp_body.len(),
        resp_body
    );
    let _ = stream.write_all(response.as_bytes());
    let _ = stream.flush();
}

/// Run `git -C repo ...` without global/system config.
fn run_git(repo: &Path, args: &[&str]) -> Result<(), String> {
    let output = StdCommand::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE")
        .env_remove("GIT_INDEX_FILE")
        .output()
        .map_err(|e| format!("failed to spawn git: {e}"))?;
    if output.status.success() {
        Ok(())
    } else {
        Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&output.stderr)
        ))
    }
}
