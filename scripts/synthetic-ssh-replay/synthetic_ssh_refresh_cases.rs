//! End-to-end fixtures and assertions for the pinned refresh harness.
#![cfg(test)]

use super::*;
use crate::storage::config::AppConfig;
use rusqlite::{types::Value, Connection, OpenFlags};
use serde_json::json;
use session_vault::{SourceLocation, SourceMode, SourceType, StoreKey};
use std::{
    io::Write,
    sync::atomic::{AtomicUsize, Ordering},
    time::Duration,
};

const ACTIVE: usize = 0;
const LOCAL: usize = 1;
const WSL: usize = 2;
const ARCHIVE: usize = 3;
const SSH: &str = "11111111-2222-3333-4444-555555555555";
const WORK: &str = "/home/u/work";
const LOOSE: &str = "Q:/synthetic/unregistered";
const LOCAL_ROOT: &str = "Q:/synthetic/registered";
const WSL_ROOT: &str = "wsl:Fixture:/home/u/work";
const FIXED_MTIME_SECS: u64 = 1_767_225_600;

struct Fixture {
    base: PathBuf,
    outside: PathBuf,
    index_path: PathBuf,
    store_path: PathBuf,
}

fn save(path: &Path, bytes: &[u8]) {
    fs::File::create_new(path)
        .unwrap()
        .write_all(bytes)
        .unwrap();
}

fn source(t: SourceType, location: SourceLocation, path: String) -> SourceRef {
    SourceRef {
        source_type: t,
        source_mode: SourceMode::AppendLog,
        source_location: location,
        path: path.into(),
        project_root: None,
        artifact_kind: None,
    }
}

fn specs() -> [SourceRef; 5] {
    let ssh = |id: &str| {
        source(
            SourceType::ClaudeCode,
            SourceLocation::Local,
            format!("Q:/synthetic/.claude/projects/ssh-{SSH}/{id}.jsonl"),
        )
    };
    [
        ssh("active"),
        source(
            SourceType::ClaudeCode,
            SourceLocation::Local,
            "Q:/synthetic/.claude/projects/local/control.jsonl".into(),
        ),
        source(
            SourceType::Codex,
            SourceLocation::Wsl("Fixture".into()),
            "/home/u/codex/rollout-packed.jsonl".into(),
        ),
        ssh("archive"),
        source(
            SourceType::Codex,
            SourceLocation::Wsl("UnavailableFixture".into()),
            "/home/u/codex/unknown.jsonl".into(),
        ),
    ]
}

fn claude(id: &str, cwd: &str, tokens: u64) -> Vec<u8> {
    let payload = json!({
        "type": "assistant", "cwd":cwd, "sessionId":id, "uuid":format!("message-{id}"),
        "requestId":format!("request-{id}"), "timestamp":"2026-01-01T00:00:01Z",
        "message":{"id":format!("assistant-{id}"),"role":"assistant","model":"claude-sonnet", "content":[{"type":"text","text":"synthetic"}],
                   "usage":{"input_tokens":tokens,"output_tokens":3,"cache_creation_input_tokens":0,"cache_read_input_tokens":0}}
    });
    format!("{payload}\n").into_bytes()
}

fn receipt(dir: &Path, i: usize, packed: bool, payload: &[u8]) -> Receipt {
    let path = slot(dir, i, packed);
    let mut file = fs::File::create_new(&path).unwrap();
    file.write_all(payload).unwrap();
    file.set_times(
        fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(FIXED_MTIME_SECS)),
    )
    .unwrap();
    drop(file);
    let (data, mtime_ns) = checked_slot(&path);
    assert_eq!(data, payload);
    Receipt::Present {
        size: data.len() as u64,
        mtime_ns,
        sha256: hash(&data),
    }
}

