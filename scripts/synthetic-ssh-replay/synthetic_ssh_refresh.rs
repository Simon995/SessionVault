//! Only copied into the pinned test archive by verify.py.
#[cfg(not(test))]
compile_error!("synthetic refresh archive can only be built as a test target");

use super::{discover_project_roots_with, Db, RoundDeadline};
use serde::{Deserialize, Serialize};
use session_vault::{
    attribution::{RootRegistry, RootSource},
    discovery::Probe,
    pathnorm::DriveMounts,
    scan::StatPrefetch,
    store::IdentitySweep,
    SourceRef, TotalStore,
};
use sha2::{Digest, Sha256};
use std::{
    cell::RefCell,
    collections::{BTreeMap, HashMap},
    fs,
    path::{Path, PathBuf},
    time::UNIX_EPOCH,
};

#[path = "synthetic_ssh_refresh_cases.rs"]
mod cases;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Outlet {
    Discovery,
    Prefetch,
    Body,
    Roots,
    Identity,
    Locations,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case", deny_unknown_fields)]
enum Receipt {
    Present {
        size: u64,
        mtime_ns: u64,
        sha256: String,
    },
    ConfirmedAbsent,
    Unknown,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Pair {
    source: SourceRef,
    plain: Receipt,
    packed: Receipt,
}

impl Pair {
    fn chosen(&self) -> Option<bool> {
        match (&self.plain, &self.packed) {
            (Receipt::Present { .. }, _) => Some(false),
            (Receipt::ConfirmedAbsent, Receipt::Present { .. }) => Some(true),
            _ => None,
        }
    }

