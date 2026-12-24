//! Isolated CLI regressions. No production path or credentials are used.
#![cfg(feature = "store")]
#![allow(clippy::disallowed_methods)]

use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicU64, Ordering};

const A: &str = "C:/fixture/alpha";
const B: &str = "C:/fixture/beta";
const C: &str = "C:/fixture/unlisted";
const ID_A: &str = "git:example.com/alpha";
const ID_B: &str = "git:example.com/beta";
const ID_C: &str = "git:example.com/unlisted";
const KEY: &str = "AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA";
const WRONG_KEY: &str = "AQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQEBAQE";
static NEXT: AtomicU64 = AtomicU64::new(0);

struct Fixture {
    dir: PathBuf,
    db: PathBuf,
}

fn write_key(path: &Path, key: &str) {
    std::fs::write(path, key).unwrap();
    #[cfg(unix)]
    std::fs::set_permissions(path, std::os::unix::fs::PermissionsExt::from_mode(0o600)).unwrap();
}

impl Fixture {
    fn new() -> Self {
        let target = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join(std::env::var_os("CARGO_TARGET_DIR").unwrap_or_else(|| "target".into()));
        let info = std::fs::symlink_metadata(&target).unwrap();
        assert!(info.is_dir() && !info.file_type().is_symlink());
        let dir = loop {
            let dir = target.join(format!(
                "session-range-it-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("make fixture: {e}"),
            }
        };
        std::fs::write(
            dir.join("bindings.json"),
            r#"{"schemaVersion":1,"bindings":[]}"#,
        )
        .unwrap();
        write_key(&dir.join("store.key"), KEY);
        #[cfg(windows)]
        {
            // Same isolation as cli_scan_baseline_it: do not launch real WSL.
            let exe = env!("CARGO_BIN_EXE_svault");
            std::fs::hard_link(exe, dir.join("svault.exe")).unwrap();
            std::fs::write(dir.join("wsl.exe"), b"not an executable").unwrap();
        }
        Self {
            db: dir.join("fixture.db"),
            dir,
        }
    }

    fn seed(&self) -> Connection {
        // The existing production writer runs only in a child with explicit scoped inputs. The
        // parent test never loads the actual host binding environment, even at seed time.
        let source = self.dir.join("seed-source");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("seed.jsonl"), concat!(
            r#"{"role":"user","session_id":"seed","timestamp":"1970-01-01T00:00:00Z","content":"synthetic seed"}"#, "\n"
        )).unwrap();
        let out = self.cli(&[
            "scan-all",
            "--root",
            source.to_str().unwrap(),
            "--only",
            "jsonl",
            "--write-store",
        ]);
        assert_eq!(
            out.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let conn = Connection::open(&self.db).unwrap();
        assert!(conn
            .prepare("SELECT 1 FROM data_keys LIMIT 1")
            .unwrap()
            .exists([])
            .unwrap());
        assert!(conn
            .prepare("SELECT 1 FROM raw_events LIMIT 1")
            .unwrap()
            .exists([])
            .unwrap());
        conn
    }

    fn cli(&self, args: &[&str]) -> Output {
        self.cli_with_log(args, "error")
    }

    fn cli_with_log(&self, args: &[&str], logging: &str) -> Output {
        self.command(logging)
            .args(args)
            .arg("--store")
            .arg(&self.db)
            .output()
            .unwrap()
    }

    fn command(&self, logging: &str) -> Command {
        #[cfg(windows)]
        let exe = self.dir.join("svault.exe");
        #[cfg(not(windows))]
        let exe = PathBuf::from(env!("CARGO_BIN_EXE_svault"));
        let mut command = Command::new(exe);
        command
            .current_dir(&self.dir)
            .env("SVAULT_LOG", logging)
            .env("SVAULT_KEY_FILE", self.dir.join("store.key"))
            .env("SVAULT_SESSION_BINDINGS", self.dir.join("bindings.json"))
            .env_remove("SVAULT_ACCEPTANCE_KEY")
            .env_remove("SVAULT_ANTIGRAVITY_SESSION_BINDINGS");
        command
    }

    fn range(&self, args: &[&str]) -> Output {
        let mut command = vec!["session-range", "--start-ms", "10", "--end-ms", "20"];
        command.extend_from_slice(args);
        self.cli(&command)
    }
}

fn register(conn: &Connection, root: &str, id: &str) {
    conn.execute(
        "INSERT OR IGNORE INTO project_root_registry VALUES (?1, ?1, 'git', 1, 1)",
        [root],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO project_identity VALUES (?1, ?2, 1, 1)",
        params![root, id],
    )
    .unwrap();
}

fn events(
    conn: &Connection,
    session: &str,
    projection: i64,
    values: &[(Option<&str>, Option<i64>)],
) {
    let path = format!("C:/fixture/sources/{session}.jsonl");
    events_at(conn, &path, session, projection, values);
}

fn events_at(
    conn: &Connection,
    path: &str,
    session: &str,
    projection: i64,
    values: &[(Option<&str>, Option<i64>)],
) {
    for (seq, (root, at)) in values.iter().enumerate() {
        conn.execute(r#"INSERT INTO raw_events
          (ingested_at, schema_version, source_type, source_location, source_path, source_session_id,
           seq, projection_revision, event_type, project_root, occurred_at_unix_ms, event_json)
          VALUES (0, 1, 'claude_code', 'local', ?1, ?2, ?3, ?4, 'message', ?5, ?6, 'not-readable-body')"#,
          params![path, session, seq, projection, root, at]).unwrap();
    }
}

fn report(out: &Output) -> Value {
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let json: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(json["kind"], "session_range");
    assert_eq!(json["report"]["schema_version"], 2);
    assert_eq!(json["report"]["truncated"], false);
    json["report"].clone()
}

fn failed(out: &Output) {
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert!(!out.stderr.is_empty());
}

#[test]
fn range_scopes_before_aggregation_and_preserves_the_legacy_recent_query() {
    let f = Fixture::new();
    let c = f.seed();
    for (root, id) in [
        (A, ID_A),
        (B, ID_B),
        (C, ID_C),
        ("C:/fixture/checkout", ID_A),
    ] {
        register(&c, root, id);
    }
    events(
        &c,
        "cross",
        0,
        &[(Some(A), Some(5)), (Some(A), Some(10)), (Some(A), Some(25))],
    );
    events(
        &c,
        "inside",
        0,
        &[
            (Some("c:/FIXTURE/alpha/"), Some(12)),
            (Some("C:/fixture/checkout"), Some(18)),
        ],
    );
    events(&c, "ends-at-cutoff", 0, &[(Some(A), Some(20))]);
    events(&c, "other-late", 0, &[(Some(C), Some(19))]);
    events(&c, "beta", 0, &[(Some(B), Some(11))]);
    events(&c, "beta-codex", 0, &[(Some(B), Some(11))]);
    events(&c, "private-source-type", 0, &[(Some(B), Some(11))]);
    for (session, source) in [
        ("beta-codex", "codex"),
        ("private-source-type", "not-a-known-provider"),
    ] {
        c.execute(
            "UPDATE raw_events SET source_type = ?1 WHERE source_session_id = ?2",
            params![source, session],
        )
        .unwrap();
    }
    events(&c, "no-known-time", 0, &[(Some(A), None)]);
    events(&c, "partial", 0, &[(Some(A), Some(17)), (Some(A), None)]);
    events(&c, "mixed", 0, &[(Some(A), Some(13)), (Some(C), Some(21))]);
    events(
        &c,
        "unknown-root",
        0,
        &[(Some(A), Some(14)), (None, Some(15))],
    );
    events(&c, "wholly-unscoped", 0, &[(None, Some(14))]);
    events(&c, "current", 0, &[(Some(A), Some(2)), (Some(C), Some(16))]);
    events(&c, "current", 1, &[(Some(A), Some(16))]);
    c.execute("INSERT INTO current_head VALUES ('claude_code','local','C:/fixture/sources/current.jsonl',0,1,0)", []).unwrap();
    for (scope, key, session, root) in [
        ("session", "deleted", "deleted", A),
        (
            "source_path",
            "C:/fixture/sources/deleted-path.jsonl",
            "deleted-path",
            A,
        ),
        (
            "project_root",
            "C:/fixture/erased",
            "deleted-root",
            "C:/fixture/ERASED/",
        ),
    ] {
        if scope == "project_root" {
            register(&c, key, ID_A);
        }
        events(&c, session, 0, &[(Some(root), Some(19))]);
        c.execute(
            "INSERT INTO tombstones VALUES (?1, ?2, 1)",
            params![scope, key],
        )
        .unwrap();
    }
    // Legacy `--since-ms` still clips the first event and applies its existing global limit.
    let legacy = f.cli(&["sessions-recent", "--since-ms", "10", "--limit", "1"]);
    assert_eq!(
        legacy.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&legacy.stderr)
    );
    let row: Value = serde_json::from_str(
        String::from_utf8(legacy.stdout)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(row["session_id"], "cross");
    assert_eq!(row["first_occurred_at_unix_ms"], 10);
    assert_eq!(row["last_occurred_at_unix_ms"], 25);
    assert_eq!(row["events"], 2);
    // The first encrypted body is now invalid. The old reader fails; range must not read it.
    c.execute(
        "UPDATE raw_events SET event_json = 'unreadable' WHERE offset = 1",
        [],
    )
    .unwrap();
    failed(&f.cli(&["sessions-recent", "--limit", "1"]));
    drop(c);
    let before = std::fs::read(&f.db).unwrap();
    let out = f.range(&[
        "--project",
        "P=git:example.com/alpha",
        "--project",
        "Q=git:example.com/beta",
    ]);
    let r = report(&out);
    assert_eq!(r["projects"][0]["project"], "P");
    assert_eq!(r["projects"][0]["scope"], "resolved");
    assert_eq!(
        r["projects"][0]["sources"]["claude_code"],
        json!({"session": {
            "active_sessions": 5, "window_events": 6, "active_days": 1,
            "fully_contained_sessions": 3, "cross_boundary_sessions": 1, "unknown_time_sessions": 1,
            "missing_project_sessions": 1,
            "excluded": {"unknown_source": 0, "mixed_project": 1, "unresolved_project": 0,
                         "binding": 0, "unknown_binding": 0},
            "untimed_only": {"sessions": 1, "excluded": {"unknown_source": 0, "mixed_project": 0,
                "unresolved_project": 0, "binding": 0, "unknown_binding": 0}}
        }})
    );
    assert_eq!(
        r["projects"][1]["sources"]["claude_code"]["session"]["fully_contained_sessions"],
        1
    );
    assert_eq!(
        r["projects"][1]["sources"]["codex"]["session"]["window_events"],
        1
    );
    assert_eq!(
        r["projects"][1]["sources"]["unknown"]["session"]["excluded"]["unknown_source"],
        1
    );
    assert_eq!(
        r["projects"][1]["sources"]["unknown"]["session"]["window_events"],
        0
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    for private in [
        "not-a-known-provider",
        ID_A,
        ID_B,
        ID_C,
        "C:/fixture",
        "not-readable-body",
        "other-late",
        "no-known-time",
    ] {
        assert!(
            !stdout.contains(private),
            "unexpected data in report: {stdout}"
        );
    }
    assert_eq!(std::fs::read(&f.db).unwrap(), before);
    write_key(&f.dir.join("store.key"), WRONG_KEY);
    failed(&f.range(&["--project", "P=git:example.com/alpha"]));
}

#[test]
fn range_distinguishes_empty_unresolved_ambiguous_and_failed_queries() {
    let f = Fixture::new();
    let args = ["--project", "P=git:example.com/alpha"];
    failed(&f.range(&args));
    assert!(!f.db.exists());
    let c = f.seed();
    assert_eq!(
        report(&f.range(&args))["projects"][0]["scope"],
        "unresolved"
    );
    register(&c, A, ID_A);
    assert_eq!(
        report(&f.range(&args))["projects"][0],
        json!({"project":"P","scope":"resolved","sources":{}})
    );
    register(&c, "C:/fixture/checkout", ID_A);
    events(&c, "inside", 0, &[(Some("C:/fixture/checkout"), Some(11))]);
    register(&c, A, ID_B);
    assert_eq!(
        report(&f.range(&args))["projects"][0],
        json!({"project":"P","scope":"ambiguous","sources":{}})
    );
    c.execute("DELETE FROM project_root_registry", []).unwrap();
    assert_eq!(
        report(&f.range(&args))["projects"][0]["scope"],
        "unresolved"
    );
    c.execute("DROP TABLE project_root_registry", []).unwrap();
    failed(&f.range(&args));
    assert!(!c
        .prepare("SELECT 1 FROM sqlite_master WHERE name = 'project_root_registry'")
        .unwrap()
        .exists([])
        .unwrap());
    failed(&f.cli(&[
        "session-range",
        "--project",
        "P=git:example.com/alpha",
        "--start-ms",
        "20",
        "--end-ms",
        "20",
    ]));
}

#[test]
fn range_counts_unique_days_in_the_requested_fixed_offset() {
    let f = Fixture::new();
    let c = f.seed();
    register(&c, A, ID_A);
    events(
        &c,
        "two-days",
        0,
        &[(Some(A), Some(-3_600_001)), (Some(A), Some(-3_600_000))],
    );
    events(&c, "same-day", 0, &[(Some(A), Some(-3_600_000))]);
    let args = [
        "session-range",
        "--project",
        "P=git:example.com/alpha",
        "--start-ms",
        "-3600001",
        "--end-ms",
        "0",
    ];
    let count = |args: &[&str]| {
        report(&f.cli(args))["projects"][0]["sources"]["claude_code"]["session"]["active_days"]
            .clone()
    };
    assert_eq!(count(&args), 1);
    assert_eq!(
        count(&[&args[..], &["--day-offset-minutes", "60"]].concat()),
        2
    );
}

#[test]
fn range_honors_binding_changes_without_reingesting_any_events() {
    let f = Fixture::new();
    let c = f.seed();
    register(&c, A, ID_A);
    for sid in ["denied", "pending", "allowed"] {
        events(&c, sid, 0, &[(Some(A), Some(10))]);
    }
    let args = ["--project", "P=git:example.com/alpha"];
    let counts =
        |out: Output| report(&out)["projects"][0]["sources"]["claude_code"]["session"].clone();
    assert_eq!(counts(f.range(&args))["active_sessions"], 3);
    let binding = json!({"schemaVersion":1, "bindings":[{
        "owner":{"namespace":"fixture.user","id":"u"},
        "host":{"namespace":"fixture.host","id":"h"},
        "session":{"namespace":"fixture.session","id":"s"},
        "nativeSource":{"backend":"claude-cli","sourceLocation":"local","nativeSessionId":"denied"},
        "temporary":false, "readMemory":false, "recordedAt":"2026-01-01T00:00:00Z"
    }], "pendingSources":[{"backend":"claude-cli","sourceLocation":"local","sourcePath":"C:/fixture/sources/pending.jsonl"}]});
    std::fs::write(f.dir.join("bindings.json"), binding.to_string()).unwrap();
    let after = counts(f.range(&args));
    // The unrelated unbound row does not prove it is not a child of a restricted session.
    assert_eq!(after["active_sessions"], 0);
    assert_eq!(after["excluded"]["binding"], 1);
    assert_eq!(after["excluded"]["unknown_binding"], 2);
    std::fs::write(f.dir.join("bindings.json"), "not json").unwrap();
    failed(&f.range(&args));
}

fn bound(session: &str, read: bool, temporary: bool, parent: Option<&str>) -> Value {
    let mut b = json!({
        "owner":{"namespace":"fixture.user","id":"u"},
        "host":{"namespace":"fixture.host","id":"h"},
        "session":{"namespace":"fixture.session","id":session},
        "nativeSource":{"backend":"claude-cli","sourceLocation":"local","nativeSessionId":session},
        "temporary":temporary, "readMemory":read, "recordedAt":"2026-01-01T00:00:00Z"
    });
    if let Some(parent) = parent {
        b["nativeSource"]["parentNativeSessionId"] = json!(parent);
    }
    b
}

fn policy(bindings: &[Value]) -> String {
    json!({"schemaVersion":1,"bindings":bindings}).to_string()
}

const ALPHA: &[&str] = &["--project", "P=git:example.com/alpha"];

#[test]
fn only_visible_rows_can_make_mount_scope_ambiguous() {
    let f = Fixture::new();
    let c = f.seed();
    register(&c, A, ID_A);
    register(&c, B, ID_B);
    events(&c, "inside", 0, &[(Some(A), Some(12))]);
    let unmapped = Some("/mnt/z/other");
    events(&c, "old-projection", 0, &[(unmapped, Some(12))]);
    events(&c, "old-projection", 1, &[(Some(B), Some(12))]);
    events(&c, "old-source", 0, &[(unmapped, Some(12))]);
    // A Rollback retains (0,0) and advances the source generation, not the projection.
    c.execute("INSERT INTO raw_events (ingested_at, schema_version, source_type, source_location, source_path, source_session_id, seq, source_revision, event_type, project_root, occurred_at_unix_ms, event_json) SELECT ingested_at, schema_version, source_type, source_location, source_path, source_session_id, seq, 1, event_type, ?1, occurred_at_unix_ms, event_json FROM raw_events WHERE source_session_id='old-source'", [B]).unwrap();
    c.execute_batch("INSERT INTO current_head VALUES ('claude_code','local','C:/fixture/sources/old-projection.jsonl',0,1,0), ('claude_code','local','C:/fixture/sources/old-source.jsonl',1,0,0);").unwrap();
    events(&c, "erased-session", 0, &[(unmapped, Some(12))]);
    events(&c, "erased-source", 0, &[(unmapped, Some(12))]);
    c.execute_batch("INSERT INTO tombstones VALUES ('session','erased-session',1), ('source_path','C:/fixture/sources/erased-source.jsonl',1);").unwrap();
    let project = || report(&f.range(ALPHA))["projects"][0].clone();
    let visible_only = project();
    assert_eq!(visible_only["scope"], "resolved");
    assert_eq!(
        visible_only["sources"]["claude_code"]["session"]["active_sessions"],
        1
    );

    events(&c, "visible-unmapped", 0, &[(unmapped, Some(12))]);
    assert_eq!(project()["scope"], "ambiguous");
    assert_eq!(project()["sources"], json!({}));
    c.execute(
        "INSERT INTO tombstones VALUES ('session','visible-unmapped',2)",
        [],
    )
    .unwrap();
    assert_eq!(project(), visible_only);
}

#[test]
fn direct_exclusion_is_not_overwritten_by_unknown_ancestry() {
    let f = Fixture::new();
    let c = f.seed();
    register(&c, A, ID_A);
    events(&c, "child", 0, &[(Some(A), Some(12))]);
    let counts =
        || report(&f.range(ALPHA))["projects"][0]["sources"]["claude_code"]["session"].clone();
    let sidecar = f.dir.join("bindings.json");
    let parent = bound("parent", true, false, None);
    for (read, temporary) in [(false, false), (true, true), (true, false)] {
        std::fs::write(
            &sidecar,
            policy(&[
                parent.clone(),
                bound("child", read, temporary, Some("parent")),
            ]),
        )
        .unwrap();
        let result = counts();
        let excluded = !read || temporary;
        assert_eq!(result["active_sessions"], u64::from(!excluded));
        assert_eq!(result["excluded"]["binding"], u64::from(excluded));
        assert_eq!(result["excluded"]["unknown_binding"], 0);
    }
    std::fs::write(
        &sidecar,
        policy(&[
            parent,
            bound("child", false, false, Some("parent")),
            bound("child", true, false, Some("parent")),
        ]),
    )
    .unwrap();
    let conflict = counts();
    assert_eq!(conflict["active_sessions"], 0);
    assert_eq!(conflict["excluded"]["binding"], 0);
    assert_eq!(conflict["excluded"]["unknown_binding"], 1);
}

#[test]
fn range_failure_receipt_survives_disabled_diagnostics() {
    let f = Fixture::new();
    let c = f.seed();
    register(&c, A, ID_A);
    events(&c, "inside", 0, &[(Some(A), Some(12))]);
    let good = [
        "session-range",
        "--project",
        "P=git:example.com/alpha",
        "--start-ms",
        "10",
        "--end-ms",
        "20",
    ];
    let quiet_failure = |args: &[&str], message: &str| {
        for filter in ["off", "sv-cli=off"] {
            let out = f.cli_with_log(args, filter);
            failed(&out);
            // An exact redacted diagnostic also prevents accidental messages with row details.
            assert_eq!(String::from_utf8_lossy(&out.stderr).trim(), message);
        }
    };
    for filter in ["off", "sv-cli=off"] {
        let control = f.cli_with_log(&good, filter);
        assert_eq!(
            report(&control)["projects"][0]["sources"]["claude_code"]["session"]["active_sessions"],
            1
        );
        assert!(control.stderr.is_empty());
    }
    let mut bad = good;
    bad[2] = "not-a-project-pair";
    quiet_failure(&bad, "session-range requires LABEL=ID for each project");
    bad[2] = "P= git:example.com/alpha";
    quiet_failure(&bad, "session-range: project labels and canonical IDs must be non-empty and unique; labels use ASCII letters, digits, '_' or '-'");
    bad = good;
    bad[6] = "10";
    quiet_failure(
        &bad,
        "session-range: a non-empty project allowlist and start < end are required",
    );
    let read_failure = "session-range failed to read complete scoped metadata";
    c.execute(
        "INSERT INTO tombstones VALUES ('unknown_scope','fixture',1)",
        [],
    )
    .unwrap();
    quiet_failure(&good, read_failure);
    c.execute("DELETE FROM tombstones WHERE scope='unknown_scope'", [])
        .unwrap();
    c.execute(
        "UPDATE raw_events SET occurred_at_unix_ms='invalid' WHERE source_session_id='inside'",
        [],
    )
    .unwrap();
    quiet_failure(&good, read_failure);
}

#[test]
fn range_does_not_use_old_grants_or_invent_parent_lineage() {
    let f = Fixture::new();
    let c = f.seed();
    register(&c, A, ID_A);
    register(&c, B, ID_B);
    for sid in ["changed", "linked", "unknown"] {
        events(&c, sid, 0, &[(Some(A), Some(12))]);
    }
    events(
        &c,
        "mixed-denied",
        0,
        &[(Some(A), Some(12)), (Some(B), Some(21))],
    );
    let counts =
        || report(&f.range(ALPHA))["projects"][0]["sources"]["claude_code"]["session"].clone();
    let allow = bound("changed", true, false, None);
    c.execute(
        "INSERT OR REPLACE INTO store_meta VALUES ('session_bindings_json', ?1)",
        [policy(std::slice::from_ref(&allow))],
    )
    .unwrap();
    assert_eq!(counts()["active_sessions"], 3);
    let sidecar = f.dir.join("bindings.json");
    std::fs::write(&sidecar, policy(std::slice::from_ref(&allow))).unwrap();
    assert_eq!(
        counts()["active_sessions"],
        3,
        "two agreeing grants are not a conflict"
    );
    std::fs::write(
        &sidecar,
        policy(&[
            bound("changed", false, false, None),
            bound("linked", true, false, Some("parent")),
            bound("parent", true, true, None),
            bound("mixed-denied", false, false, None),
        ]),
    )
    .unwrap();
    let after = counts();
    assert_eq!(after["active_sessions"], 0);
    assert_eq!(
        after["excluded"]["unknown_binding"], 2,
        "contradictory grant and absent parent evidence"
    );
    assert_eq!(
        after["excluded"]["binding"], 1,
        "confirmed temporary ancestor"
    );
    assert_eq!(
        after["excluded"]["mixed_project"], 1,
        "mixed project takes precedence over binding"
    );
    std::fs::write(
        &sidecar,
        policy(&[
            bound("linked", true, false, Some("parent")),
            bound("parent", true, false, None),
        ]),
    )
    .unwrap();
    assert_eq!(
        counts()["active_sessions"],
        3,
        "allowed ancestry is not an exclusion"
    );
}

#[test]
fn range_holds_codex_when_ancestor_policy_exists_but_lineage_is_not_in_metadata() {
    let f = Fixture::new();
    let c = f.seed();
    register(&c, A, ID_A);
    for sid in ["codex-hidden", "codex-linked", "ordinary"] {
        events(&c, sid, 0, &[(Some(A), Some(12))]);
    }
    c.execute("UPDATE raw_events SET source_type='codex' WHERE source_session_id IN ('codex-hidden','codex-linked')", []).unwrap();
    let codex = |sid, read, parent| {
        let mut record = bound(sid, read, false, parent);
        record["nativeSource"]["backend"] = json!("codex-cli");
        record
    };
    let counts = || report(&f.range(ALPHA))["projects"][0]["sources"].clone();
    assert_eq!(counts()["codex"]["session"]["active_sessions"], 2);
    let sidecar = f.dir.join("bindings.json");
    std::fs::write(
        &sidecar,
        policy(&[
            codex("parent", false, None),
            codex("codex-linked", true, Some("parent")),
        ]),
    )
    .unwrap();
    let after = counts();
    assert_eq!(after["codex"]["session"]["excluded"]["unknown_binding"], 1);
    assert_eq!(after["codex"]["session"]["excluded"]["binding"], 1);
    assert_eq!(after["codex"]["session"]["active_sessions"], 0);
    assert_eq!(
        after["claude_code"]["session"]["active_sessions"], 1,
        "an unrelated provider is not held"
    );
    std::fs::write(
        &sidecar,
        policy(&[
            codex("parent", true, None),
            codex("codex-linked", true, Some("parent")),
        ]),
    )
    .unwrap();
    assert_eq!(counts()["codex"]["session"]["active_sessions"], 2);
}

#[test]
fn range_requires_current_identity_evidence_and_proven_mount_aliases() {
    let f = Fixture::new();
    let c = f.seed();
    register(&c, A, ID_A);
    events(&c, "inside", 0, &[(Some(A), Some(12))]);
    let project = || report(&f.range(ALPHA))["projects"][0].clone();
    assert_eq!(
        project()["sources"]["claude_code"]["session"]["active_sessions"],
        1
    );
    let observe = |outcome: &str, at: i64| {
        c.execute(
            "INSERT OR REPLACE INTO project_identity_probe VALUES (?1,?2,NULL,?3)",
            params![A, outcome, at],
        )
        .unwrap()
    };
    observe("no_identity", 0);
    assert_eq!(
        project()["scope"],
        "resolved",
        "an older probe cannot erase newer identity evidence"
    );
    observe("no_identity", 1);
    assert_eq!(
        project()["scope"],
        "ambiguous",
        "equal timestamps do not prove a newer grant"
    );
    assert_eq!(project()["sources"], json!({}));
    observe("checkout_missing", 2);
    assert_eq!(
        project()["sources"]["claude_code"]["session"]["active_sessions"],
        1
    );
    let alias = "wsl:fixture:/mnt/c/fixture/alpha";
    register(&c, alias, ID_B);
    assert_eq!(project()["scope"], "ambiguous");
    assert_eq!(project()["sources"], json!({}));
    c.execute(
        "DELETE FROM project_identity WHERE project_root=?1",
        [alias],
    )
    .unwrap();
    c.execute(
        "DELETE FROM project_root_registry WHERE root_path=?1",
        [alias],
    )
    .unwrap();
    c.execute(
        "INSERT INTO tombstones VALUES ('project_root',?1,1)",
        [alias],
    )
    .unwrap();
    assert_eq!(
        project()["scope"],
        "ambiguous",
        "unmapped erase alias alone must hold the scope"
    );
    assert_eq!(project()["sources"], json!({}));
}

#[test]
fn range_fails_on_unknown_erasure_and_invalid_scoped_time() {
    let f = Fixture::new();
    let c = f.seed();
    register(&c, A, ID_A);
    register(&c, B, ID_B);
    events(&c, "inside", 0, &[(Some(A), Some(12))]);
    events(&c, "out-of-scope", 0, &[(Some(B), Some(12))]);
    c.execute("UPDATE raw_events SET occurred_at_unix_ms='invalid' WHERE source_session_id='out-of-scope'", []).unwrap();
    assert_eq!(
        report(&f.range(ALPHA))["projects"][0]["sources"]["claude_code"]["session"]
            ["active_sessions"],
        1
    );
    c.execute(
        "INSERT INTO tombstones VALUES ('new_scope','fixture',1)",
        [],
    )
    .unwrap();
    failed(&f.range(ALPHA));
    c.execute("DELETE FROM tombstones WHERE scope='new_scope'", [])
        .unwrap();
    assert_eq!(
        report(&f.range(ALPHA))["projects"][0]["sources"]["claude_code"]["session"]
            ["active_sessions"],
        1
    );
    for value in [
        rusqlite::types::Value::Text("invalid".into()),
        rusqlite::types::Value::Real(12.5),
        rusqlite::types::Value::Blob(vec![1]),
    ] {
        c.execute(
            "UPDATE raw_events SET occurred_at_unix_ms=?1 WHERE source_session_id='inside'",
            [value],
        )
        .unwrap();
        failed(&f.range(ALPHA));
    }
    c.execute(
        "UPDATE raw_events SET occurred_at_unix_ms=NULL WHERE source_session_id='inside'",
        [],
    )
    .unwrap();
    let unknown = &report(&f.range(ALPHA))["projects"][0]["sources"]["claude_code"]["session"];
    assert_eq!(unknown["active_sessions"], 0);
    assert_eq!(unknown["unknown_time_sessions"], 0);
    assert_eq!(unknown["untimed_only"]["sessions"], 1);
}

/// Rows as the real parsers and `scan-all` store them, rather than rows inserted by hand.
#[test]
fn range_counts_sessions_from_scanned_claude_and_codex_logs() {
    const AT: &str = "1970-01-01T00:00:00.012Z";
    let f = Fixture::new();
    let c = f.seed();
    let root = if cfg!(windows) { A } else { "/fixture/alpha" };
    register(&c, root, ID_A);
    let write = |path: PathBuf, rows: &[Value]| {
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let text: String = rows.iter().map(|row| format!("{row}\n")).collect();
        std::fs::write(path, text).unwrap();
    };
    let chat = |sid: &str, cwd: &str| {
        vec![
            json!({"type":"user","sessionId":sid,"cwd":cwd,"timestamp":AT,
                "message":{"role":"user","content":"synthetic"}}),
            json!({"type":"assistant","sessionId":sid,"cwd":cwd,"timestamp":AT,
                "message":{"role":"assistant","content":[{"type":"text","text":"synthetic"}]}}),
        ]
    };
    // Claude request records carry a message and a session ID, but neither `cwd` nor a time.
    let blob = |sid: &str| {
        json!({"type":"api-request-blob","hash":"h","sessionId":sid,
            "message":{"role":"system","content":"synthetic"}})
    };
    let claude = f.dir.join("claude/projects/p");
    write(claude.join("plain.jsonl"), &chat("plain", root));
    write(
        claude.join("nested.jsonl"),
        &chat("nested", &format!("{root}/sub")),
    );
    for (file, sid) in [("blob", "blob"), ("blob/subagents/agent-a1", "blob")] {
        let mut rows = chat(sid, root);
        rows.push(blob(sid));
        write(claude.join(format!("{file}.jsonl")), &rows);
    }
    write(
        f.dir
            .join("codex/sessions/1970/01/01/rollout-1970-01-01T00-00-00-x.jsonl"),
        &[
            json!({"type":"session_meta","timestamp":AT,"payload":{"id":"x","cwd":root}}),
            json!({"type":"response_item","timestamp":AT,"payload":{"type":"message","role":"user",
                "content":[{"type":"input_text","text":"synthetic"}]}}),
        ],
    );
    let state = f.dir.join("state.json");
    let scan = f
        .command("error")
        .env("CLAUDE_CONFIG_DIR", f.dir.join("claude"))
        .env("CODEX_HOME", f.dir.join("codex"))
        .env("SVAULT_ANTIGRAVITY_CLI_DIR", f.dir.join("no-antigravity"))
        .env("SVAULT_JSONL_DIR", f.dir.join("no-jsonl"))
        .env_remove("SVAULT_DSH_SESSIONS_DIR")
        .env_remove("SVAULT_DSH_HOME")
        .args(["scan-all", "--only", "claude-code", "--only", "codex"])
        .args(["--write-store", "--state", state.to_str().unwrap()])
        .arg("--store")
        .arg(&f.db)
        .output()
        .unwrap();
    assert!(
        scan.status.success(),
        "{}",
        String::from_utf8_lossy(&scan.stderr)
    );
    let blobs: i64 = c
        .query_row(
            "SELECT COUNT(*) FROM raw_events WHERE project_root IS NULL AND occurred_at_unix_ms IS NULL AND source_type='claude_code'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(blobs, 2, "the fixture must contain the observed row shape");

    let project = report(&f.range(ALPHA))["projects"][0].clone();
    assert_eq!(project["scope"], "resolved");
    let sessions = &project["sources"]["claude_code"]["session"];
    assert_eq!(sessions["active_sessions"], 3, "{sessions}");
    assert_eq!(sessions["window_events"], 6);
    assert_eq!(sessions["fully_contained_sessions"], 3);
    assert_eq!(sessions["missing_project_sessions"], 1);
    assert_eq!(sessions["excluded"], no_exclusions());
    let subagents = &project["sources"]["claude_code"]["subagent"];
    assert_eq!(subagents["active_sessions"], 1, "{subagents}");
    assert_eq!(subagents["window_events"], 2);
    assert_eq!(subagents["excluded"], no_exclusions());
    let codex = &project["sources"]["codex"]["session"];
    assert_eq!(codex["active_sessions"], 1, "{codex}");
}

fn no_exclusions() -> Value {
    json!({"unknown_source":0, "mixed_project":0, "unresolved_project":0, "binding":0, "unknown_binding":0})
}

#[test]
fn range_separates_missing_unresolved_and_other_project_evidence() {
    // One in-window row of P plus exactly one extra row.
    let base = (Some(A), Some(12));
    let run = |rows: &[(Option<&str>, Option<i64>)]| {
        let f = Fixture::new();
        let c = f.seed();
        register(&c, A, ID_A);
        register(&c, B, ID_B);
        c.execute(
            "INSERT INTO project_root_registry VALUES ('C:/fixture/no-identity','C:/fixture/no-identity','git',1,1)",
            [],
        )
        .unwrap();
        events(&c, "one", 0, rows);
        report(&f.range(ALPHA))["projects"][0]["sources"]["claude_code"]["session"].clone()
    };
    for (missing, time, contained) in [
        (None, Some(13), 1),
        (None, None, 1),
        (Some("  "), None, 1),
        (None, Some(25), 0),
    ] {
        let r = run(&[base, (missing, time)]);
        assert_eq!(r["active_sessions"], 1, "{r}");
        assert_eq!(r["window_events"], 1, "an unattributed row is not activity");
        assert_eq!(r["missing_project_sessions"], 1);
        assert_eq!(r["unknown_time_sessions"], 0);
        assert_eq!(r["fully_contained_sessions"], contained);
        assert_eq!(r["cross_boundary_sessions"], 1 - contained);
        assert_eq!(r["excluded"], no_exclusions());
    }
    for (path, reason) in [
        ("C:/fixture/alpha/sub", "unresolved_project"),
        ("C:/fixture/elsewhere", "unresolved_project"),
        ("C:/fixture/no-identity", "unresolved_project"),
        (B, "mixed_project"),
    ] {
        for time in [Some(13), Some(25), None] {
            let r = run(&[base, (Some(path), time), (None, None)]);
            assert_eq!(r["active_sessions"], 0, "{path}: {r}");
            let mut expected = no_exclusions();
            expected[reason] = json!(1);
            assert_eq!(r["excluded"], expected, "{path}");
        }
    }
    let r = run(&[
        base,
        (Some("C:/fixture/elsewhere"), Some(13)),
        (Some(B), Some(13)),
    ]);
    assert_eq!(r["excluded"]["mixed_project"], 1, "one reason per session");
    assert_eq!(r["excluded"]["unresolved_project"], 0);

    let r = run(&[base, (Some(A), None)]);
    assert_eq!(r["active_sessions"], 1);
    assert_eq!(r["unknown_time_sessions"], 1);

    // Known activity is all outside; only an untimed row makes this a candidate.
    let r = run(&[(Some(A), Some(25)), (Some(A), None), (None, None)]);
    assert_eq!(r["active_sessions"], 0);
    assert_eq!(r["excluded"], no_exclusions());
    assert_eq!(r["untimed_only"]["sessions"], 1);
    let r = run(&[(Some(A), None), (Some(B), Some(12))]);
    assert_eq!(
        r["excluded"],
        no_exclusions(),
        "no in-window evidence for P"
    );
    assert_eq!(r["untimed_only"]["sessions"], 0);
    assert_eq!(r["untimed_only"]["excluded"]["mixed_project"], 1);
}

#[test]
fn range_ignores_configuration_snapshots() {
    let f = Fixture::new();
    let c = f.seed();
    register(&c, A, ID_A);
    events(&c, "snapshot", 0, &[(Some(A), None), (Some(A), Some(12))]);
    let sources = || report(&f.range(ALPHA))["projects"][0]["sources"].clone();
    assert_eq!(sources()["claude_code"]["session"]["active_sessions"], 1);
    c.execute(
        "UPDATE raw_events SET event_type='config_snapshot' WHERE source_session_id='snapshot'",
        [],
    )
    .unwrap();
    assert_eq!(sources(), json!({}));
}

/// Claude stores the parent's ID in each `<parent>/subagents/*.jsonl` file.
#[test]
fn range_judges_subagent_files_by_their_parent_session() {
    let f = Fixture::new();
    let c = f.seed();
    register(&c, A, ID_A);
    let path = "C:/fixture/sources/parent/subagents/agent-a1.jsonl";
    events(&c, "parent", 0, &[(Some(A), Some(12))]);
    events_at(&c, path, "parent", 0, &[(Some(A), Some(13))]);
    let sidecar = f.dir.join("bindings.json");
    let counts = |policy: String| {
        std::fs::write(&sidecar, policy).unwrap();
        report(&f.range(ALPHA))["projects"][0]["sources"]["claude_code"].clone()
    };
    let check = |policy: String, active: u64, reason: Option<&str>| {
        let r = counts(policy);
        for unit in ["session", "subagent"] {
            let mut expected = no_exclusions();
            if let Some(reason) = reason {
                expected[reason] = json!(1);
            }
            assert_eq!(r[unit]["active_sessions"], active, "{unit}: {r}");
            assert_eq!(r[unit]["excluded"], expected, "{unit}");
        }
    };
    let grandparent = |read, temporary| bound("grandparent", read, temporary, None);
    let linked = || bound("parent", true, false, Some("grandparent"));
    check(policy(&[]), 1, None);
    check(policy(&[bound("parent", true, false, None)]), 1, None);
    check(policy(&[linked(), grandparent(true, false)]), 1, None);
    check(
        policy(&[bound("parent", false, false, None)]),
        0,
        Some("binding"),
    );
    check(
        policy(&[bound("parent", true, true, None)]),
        0,
        Some("binding"),
    );
    check(
        policy(&[linked(), grandparent(true, true)]),
        0,
        Some("binding"),
    );
    check(
        policy(&[linked(), grandparent(false, false)]),
        0,
        Some("binding"),
    );
    // A restrictive rule elsewhere may cover an ancestor nobody recorded.
    check(
        policy(&[bound("other", false, false, None)]),
        0,
        Some("unknown_binding"),
    );
    // A real self-reference or cycle in the bindings is still unknown.
    check(
        policy(&[bound("parent", true, false, Some("parent"))]),
        0,
        Some("unknown_binding"),
    );
    check(
        policy(&[linked(), bound("grandparent", true, false, Some("parent"))]),
        0,
        Some("unknown_binding"),
    );
    // A rule that names only the parent transcript reaches its subagents.
    check(
        json!({"schemaVersion":1,"bindings":[],"pendingSources":[{"backend":"claude-cli",
            "sourceLocation":"local","sourcePath":"C:/fixture/sources/parent.jsonl"}]})
        .to_string(),
        0,
        Some("unknown_binding"),
    );
    // A rule for the subagent file alone does not touch the parent.
    let mut own = bound("agent-a1", false, false, None);
    own["nativeSource"]["sourcePath"] = json!(path);
    let r = counts(policy(&[own, bound("parent", true, false, None)]));
    assert_eq!(r["subagent"]["active_sessions"], 0, "{r}");
}