impl Fixture {
    fn new() -> Self {
        static COUNT: AtomicUsize = AtomicUsize::new(0);
        let parent = Path::new(env!("CARGO_MANIFEST_DIR"));
        for dir in parent.ancestors() {
            ordinary(dir, true);
        }
        let base = parent.join(format!(
            "synthetic-run-{}-{}",
            std::process::id(),
            COUNT.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir(&base).unwrap();
        let outside = base.join("outside-frozen-input");
        fs::create_dir(&outside).unwrap();
        save(
            &outside.join("manifest.json"),
            b"readable outside sentinel\n",
        );
        Self {
            index_path: base.join("index.db"),
            store_path: base.join("total.db"),
            base,
            outside,
        }
    }

    fn databases(&self) -> (Db, TotalStore) {
        for p in [&self.index_path, &self.store_path] {
            if p.exists() {
                ordinary(p, false);
            }
        }
        (
            Db::open_at(&self.index_path).unwrap(),
            TotalStore::open_with_key(&self.store_path, StoreKey::from_bytes([42; 32])).unwrap(),
        )
    }

    fn manifest(
        &self,
        name: &str,
        archive_present: bool,
        misses: HashMap<String, (String, i64)>,
        decision_secs: i64,
    ) -> (PathBuf, Manifest) {
        let archive_body = archive_present.then(|| claude("ssh-archive", WORK, 19));
        self.configured_manifest(name, archive_body.as_deref(), misses, decision_secs, |_| ())
    }

    fn configured_manifest(
        &self,
        name: &str,
        archive_body: Option<&[u8]>,
        misses: HashMap<String, (String, i64)>,
        decision_secs: i64,
        configure: impl FnOnce(&mut Manifest),
    ) -> (PathBuf, Manifest) {
        let dir = self.base.join(name);
        fs::create_dir(&dir).unwrap();
        let pairs = specs()
            .into_iter()
            .enumerate()
            .map(|(i, source)| {
                let (plain, packed) = match i {
                    ACTIVE => (
                        receipt(&dir, i, false, &claude("ssh-active", LOOSE, 11)),
                        Receipt::ConfirmedAbsent,
                    ),
                    LOCAL => (
                        receipt(&dir, i, false, &claude("local-control", LOOSE, 13)),
                        Receipt::ConfirmedAbsent,
                    ),
                    WSL => (
                        Receipt::ConfirmedAbsent,
                        receipt(
                            &dir,
                            i,
                            true,
                            include_bytes!("synthetic-ssh-codex.jsonl.zst"),
                        ),
                    ),
                    ARCHIVE => (
                        archive_body.map_or(Receipt::ConfirmedAbsent, |body| {
                            receipt(&dir, i, false, body)
                        }),
                        Receipt::ConfirmedAbsent,
                    ),
                    _ => (Receipt::Unknown, Receipt::Unknown),
                };
                Pair {
                    source,
                    plain,
                    packed,
                }
            })
            .collect();
        let mut manifest = Manifest {
            pairs,
            mounts: vec![("/mnt/q".into(), "Q:".into())],
            decision_secs,
            misses: misses.into_iter().collect(),
            root_answers: BTreeMap::from([(LOOSE.into(), RootAnswer::NoRoot)]),
            identity_roots: vec![LOCAL_ROOT.into(), WSL_ROOT.into()],
            unreachable_from_host: Vec::new(),
        };
        configure(&mut manifest);
        save(
            &dir.join("manifest.json"),
            &serde_json::to_vec_pretty(&manifest).unwrap(),
        );
        (dir, manifest)
    }

    fn round(
        &self,
        db: &Db,
        store: &TotalStore,
        frozen: &Path,
        manifest: &Manifest,
    ) -> (super::super::SessionIndexRefreshResult, Trace) {
        install(Replay {
            frozen,
            outside: &self.outside,
            manifest,
            denied: None,
            index: db,
            store,
        });
        let spawns = session_vault::wsl::spawn_count();
        let result =
            super::super::refresh_index(&AppConfig::default(), db, false, Some(store)).unwrap();
        assert_eq!(session_vault::wsl::spawn_count(), spawns);
        let trace = with(|s| {
            for expected in [
                Outlet::Discovery,
                Outlet::Prefetch,
                Outlet::Body,
                Outlet::Roots,
                Outlet::Identity,
                Outlet::Locations,
            ] {
                assert!(
                    s.outlets.contains(&expected),
                    "refresh never reached {expected:?}"
                );
            }
            let expected_sources: Vec<_> = manifest
                .pairs
                .iter()
                .enumerate()
                .filter_map(|(i, pair)| pair.chosen().map(|_| i))
                .collect();
            assert_eq!(s.body_sources, expected_sources);
            std::mem::take(&mut s.trace)
        });
        assert!(trace.initial.is_some());
        assert_eq!(result.parse_error_files, 0);
        (result, trace)
    }
}

fn guard_stage(stage: Outlet) {
    let fixture = Fixture::new();
    let (db, store) = fixture.databases();
    let (dir, manifest) = fixture.manifest(
        "guard-input",
        true,
        HashMap::new(),
        super::super::now_unix_secs() as i64,
    );
    install(Replay {
        frozen: &dir,
        outside: &fixture.outside,
        manifest: &manifest,
        denied: Some(stage),
        index: &db,
        store: &store,
    });
    let marker = format!("REPLAY_OUTSIDE_{stage:?}");
    let outside_path = fixture.outside.join("manifest.json");
    assert_eq!(
        fs::read(&outside_path).unwrap(),
        b"readable outside sentinel\n"
    );
    let spawns = session_vault::wsl::spawn_count();
    let caught = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        super::super::refresh_index(&AppConfig::default(), &db, false, Some(&store))
    }))
    .expect_err("unsealed outlet failed to stop the actual refresh");
    assert_eq!(
        caught.downcast_ref::<String>().map(String::as_str),
        Some(marker.as_str())
    );
    assert_eq!(session_vault::wsl::spawn_count(), spawns);
    assert_eq!(
        fs::read(outside_path).unwrap(),
        b"readable outside sentinel\n"
    );
    println!("SYNTHETIC_OUTLET_DENIED {stage:?}");
}

