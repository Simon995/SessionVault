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
        #[cfg(windows)]
        let exe = self.dir.join("svault.exe");
        #[cfg(not(windows))]
        let exe = PathBuf::from(env!("CARGO_BIN_EXE_svault"));
        Command::new(exe)
            .current_dir(&self.dir)
            .env("SVAULT_LOG", logging)
            .env("SVAULT_KEY_FILE", self.dir.join("store.key"))
            .env("SVAULT_SESSION_BINDINGS", self.dir.join("bindings.json"))
            .env_remove("SVAULT_ACCEPTANCE_KEY")
            .env_remove("SVAULT_ANTIGRAVITY_SESSION_BINDINGS")
            .args(args)
            .arg("--store")
            .arg(&self.db)
            .output()
            .unwrap()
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
    assert_eq!(json["report"]["schema_version"], 1);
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
    events(&c, "untimed", 0, &[(Some(A), None)]);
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
        json!({
            "active_sessions": 4, "window_events": 5, "active_days": 1,
            "fully_contained_sessions": 2, "cross_boundary_sessions": 1, "unknown_time_sessions": 2,
            "excluded_project_sessions": 2, "excluded_binding_sessions": 0,
            "unknown_binding_sessions": 0, "unknown_source_sessions": 0
        })
    );
    assert_eq!(
        r["projects"][1]["sources"]["claude_code"]["fully_contained_sessions"],
        1
    );
    assert_eq!(r["projects"][1]["sources"]["codex"]["window_events"], 1);
    assert_eq!(
        r["projects"][1]["sources"]["unknown"]["unknown_source_sessions"],
        1
    );
    assert_eq!(r["projects"][1]["sources"]["unknown"]["window_events"], 0);
    let stdout = String::from_utf8(out.stdout).unwrap();
    for private in [
        "not-a-known-provider",
        ID_A,
        ID_B,
        ID_C,
        "C:/fixture",
        "not-readable-body",
        "other-late",
        "untimed",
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
        report(&f.cli(args))["projects"][0]["sources"]["claude_code"]["active_days"].clone()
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
    let counts = |out: Output| report(&out)["projects"][0]["sources"]["claude_code"].clone();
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
    assert_eq!(after["excluded_binding_sessions"], 1);
    assert_eq!(after["unknown_binding_sessions"], 2);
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
    assert_eq!(visible_only["sources"]["claude_code"]["active_sessions"], 1);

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
    let counts = || report(&f.range(ALPHA))["projects"][0]["sources"]["claude_code"].clone();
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
        assert_eq!(result["excluded_binding_sessions"], u64::from(excluded));
        assert_eq!(result["unknown_binding_sessions"], 0);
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
    assert_eq!(conflict["excluded_binding_sessions"], 0);
    assert_eq!(conflict["unknown_binding_sessions"], 1);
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
            report(&control)["projects"][0]["sources"]["claude_code"]["active_sessions"],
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
    let counts = || report(&f.range(ALPHA))["projects"][0]["sources"]["claude_code"].clone();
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
        after["unknown_binding_sessions"], 2,
        "contradictory grant and absent parent evidence"
    );
    assert_eq!(
        after["excluded_binding_sessions"], 1,
        "confirmed temporary ancestor"
    );
    assert_eq!(
        after["excluded_project_sessions"], 1,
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
    assert_eq!(counts()["codex"]["active_sessions"], 2);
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
    assert_eq!(after["codex"]["unknown_binding_sessions"], 1);
    assert_eq!(after["codex"]["excluded_binding_sessions"], 1);
    assert_eq!(after["codex"]["active_sessions"], 0);
    assert_eq!(
        after["claude_code"]["active_sessions"], 1,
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
    assert_eq!(counts()["codex"]["active_sessions"], 2);
}

#[test]
fn range_requires_current_identity_evidence_and_proven_mount_aliases() {
    let f = Fixture::new();
    let c = f.seed();
    register(&c, A, ID_A);
    events(&c, "inside", 0, &[(Some(A), Some(12))]);
    let project = || report(&f.range(ALPHA))["projects"][0].clone();
    assert_eq!(project()["sources"]["claude_code"]["active_sessions"], 1);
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
    assert_eq!(project()["sources"]["claude_code"]["active_sessions"], 1);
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
        report(&f.range(ALPHA))["projects"][0]["sources"]["claude_code"]["active_sessions"],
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
        report(&f.range(ALPHA))["projects"][0]["sources"]["claude_code"]["active_sessions"],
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
    let unknown = &report(&f.range(ALPHA))["projects"][0]["sources"]["claude_code"];
    assert_eq!(unknown["active_sessions"], 0);
    assert_eq!(unknown["unknown_time_sessions"], 1);
}