    fn receipt(&self, packed: bool) -> &Receipt {
        if packed {
            &self.packed
        } else {
            &self.plain
        }
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    pairs: Vec<Pair>,
    mounts: DriveMounts,
    decision_secs: i64,
    misses: BTreeMap<String, (String, i64)>,
    root_answers: BTreeMap<String, RootAnswer>,
    identity_roots: Vec<String>,
    unreachable_from_host: Vec<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
enum RootAnswer {
    NoRoot,
}

#[derive(Default, Debug, PartialEq, Eq, Serialize)]
struct Trace {
    initial: Option<String>,
    adopted: Vec<(String, String)>,
}

struct Replay<'a> {
    frozen: &'a Path,
    outside: &'a Path,
    manifest: &'a Manifest,
    denied: Option<Outlet>,
    index: &'a Db,
    store: &'a TotalStore,
}

struct State {
    frozen: PathBuf,
    outside: PathBuf,
    manifest: Manifest,
    denied: Option<Outlet>,
    index_address: usize,
    store_address: usize,
    outlets: Vec<Outlet>,
    body_sources: Vec<usize>,
    trace: Trace,
}

thread_local! { static STATE: RefCell<Option<State>> = const { RefCell::new(None) }; }

fn with<T>(f: impl FnOnce(&mut State) -> T) -> T {
    STATE.with_borrow_mut(|s| f(s.as_mut().expect("uninitialized synthetic refresh")))
}

fn hash(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn digest(value: impl Serialize) -> String {
    hash(&serde_json::to_vec(&value).unwrap())
}

fn ordinary(path: &Path, directory: bool) -> fs::Metadata {
    use std::os::windows::fs::MetadataExt;
    let m = fs::symlink_metadata(path).expect("missing synthetic path");
    assert_eq!(m.file_attributes() & 0x400, 0, "linked synthetic path");
    assert!(if directory { m.is_dir() } else { m.is_file() });
    m
}

fn checked_slot(path: &Path) -> (Vec<u8>, u64) {
    for parent in path.ancestors().skip(1) {
        ordinary(parent, true);
    }
    let before = ordinary(path, false);
    let bytes = fs::read(path).unwrap();
    let after = ordinary(path, false);
    assert_eq!(before.len(), bytes.len() as u64);
    assert_eq!(before.len(), after.len());
    assert_eq!(before.modified().unwrap(), after.modified().unwrap());
    let nanos = before
        .modified()
        .unwrap()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    (bytes, u64::try_from(nanos).unwrap())
}

fn slot(frozen: &Path, index: usize, packed: bool) -> PathBuf {
    frozen.join(format!(
        "{index:02}.{}",
        if packed { "zst" } else { "jsonl" }
    ))
}

fn read_present(frozen: &Path, index: usize, packed: bool, receipt: &Receipt) -> (Vec<u8>, i64) {
    let Receipt::Present {
        size,
        mtime_ns,
        sha256,
    } = receipt
    else {
        panic!("non-present slot addressed");
    };
    let (bytes, observed_ns) = checked_slot(&slot(frozen, index, packed));
    assert_eq!(
        (bytes.len() as u64, observed_ns, hash(&bytes)),
        (*size, *mtime_ns, sha256.clone())
    );
    (bytes, i64::try_from(observed_ns / 1_000_000_000).unwrap())
}

fn source_key(source: &SourceRef) -> (&'static str, String, &Path) {
    (
        source.source_type.as_key(),
        source.source_location.as_key(),
        &source.path,
    )
}

// The candidate's host-facing calls are routed here in the archive. Each I/O
// request receives the sealed fixture capability. A rejected route is checked
// before listing a directory, looking up a source, or touching a payload.
fn outlet(state: &mut State, name: Outlet) -> &Path {
    let requested = if state.denied == Some(name) {
        &state.outside
    } else {
        &state.frozen
    };
    assert!(requested == &state.frozen, "REPLAY_OUTSIDE_{name:?}");
    state.outlets.push(name);
    requested
}

fn lookup<'a>(manifest: &'a Manifest, source: &SourceRef) -> (usize, &'a Pair) {
    manifest
        .pairs
        .iter()
        .enumerate()
        .find(|(_, p)| source_key(&p.source) == source_key(source))
        .expect("UNREGISTERED_REPLAY_SOURCE")
}

fn install(replay: Replay<'_>) {
    let manifest_path = replay.frozen.join("manifest.json");
    let (encoded, _) = checked_slot(&manifest_path);
    let manifest: Manifest = serde_json::from_slice(&encoded).unwrap();
    assert_eq!(digest(&manifest), digest(replay.manifest));
    assert!(!manifest.pairs.is_empty());
    let mut keys = std::collections::HashSet::new();
    for (index, pair) in manifest.pairs.iter().enumerate() {
        assert!(
            keys.insert(source_key(&pair.source)),
            "DUPLICATE_REPLAY_SOURCE"
        );
        assert_eq!(
            pair.source.source_mode,
            session_vault::SourceMode::AppendLog
        );
        for packed in [false, true] {
            if let Receipt::Present { .. } = pair.receipt(packed) {
                read_present(replay.frozen, index, packed, pair.receipt(packed));
            }
        }
    }
    STATE.with_borrow_mut(|state| {
        *state = Some(State {
            frozen: replay.frozen.into(),
            outside: replay.outside.into(),
            manifest,
            denied: replay.denied,
            index_address: std::ptr::from_ref(replay.index).addr(),
            store_address: std::ptr::from_ref(replay.store).addr(),
            outlets: Vec::new(),
            body_sources: Vec::new(),
            trace: Trace::default(),
        })
    });
    session_vault::scan::set_synthetic_ssh_reader(body);
}

pub(super) fn admit(db: &Db, store: Option<&TotalStore>) -> Result<(), String> {
    with(|state| {
        assert_eq!(
            state.index_address,
            std::ptr::from_ref(db).addr(),
            "WRONG_REPLAY_INDEX"
        );
        assert_eq!(
            Some(state.store_address),
            store.map(|s| std::ptr::from_ref(s).addr()),
            "WRONG_REPLAY_STORE"
        );
    });
    let bindings = Path::new(env!("CARGO_MANIFEST_DIR")).join("synthetic-bindings.json");
    assert_eq!(
        std::env::var_os("SVAULT_SESSION_BINDINGS").as_deref(),
        Some(bindings.as_os_str())
    );
    assert_eq!(checked_slot(&bindings).0, b"[]\n");
    Ok(())
}

pub(super) fn discover() -> (Vec<SourceRef>, Vec<String>) {
    with(|state| {
        outlet(state, Outlet::Discovery);
        let mut present = Vec::new();
        let mut unreachable = state.manifest.unreachable_from_host.clone();
        for pair in &state.manifest.pairs {
            match (&pair.plain, &pair.packed, pair.chosen()) {
                (_, _, Some(_)) => present.push(pair.source.clone()),
                (Receipt::ConfirmedAbsent, Receipt::ConfirmedAbsent, None) => (),
                (_, _, None) => unreachable.push(pair.source.source_location.as_key()),
            }
        }
        unreachable.sort();
        unreachable.dedup();
        (present, unreachable)
    })
}

pub(super) fn prefetch(discovered: &[SourceRef], whole: &[SourceRef]) -> StatPrefetch {
    with(|state| {
        outlet(state, Outlet::Prefetch);
        for source in discovered.iter().chain(whole) {
            let (_, pair) = lookup(&state.manifest, source);
            assert!(pair.chosen().is_some(), "PREFETCH_WITHOUT_CAPTURED_BODY");
        }
    });
    // ByteSource uses supplied frozen bytes for both local and WSL-shaped keys.
    StatPrefetch::default()
}

fn body(source: &SourceRef) -> (Vec<u8>, i64) {
    with(|state| {
        outlet(state, Outlet::Body);
        let (index, pair) = lookup(&state.manifest, source);
        let packed = pair.chosen().expect("BODY_WITHOUT_CAPTURED_FACT");
        let (raw, mtime) = read_present(&state.frozen, index, packed, pair.receipt(packed));
        state.body_sources.push(index);
        let bytes = if packed {
            session_vault::compressed::decode_all(raw.as_slice()).unwrap()
        } else {
            raw
        };
        (bytes, mtime)
    })
}

pub(super) fn stat(
    source: &SourceRef,
    path: &Path,
    deadline: RoundDeadline,
) -> Option<Option<(u64, i64)>> {
    if deadline.expired() {
        return None;
    }
    let packed = path != source.path;
    if packed {
        assert_eq!(
            path,
            session_vault::compressed::compressed_path(&source.path)
        );
    }
    with(|state| {
        outlet(state, Outlet::Prefetch);
        let (index, pair) = lookup(&state.manifest, source);
        match pair.receipt(packed) {
            receipt @ Receipt::Present { .. } => {
                let (data, mtime) = read_present(&state.frozen, index, packed, receipt);
                Some(Some((data.len() as u64, mtime)))
            }
            Receipt::ConfirmedAbsent => Some(None),
            Receipt::Unknown => None,
        }
    })
}

pub(super) fn decision_secs() -> i64 {
    with(|s| s.manifest.decision_secs)
}

pub(super) fn misses() -> HashMap<String, (String, i64)> {
    with(|s| s.manifest.misses.clone().into_iter().collect())
}

pub(super) fn roots(
    db: &Db,
    store: &TotalStore,
    force: bool,
    deadline: RoundDeadline,
) -> RootRegistry {
    let mounts = with(|s| {
        outlet(s, Outlet::Roots);
        s.manifest.mounts.clone()
    });
    let (_, status) = store.project_root_registry_reported(&mounts);
    status.unwrap();
    discover_project_roots_with(db, store, &mounts, force, deadline, |root| {
        with(|s| {
            match s
                .manifest
                .root_answers
                .get(root)
                .expect("UNREGISTERED_REPLAY_ROOT")
            {
                RootAnswer::NoRoot => Probe::None,
            }
        })
    })
}

pub(super) fn record_initial(roots: &RootRegistry, mounts: &DriveMounts) {
    let mut effective: Vec<_> = roots
        .roots()
        .map(|(path, source)| (path, source.as_str()))
        .collect();
    effective.sort_unstable();
    with(|s| {
        assert!(s
            .trace
            .initial
            .replace(digest((mounts, effective)))
            .is_none());
    });
}

pub(super) fn record_root(path: &str, probe: &Probe) {
    let label = match probe {
        Probe::None => "none",
        _ => panic!("unexpected verdict in synthetic catalogue"),
    };
    with(|s| s.trace.adopted.push((path.to_owned(), label.to_owned())));
}

pub(super) fn record_skip(path: &str, expired: bool, unreachable: bool) {
    with(|s| {
        s.trace
            .adopted
            .push((path.to_owned(), format!("skip:{expired}:{unreachable}")))
    });
}

pub(super) fn identity(store: &TotalStore) -> IdentitySweep {
    with(|state| {
        outlet(state, Outlet::Identity);
        let (registry, status) = store.project_root_registry_reported(&state.manifest.mounts);
        status.unwrap();
        let mut sweep = IdentitySweep::default();
        for (root, _) in registry.roots() {
            assert!(
                state.manifest.identity_roots.iter().any(|r| r == root),
                "UNREGISTERED_REPLAY_IDENTITY_ROOT"
            );
            sweep.registered += 1;
            if session_vault::pathnorm::split_ssh_path(root).is_some() {
                sweep.skipped_remote += 1;
            } else {
                sweep.no_remote += 1;
            }
        }
        sweep
    })
}

pub(super) fn locations() -> Vec<(String, String)> {
    with(|state| {
        outlet(state, Outlet::Locations);
        let mut locations: Vec<_> = state
            .manifest
            .pairs
            .iter()
            .map(|pair| {
                (
                    crate::svault_bridge::provider_key(pair.source.source_type).to_owned(),
                    pair.source.source_location.as_key(),
                )
            })
            .collect();
        locations.sort();
        locations.dedup();
        locations
    })
}