#[test]
fn guard_discovery() {
    guard_stage(Outlet::Discovery);
}
#[test]
fn guard_prefetch() {
    guard_stage(Outlet::Prefetch);
}
#[test]
fn guard_body() {
    guard_stage(Outlet::Body);
}
#[test]
fn guard_roots() {
    guard_stage(Outlet::Roots);
}
#[test]
fn guard_identity() {
    guard_stage(Outlet::Identity);
}
#[test]
fn guard_locations() {
    guard_stage(Outlet::Locations);
}

fn query(db: &Connection, sql: &str) -> Vec<Vec<Value>> {
    let mut stmt = db.prepare(sql).unwrap();
    let columns = stmt.column_count();
    stmt.query_map([], |row| {
        (0..columns)
            .map(|i| row.get::<_, Value>(i))
            .collect::<Result<Vec<_>, _>>()
    })
    .unwrap()
    .collect::<Result<Vec<_>, _>>()
    .unwrap()
}

fn read_db(path: &Path) -> Connection {
    ordinary(path, false);
    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap()
}

fn table(db: &Connection, name: &str) -> Vec<Vec<Value>> {
    let mut pk = query(db, &format!("PRAGMA table_info({name})"));
    pk.retain(|row| matches!(row[5], Value::Integer(n) if n > 0));
    pk.sort_by_key(|row| match row[5] {
        Value::Integer(n) => n,
        _ => unreachable!(),
    });
    let order = pk
        .iter()
        .map(|row| match &row[1] {
            Value::Text(n) => n.as_str(),
            _ => unreachable!(),
        })
        .collect::<Vec<_>>()
        .join(",");
    let order = if order.is_empty() {
        "rowid"
    } else {
        order.as_str()
    };
    query(db, &format!("SELECT * FROM {name} ORDER BY {order}"))
}

struct Snapshot {
    rows: BTreeMap<&'static str, Vec<Vec<Value>>>,
}

fn snapshot(fixture: &Fixture) -> Snapshot {
    let index = read_db(&fixture.index_path);
    let total = read_db(&fixture.store_path);
    let mut rows = BTreeMap::new();
    for name in [
        "agent_session_files",
        "source_sync_state",
        "agent_sessions",
        "usage_facts",
        "archived_sources",
    ] {
        rows.insert(name, table(&index, name));
    }
    for name in [
        "current_head",
        "projection_log",
        "raw_events",
        "projections",
        "applied_projections",
        "project_root_registry",
        "project_root_probe",
    ] {
        rows.insert(name, table(&total, name));
    }
    rows.insert(
        "watermarks",
        query(&total, "SELECT (SELECT coalesce(max(seq),0) FROM projection_log), (SELECT coalesce(max(offset),0) FROM raw_events)"),
    );
    Snapshot { rows }
}

impl Snapshot {
    fn digest(&self) -> String {
        hash(format!("{:?}", self.rows).as_bytes())
    }

    fn unchanged_from(&self, before: &Self) {
        for (key, rows) in &self.rows {
            assert_eq!(rows, &before.rows[key], "PERSISTENT_CHANGE {key}");
        }
    }
}

fn verify_projection(fixture: &Fixture, db: &Db, store: &TotalStore) {
    assert!(db.sources_with_debt().unwrap().is_empty());
    assert_eq!(
        db.count_files_owing_reprojection(i64::from(session_vault::PARSER_REVISION))
            .unwrap(),
        0
    );
    let idx = read_db(&fixture.index_path);
    let namespaces = query(
        &idx,
        "SELECT provider,location,project_root,input_tokens FROM usage_facts ORDER BY input_tokens",
    );
    let row = |provider: &str, location: &str, root: &str, count| {
        vec![
            Value::Text(provider.into()),
            Value::Text(location.into()),
            Value::Text(root.into()),
            Value::Integer(count),
        ]
    };
    assert_eq!(
        namespaces,
        vec![
            row("claude", "local", &format!("ssh:{SSH}:{LOOSE}"), 11),
            row("claude", "local", LOOSE, 13),
            row("codex", "wsl:Fixture", WSL_ROOT, 17),
            row("claude", "local", &format!("ssh:{SSH}:{WORK}"), 19),
        ]
    );
    let absent = query(&idx, "SELECT path FROM archived_sources");
    assert_eq!(
        absent,
        vec![vec![Value::Text(
            specs()[ARCHIVE].path.to_string_lossy().into_owned()
        )]]
    );
    let confirmed = query(&idx, "SELECT count(*) FROM source_sync_state WHERE desired_token IS NOT NULL AND desired_token=index_ack_token AND desired_token=store_ack_token");
    let count = query(&idx, "SELECT count(*) FROM source_sync_state");
    assert_eq!(confirmed, count);
    assert_eq!(count, vec![vec![Value::Integer(3)]]);
    assert!(store.is_backfilled().unwrap());
    let specs = specs();
    for (i, id, expected_cwd, expected_root, workspace, tokens) in [
        (
            ACTIVE,
            "ssh-active",
            LOOSE,
            format!("ssh:{SSH}:{LOOSE}"),
            format!("ssh:{SSH}"),
            11,
        ),
        (
            LOCAL,
            "local-control",
            LOOSE,
            LOOSE.to_owned(),
            "local".to_owned(),
            13,
        ),
        (
            WSL,
            "packed",
            WORK,
            WSL_ROOT.to_owned(),
            "wsl:Fixture".to_owned(),
            17,
        ),
        (
            ARCHIVE,
            "ssh-archive",
            WORK,
            format!("ssh:{SSH}:{WORK}"),
            format!("ssh:{SSH}"),
            19,
        ),
    ] {
        let src = &specs[i];
        let view = store
            .read_session(
                src.source_type,
                &src.source_location,
                src.path.to_str().unwrap(),
                id,
            )
            .unwrap();
        assert_eq!(view.skipped, 0);
        let usage: Vec<_> = view
            .events
            .iter()
            .filter_map(|ev| ev.usage.map(|usage| (ev, usage)))
            .collect();
        assert_eq!(usage.len(), 1, "missing or duplicate usage for {id}");
        let (ev, usage) = usage[0];
        assert_eq!(ev.cwd.as_deref(), Some(expected_cwd));
        assert_eq!(ev.project_root.as_deref(), Some(expected_root.as_str()));
        assert_eq!(ev.workspace_location.as_deref(), Some(workspace.as_str()));
        assert_eq!(usage.input, tokens);
    }
}

#[test]
fn full_rounds() {
    let fixture = Fixture::new();
    let (db, store) = fixture.databases();
    store.register_project_root(LOCAL_ROOT, RootSource::Scan);
    store.register_project_root(WSL_ROOT, RootSource::Scan);
    let clock = super::super::now_unix_secs() as i64;
    let (dir, seed) = fixture.manifest("before-absence", true, HashMap::new(), clock);
    let (seeded, seed_trace) = fixture.round(&db, &store, &dir, &seed);
    assert_eq!(seeded.scanned_files, 4);
    let (dir, warm) = fixture.manifest("prepare-checkpoint", false, HashMap::new(), clock);
    let (_, settle_trace) = fixture.round(&db, &store, &dir, &warm);
    assert!([seed_trace, settle_trace]
        .iter()
        .any(|t| t.adopted == [(LOOSE.to_owned(), "none".to_owned())]));
    let fixed_misses = store.probe_misses();
    assert_eq!(fixed_misses[LOOSE].0, "none");
    let (dir, manifest) = fixture.manifest("checkpoint-input", false, fixed_misses, clock);
    let (settled, _) = fixture.round(&db, &store, &dir, &manifest);
    assert_eq!(settled.scanned_files, 3);
    verify_projection(&fixture, &db, &store);
    drop(db);
    drop(store);
    let baseline = snapshot(&fixture);
    let bindings = Path::new(env!("CARGO_MANIFEST_DIR")).join("synthetic-bindings.json");
    let (manifest_raw, _) = checked_slot(&dir.join("manifest.json"));
    let (bind_raw, _) = checked_slot(&bindings);
    println!(
        "SYNTHETIC_CHECKPOINT state={} manifest={} sources={} bindings={} mounts={} clock={}",
        baseline.digest(),
        hash(&manifest_raw),
        digest(manifest.pairs.iter().map(|p| &p.source).collect::<Vec<_>>()),
        hash(&bind_raw),
        digest(&manifest.mounts),
        clock
    );
    let (db, store) = fixture.databases();
    let mut traces = Vec::new();
    for round in 1..=2 {
        std::thread::sleep(Duration::from_millis(1_100));
        assert_eq!(checked_slot(&dir.join("manifest.json")).0, manifest_raw);
        let (result, trace) = fixture.round(&db, &store, &dir, &manifest);
        assert_eq!(
            (
                result.scanned_files,
                result.changed_files,
                result.pruned_files,
                result.archived_files
            ),
            (3, 0, 0, 0)
        );
        verify_projection(&fixture, &db, &store);
        let after = snapshot(&fixture);
        after.unchanged_from(&baseline);
        assert!(
            trace.adopted.is_empty(),
            "fixed negative cache should cover stable candidates"
        );
        println!(
            "SYNTHETIC_ROUND round={round} initial={} adopted={} adopted_count={} state={}",
            trace.initial.as_ref().unwrap(),
            digest(&trace.adopted),
            trace.adopted.len(),
            after.digest()
        );
        traces.push(trace);
    }
    assert_eq!(traces[0], traces[1]);
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EndpointReceipts {
    unavailable: Receipt,
    absent: Receipt,
}

#[test]
fn ssh_endpoint_archive_guard() {
    endpoint_archive_guard(EndpointReceipts {
        unavailable: Receipt::Unknown,
        absent: Receipt::ConfirmedAbsent,
    });
    println!("SSH_ENDPOINT_ARCHIVE_PASS unavailable=0 recovered=0 confirmed_absent=1");
}

#[test]
fn ssh_transport_archive_guard() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("ssh-transport-receipts.json");
    let (bytes, _) = checked_slot(&path);
    endpoint_archive_guard(serde_json::from_slice(&bytes).unwrap());
    println!("SSH_TRANSPORT_ARCHIVE_PASS unavailable=0 recovered=0 confirmed_absent=1");
}

fn endpoint_archive_guard(receipts: EndpointReceipts) {
    const SECOND_ENDPOINT: &str = "aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee";
    let fixture = Fixture::new();
    let (db, store) = fixture.databases();
    store.register_project_root(LOCAL_ROOT, RootSource::Scan);
    store.register_project_root(WSL_ROOT, RootSource::Scan);
    let clock = super::super::now_unix_secs() as i64;
    let body = claude("ssh-second", LOOSE, 19);
    let second_path = format!("Q:/synthetic/.claude/projects/ssh-{SECOND_ENDPOINT}/active.jsonl");
    let configure = |manifest: &mut Manifest| {
        manifest.pairs[ARCHIVE].source.path = PathBuf::from(&second_path);
    };
    let (dir, seed) = fixture.configured_manifest(
        "endpoint-seed",
        Some(&body),
        HashMap::new(),
        clock,
        configure,
    );
    let (result, _) = fixture.round(&db, &store, &dir, &seed);
    assert_eq!(result.scanned_files, 4);
    let (dir, warm) = fixture.configured_manifest(
        "endpoint-warm",
        Some(&body),
        HashMap::new(),
        clock,
        configure,
    );
    fixture.round(&db, &store, &dir, &warm);
    let misses = store.probe_misses();
    assert_eq!(misses[LOOSE].0, "none");
    let baseline = snapshot(&fixture);
    assert!(baseline.rows["archived_sources"].is_empty());
    assert_eq!(baseline.rows["source_sync_state"].len(), 4);

    let verify_attribution = || {
        for (pair, id, workspace, root, count) in [
            (
                ACTIVE,
                "ssh-active",
                format!("ssh:{SSH}"),
                format!("ssh:{SSH}:{LOOSE}"),
                11,
            ),
            (LOCAL, "local-control", "local".into(), LOOSE.into(), 13),
            (
                ARCHIVE,
                "ssh-second",
                format!("ssh:{SECOND_ENDPOINT}"),
                format!("ssh:{SECOND_ENDPOINT}:{LOOSE}"),
                19,
            ),
        ] {
            let source = &seed.pairs[pair].source;
            let view = store
                .read_session(
                    source.source_type,
                    &source.source_location,
                    source.path.to_str().unwrap(),
                    id,
                )
                .unwrap();
            assert_eq!(view.skipped, 0);
            let usage: Vec<_> = view
                .events
                .iter()
                .filter_map(|ev| ev.usage.map(|usage| (ev, usage.input)))
                .collect();
            assert_eq!(usage.len(), 1);
            let (event, input) = usage[0];
            assert_eq!(event.source_location, SourceLocation::Local);
            assert_eq!(event.cwd.as_deref(), Some(LOOSE));
            assert_eq!(
                event.workspace_location.as_deref(),
                Some(workspace.as_str())
            );
            assert_eq!(event.project_root.as_deref(), Some(root.as_str()));
            assert_eq!(input, count);
        }
    };
    verify_attribution();

    let (dir, unavailable) = fixture.configured_manifest(
        "endpoint-unavailable",
        None,
        misses.clone(),
        clock,
        |manifest| {
            configure(manifest);
            let second = &mut manifest.pairs[ARCHIVE];
            second.plain = receipts.unavailable.clone();
            second.packed = receipts.unavailable;
        },
    );
    let (result, _) = fixture.round(&db, &store, &dir, &unavailable);
    assert_eq!(result.scanned_files, 3);
    assert_eq!(result.archived_files, 0);
    assert_eq!(result.pruned_files, 0);
    snapshot(&fixture).unchanged_from(&baseline);

    let (dir, recovered) = fixture.configured_manifest(
        "endpoint-recovered",
        Some(&body),
        misses.clone(),
        clock,
        configure,
    );
    let (result, _) = fixture.round(&db, &store, &dir, &recovered);
    assert_eq!(result.scanned_files, 4);
    snapshot(&fixture).unchanged_from(&baseline);

    let (dir, absent) = fixture.configured_manifest(
        "endpoint-confirmed-absent",
        None,
        misses,
        clock,
        |manifest| {
            configure(manifest);
            manifest.pairs[ARCHIVE].plain = receipts.absent;
        },
    );
    let (result, _) = fixture.round(&db, &store, &dir, &absent);
    assert_eq!(result.scanned_files, 3);
    assert_eq!(result.archived_files, 1);
    let idx = read_db(&fixture.index_path);
    assert_eq!(
        query(&idx, "SELECT path FROM archived_sources"),
        vec![vec![Value::Text(second_path)]]
    );
    let acked = query(&idx, "SELECT source_path FROM source_sync_state WHERE desired_token IS NOT NULL AND desired_token=index_ack_token AND desired_token=store_ack_token ORDER BY source_path");
    let mut expected =
        [ACTIVE, LOCAL, WSL].map(|pair| seed.pairs[pair].source.path.to_str().unwrap());
    expected.sort_unstable();
    assert_eq!(
        acked,
        expected.map(|path| vec![Value::Text(path.to_owned())])
    );
    let after = snapshot(&fixture);
    assert_eq!(after.rows["source_sync_state"].len(), 3);
    assert_eq!(after.rows["usage_facts"], baseline.rows["usage_facts"]);
    verify_attribution();
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct HostDiscovery {
    wsl_unreachable: Vec<String>,
    unc_unreachable: Vec<String>,
}

#[test]
fn host_exit_archive_guard() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("host-exit-discovery.json");
    let (bytes, _) = checked_slot(&path);
    let report: HostDiscovery = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(report.unc_unreachable, ["local"]);
    assert_eq!(report.wsl_unreachable.len(), 1);
    let distro = report.wsl_unreachable[0].strip_prefix("wsl:").unwrap();
    assert!(distro.starts_with("SvaultFixtureUnregistered-"));
    let archive_body = claude("ssh-archive", WORK, 19);
    for (label, location, keys) in [
        (
            "wsl",
            SourceLocation::Wsl(distro.to_owned()),
            report.wsl_unreachable.clone(),
        ),
        ("unc", SourceLocation::Local, report.unc_unreachable),
    ] {
        let fixture = Fixture::new();
        let (db, store) = fixture.databases();
        store.register_project_root(LOCAL_ROOT, RootSource::Scan);
        store.register_project_root(WSL_ROOT, RootSource::Scan);
        let clock = super::super::now_unix_secs() as i64;
        let configure = |manifest: &mut Manifest| {
            manifest.pairs[ARCHIVE].source.source_location = location.clone();
        };
        let (dir, manifest) = fixture.configured_manifest(
            "active",
            Some(&archive_body),
            HashMap::new(),
            clock,
            configure,
        );
        let (result, _) = fixture.round(&db, &store, &dir, &manifest);
        assert_eq!(result.scanned_files, 4);
        let (dir, manifest) = fixture.configured_manifest(
            "settled",
            Some(&archive_body),
            HashMap::new(),
            clock,
            configure,
        );
        fixture.round(&db, &store, &dir, &manifest);
        let misses = store.probe_misses();
        assert_eq!(misses[LOOSE].0, "none");
        let baseline = snapshot(&fixture);
        assert_eq!(baseline.rows["agent_session_files"].len(), 4);
        assert_eq!(baseline.rows["usage_facts"].len(), 4);
        assert_eq!(baseline.rows["source_sync_state"].len(), 4);
        assert!(baseline.rows["archived_sources"].is_empty());

        let (dir, manifest) =
            fixture.configured_manifest("unreachable", None, misses.clone(), clock, |m| {
                configure(m);
                m.unreachable_from_host = keys;
            });
        let (result, _) = fixture.round(&db, &store, &dir, &manifest);
        assert_eq!(result.archived_files, 0, "ARCHIVED_UNREACHABLE {label}");
        assert_eq!(result.pruned_files, 0);
        snapshot(&fixture).unchanged_from(&baseline);

        let (dir, manifest) =
            fixture.configured_manifest("confirmed-absent", None, misses, clock, configure);
        let (result, _) = fixture.round(&db, &store, &dir, &manifest);
        assert_eq!(result.archived_files, 1);
        let after = snapshot(&fixture);
        assert_eq!(after.rows["archived_sources"].len(), 1);
        assert_eq!(after.rows["source_sync_state"].len(), 3);
        assert_eq!(after.rows["usage_facts"], baseline.rows["usage_facts"]);
        println!("HOST_EXIT_ARCHIVE_PASS {label} unreachable=0 confirmed_absent=1");
    }
}
