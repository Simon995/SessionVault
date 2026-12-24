//! Anonymous, single-store range statistics. The query never selects or decrypts an event body.

use super::{
    data_key_aad, event_type_key, Connection, CryptoError, DataKeyGroup, IdentityVerdict,
    KeySource, StoreCipher, StoreError, StoreResult, TombstoneScope, TotalStore, CURRENT_ROWS,
};
use crate::attribution::registry_key;
use crate::pathnorm::{is_windows_drive_mount, is_windows_drive_path, DriveMounts};
use crate::rawevent::{EventType, SourceLocation, SourceType};
use crate::session_binding::{
    extract_subagent_parent_session_id, IngestAdmissionVerdict, SessionBindingRegistry,
};
use rusqlite::functions::FunctionFlags;
use rusqlite::params;
use rusqlite::OptionalExtension;
use serde::Serialize;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;

const DAY_MS: i128 = 86_400_000;

/// Explicit allowlist of (caller-supplied anonymous label, canonical project ID) pairs.
/// No unscoped query or unbounded interval can be constructed.
pub struct SessionRangeQuery {
    projects: Vec<(String, String)>,
    start_ms: i64,
    end_ms: i64,
    day_offset_minutes: i32,
}

impl SessionRangeQuery {
    pub fn new(
        projects: Vec<(String, String)>,
        start_ms: i64,
        end_ms: i64,
        day_offset_minutes: i32,
    ) -> Result<Self, &'static str> {
        if start_ms >= end_ms || projects.is_empty() {
            return Err("a non-empty project allowlist and start < end are required");
        }
        if !(-1439..=1439).contains(&day_offset_minutes) {
            return Err("invalid fixed day offset in minutes");
        }
        let mut labels = HashSet::new();
        let mut identities = HashSet::new();
        for (label, id) in &projects {
            if label.is_empty()
                || !label
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
                || id.is_empty()
                || id.trim() != id
                || !labels.insert(label)
                || !identities.insert(id)
            {
                return Err("project labels and canonical IDs must be non-empty and unique; labels use ASCII letters, digits, '_' or '-'");
            }
        }
        Ok(Self {
            projects,
            start_ms,
            end_ms,
            day_offset_minutes,
        })
    }

    fn contains(&self, ms: i64) -> bool {
        self.start_ms <= ms && ms < self.end_ms
    }

    fn day(&self, ms: i64) -> i64 {
        (i128::from(ms) + i128::from(self.day_offset_minutes) * 60_000).div_euclid(DAY_MS) as i64
    }
}

/// A successful report is never truncated. An unresolved/ambiguous scope is not a zero-hit answer.
#[derive(Debug, Serialize)]
pub struct SessionRangeReport {
    schema_version: u32,
    truncated: bool,
    drive_mounts_available: bool,
    day_offset_minutes: i32,
    projects: Vec<ProjectReport>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum Scope {
    Resolved,
    Unresolved,
    Ambiguous,
}

#[derive(Debug, Serialize)]
struct ProjectReport {
    project: String,
    scope: Scope,
    sources: BTreeMap<&'static str, BTreeMap<Unit, Counts>>,
}

/// What one transcript file holds. Claude writes each subagent to its own file under the parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
enum Unit {
    Session,
    Subagent,
}

/// Exactly one reason per candidate, in precedence order.
#[derive(Debug, Default, Serialize)]
struct Excluded {
    unknown_source: u64,
    mixed_project: u64,
    unresolved_project: u64,
    binding: u64,
    unknown_binding: u64,
}

/// Candidates with no in-window event for this project, only events without a time. They are not
/// evidence of activity in the window, so none of them is added to the counts beside this one.
#[derive(Debug, Default, Serialize)]
struct UntimedOnly {
    sessions: u64,
    excluded: Excluded,
}

#[derive(Debug, Default, Serialize)]
struct Counts {
    active_sessions: u64,
    window_events: u64,
    active_days: usize,
    fully_contained_sessions: u64,
    cross_boundary_sessions: u64,
    unknown_time_sessions: u64,
    missing_project_sessions: u64,
    excluded: Excluded,
    untimed_only: UntimedOnly,
    #[serde(skip)]
    days: BTreeSet<i64>,
}

/// What a stored `project_root` proves about its row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RowProject {
    Requested(usize),
    /// A registered root whose conclusive identity is some other project.
    Other,
    /// A path without a conclusive identity: unregistered, conflicting or unmapped.
    Unresolved,
    /// No path at all. This is absence of evidence, never evidence of another project.
    Missing,
}

impl RowProject {
    const OTHER: i64 = -1;
    const UNRESOLVED: i64 = -2;

    /// Encoding of the `range_project` SQL function; candidates are exactly the values `>= 0`.
    fn classify(root: Option<&str>, roots: &HashMap<String, Self>, mounts: &DriveMounts) -> Self {
        match root.filter(|p| !p.trim().is_empty()) {
            None => Self::Missing,
            Some(p) => roots
                .get(&registry_key(p, mounts))
                .copied()
                .unwrap_or(Self::Unresolved),
        }
    }

    fn to_sql(self) -> Option<i64> {
        match self {
            Self::Requested(i) => Some(i as i64),
            Self::Other => Some(Self::OTHER),
            Self::Unresolved => Some(Self::UNRESOLVED),
            Self::Missing => None,
        }
    }

    fn from_sql(value: Option<i64>) -> StoreResult<Self> {
        Ok(match value {
            None => Self::Missing,
            Some(Self::OTHER) => Self::Other,
            Some(Self::UNRESOLVED) => Self::Unresolved,
            Some(i) => {
                Self::Requested(usize::try_from(i).map_err(|_| rusqlite::Error::InvalidQuery)?)
            }
        })
    }
}

// Resolve only registered roots, including the shared path-equivalence rule. Unlike the ordinary
// roots listing (latest identity), historical/conflicting identities cannot grant range access.
fn resolve_projects(
    conn: &Connection,
    query: &SessionRangeQuery,
    mounts: &DriveMounts,
    erased_roots: &HashSet<String>,
) -> StoreResult<(HashMap<String, RowProject>, Vec<ProjectReport>)> {
    // Install the erasure predicate once, before any event-derived scope evidence is read.
    let mount_keys = mounts.clone();
    let erased = erased_roots.clone();
    conn.create_scalar_function(
        "range_root_erased",
        1,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC,
        move |ctx| {
            Ok(ctx
                .get::<Option<String>>(0)?
                .is_some_and(|p| erased.contains(&registry_key(&p, &mount_keys))))
        },
    )?;
    let allowed: HashMap<_, _> = query
        .projects
        .iter()
        .enumerate()
        .map(|(i, (_, id))| (id.as_str(), i))
        .collect();
    let registered: HashSet<String> = conn
        .prepare("SELECT root_path FROM project_root_registry")?
        .query_map([], |r| r.get::<_, String>(0))?
        .map(|row| row.map(|path| registry_key(&path, mounts)))
        .collect::<Result<_, _>>()?;
    let mut identities: HashMap<String, HashSet<String>> = HashMap::new();
    let mut identity_seen: HashMap<String, i64> = HashMap::new();
    let mut unmapped = registered
        .iter()
        .chain(erased_roots)
        .any(|p| is_windows_drive_mount(p));
    let mut stmt =
        conn.prepare("SELECT project_root, canonical_id, last_seen_ms FROM project_identity")?;
    for row in stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, i64>(2)?,
        ))
    })? {
        let (path, id, last_seen) = row?;
        let key = registry_key(&path, mounts);
        unmapped |= is_windows_drive_mount(&key);
        if registered.contains(&key) {
            identity_seen
                .entry(key.clone())
                .and_modify(|old| *old = (*old).max(last_seen))
                .or_insert(last_seen);
            identities.entry(key).or_default().insert(id);
        }
    }
    // A negative or uncertain observation as new as the last identity cannot authorize history
    // at a possibly reused path. A positively confirmed missing checkout is different.
    let mut negative = HashSet::new();
    let mut stmt = conn.prepare(
        "SELECT project_root, outcome, detail, last_probe_ms FROM project_identity_probe",
    )?;
    for row in stmt.query_map([], |r| {
        Ok((
            r.get::<_, String>(0)?,
            r.get::<_, String>(1)?,
            r.get::<_, Option<String>>(2)?,
            r.get::<_, i64>(3)?,
        ))
    })? {
        let (path, outcome, detail, at) = row?;
        let key = registry_key(&path, mounts);
        unmapped |= is_windows_drive_mount(&key);
        if identity_seen.get(&key).is_some_and(|seen| at >= *seen)
            && !matches!(
                IdentityVerdict::from_row(&outcome, detail),
                IdentityVerdict::Resolved | IdentityVerdict::CheckoutMissing
            )
        {
            negative.insert(key);
        }
    }
    // An unexplained mount spelling can also occur in stored rows without a registry entry.
    // Use the existing comparison key, never infer a drive from the spelling.
    if !unmapped {
        let mut stmt = conn.prepare(&format!(
            "SELECT DISTINCT r.project_root {CURRENT_ROWS} {VISIBLE} AND r.project_root IS NOT NULL"
        ))?;
        for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
            if is_windows_drive_mount(&registry_key(&row?, mounts)) {
                unmapped = true;
                break;
            }
        }
    }
    let mut projects: Vec<_> = query
        .projects
        .iter()
        .map(|(label, _)| ProjectReport {
            project: label.clone(),
            scope: Scope::Unresolved,
            sources: BTreeMap::new(),
        })
        .collect();
    let mut roots = HashMap::new();
    for (key, ids) in identities {
        if ids.len() == 1
            && !negative.contains(&key)
            && !is_windows_drive_mount(&key)
            && !(unmapped && is_windows_drive_path(&key))
        {
            let requested = ids.iter().next().and_then(|id| allowed.get(id.as_str()));
            if let Some(&i) = requested {
                roots.insert(key, RowProject::Requested(i));
                if !matches!(projects[i].scope, Scope::Ambiguous) {
                    projects[i].scope = Scope::Resolved;
                }
            } else {
                roots.insert(key, RowProject::Other);
            }
        } else {
            for id in ids {
                if let Some(&i) = allowed.get(id.as_str()) {
                    projects[i].scope = Scope::Ambiguous;
                }
            }
        }
    }
    // An ambiguous project reports no counts, but its proven roots still are another project.
    for root in roots.values_mut() {
        if matches!(root, RowProject::Requested(i) if !matches!(projects[*i].scope, Scope::Resolved))
        {
            *root = RowProject::Other;
        }
    }
    Ok((roots, projects))
}

// Both the anchor selection and the full visible session use the same erasure predicate. The
// root check uses logical aliases as well as literal tombstones; an erased row is never counted.
const VISIBLE: &str = r#"AND NOT EXISTS (
    SELECT 1 FROM tombstones t
     WHERE (t.scope = 'session' AND t.key = r.source_session_id)
        OR (t.scope = 'source_path' AND t.key = r.source_path)
        OR (t.scope = 'project_root' AND t.key = r.project_root)
) AND range_root_erased(r.project_root) = 0"#;

#[derive(Debug, PartialEq, Eq)]
struct SessionKey {
    source_type: String,
    location: String,
    path: String,
    session: String,
}

#[derive(Default)]
struct Facts {
    projects: BTreeSet<usize>,
    window_anchors: BTreeSet<usize>,
    untimed_anchors: BTreeSet<usize>,
    other_project: bool,
    unresolved_project: bool,
    missing_project: bool,
    unknown_time: bool,
    outside: bool,
    window_events: u64,
    days: BTreeSet<i64>,
}

impl Facts {
    fn observe(&mut self, project: RowProject, time: Option<i64>, query: &SessionRangeQuery) {
        let in_window = time.map(|ms| query.contains(ms));
        match project {
            RowProject::Requested(i) => {
                self.projects.insert(i);
                match in_window {
                    Some(true) => drop(self.window_anchors.insert(i)),
                    None => drop(self.untimed_anchors.insert(i)),
                    Some(false) => {}
                }
            }
            RowProject::Other => self.other_project = true,
            RowProject::Unresolved => self.unresolved_project = true,
            RowProject::Missing => {
                // Not attributable, so never counted as project activity. A known time outside the
                // window still proves that the session itself extends beyond it.
                self.missing_project = true;
                self.outside |= in_window == Some(false);
                return;
            }
        }
        match (time, in_window) {
            (Some(ms), Some(true)) => {
                self.window_events += 1;
                self.days.insert(query.day(ms));
            }
            (Some(_), _) => self.outside = true,
            (None, _) => self.unknown_time = true,
        }
    }

    fn exclude(
        &self,
        key: &SessionKey,
        source: Option<SourceType>,
        bindings: &SessionBindingRegistry,
        antigravity: &SessionBindingRegistry,
        into: &mut Excluded,
    ) -> bool {
        let (Some(source), Some(location)) = (source, SourceLocation::from_key(&key.location))
        else {
            into.unknown_source += 1;
            return true;
        };
        if self.other_project || self.projects.len() != 1 {
            into.mixed_project += 1;
            return true;
        }
        if self.unresolved_project {
            into.unresolved_project += 1;
            return true;
        }
        let rules = if source == SourceType::AntigravityCli {
            antigravity
        } else {
            bindings
        };
        match rules.evaluate_range_read(source, &location, &key.path, &key.session) {
            IngestAdmissionVerdict::UnknownHold { .. } => into.unknown_binding += 1,
            IngestAdmissionVerdict::TemporaryExcluded { .. }
            | IngestAdmissionVerdict::PersistentAllowed {
                read_memory: Some(false),
                ..
            } => into.binding += 1,
            IngestAdmissionVerdict::PersistentAllowed { .. } => return false,
        }
        true
    }

    fn accumulate(
        self,
        key: &SessionKey,
        bindings: &SessionBindingRegistry,
        antigravity: &SessionBindingRegistry,
        projects: &mut [ProjectReport],
    ) {
        // Never emit arbitrary stored source labels or location strings.
        let source = serde_json::from_value::<SourceType>(serde_json::Value::String(
            key.source_type.clone(),
        ))
        .ok();
        let label = source.map_or("unknown", SourceType::as_key);
        let unit = if extract_subagent_parent_session_id(&key.path).is_some() {
            Unit::Subagent
        } else {
            Unit::Session
        };
        // A candidate anchored to two requested projects is excluded under each anchor; exclusions
        // are deliberately not additive across projects. Non-anchored sessions never contribute.
        for &i in self.window_anchors.union(&self.untimed_anchors) {
            let counts = projects[i]
                .sources
                .entry(label)
                .or_default()
                .entry(unit)
                .or_default();
            if !self.window_anchors.contains(&i) {
                let untimed = &mut counts.untimed_only;
                if !self.exclude(key, source, bindings, antigravity, &mut untimed.excluded) {
                    untimed.sessions += 1;
                }
                continue;
            }
            if self.exclude(key, source, bindings, antigravity, &mut counts.excluded) {
                continue;
            }
            counts.active_sessions += 1;
            counts.window_events += self.window_events;
            counts.days.extend(&self.days);
            counts.unknown_time_sessions += u64::from(self.unknown_time);
            counts.missing_project_sessions += u64::from(self.missing_project);
            if self.outside {
                counts.cross_boundary_sessions += 1;
            } else if !self.unknown_time {
                counts.fully_contained_sessions += 1;
            }
        }
    }
}

// Authenticate an existing wrapped data key using the same AAD as the ordinary reader. An
// empty store has no data key to authenticate; a populated store without one is not readable.
fn validate_metadata_access(conn: &Connection, cipher: &StoreCipher) -> StoreResult<()> {
    let sample = conn
        .query_row(
            "SELECT key_id, wrapped_key, source_type, source_location, source_path, project_root \
         FROM data_keys ORDER BY key_id LIMIT 1",
            [],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    DataKeyGroup {
                        source_type: r.get(2)?,
                        source_location: r.get(3)?,
                        source_path: r.get(4)?,
                        project_root: r.get(5)?,
                    },
                ))
            },
        )
        .optional()?;
    if let Some((id, wrapped, group)) = sample {
        cipher.unwrap_key(&wrapped, &data_key_aad(&id, &group))?;
    } else if conn
        .prepare("SELECT 1 FROM raw_events LIMIT 1")?
        .exists([])?
    {
        return Err(rusqlite::Error::InvalidQuery.into());
    }
    Ok(())
}

fn erased_root_keys(conn: &Connection, mounts: &DriveMounts) -> StoreResult<HashSet<String>> {
    let mut roots = HashSet::new();
    let mut stmt = conn.prepare("SELECT scope, key FROM tombstones")?;
    for row in stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))? {
        let (scope, key) = row?;
        match TombstoneScope::from_key(&scope) {
            Some(TombstoneScope::ProjectRoot) => {
                roots.insert(registry_key(&key, mounts));
            }
            Some(TombstoneScope::Session | TombstoneScope::SourcePath) => {}
            None => return Err(rusqlite::Error::InvalidQuery.into()),
        }
    }
    Ok(roots)
}

// data_version is connection-local. Sample on the same connection before and after releasing
// the read snapshot; any other connection's commit (including erasures) invalidates the report.
fn data_version(conn: &Connection) -> StoreResult<i64> {
    Ok(conn.pragma_query_value(None, "data_version", |r| r.get(0))?)
}

fn verify_data_version(conn: &Connection, original: i64) -> StoreResult<()> {
    if data_version(conn)? != original {
        return Err(StoreError::BindingUncertain(
            "store changed during range query".into(),
        ));
    }
    Ok(())
}

/// Open the existing store under the ordinary key and read-only schema gates, without decoding
/// a sample event. Resolve and aggregate within one SQLite read snapshot. No writes or
/// per-session records are returned.
pub fn session_range_report(
    path: &Path,
    query: &SessionRangeQuery,
    mounts: &DriveMounts,
) -> StoreResult<SessionRangeReport> {
    let key = KeySource::from_env()
        .load()?
        .ok_or(CryptoError::MissingKey)?;
    let mut conn = TotalStore::read_only_connection(path)?;
    let version = data_version(&conn)?;
    let tx = conn.transaction()?;
    validate_metadata_access(&tx, &StoreCipher::new(key))?;
    let erased_roots = erased_root_keys(&tx, mounts)?;
    let (roots, mut projects) = resolve_projects(&tx, query, mounts, &erased_roots)?;
    let bindings = TotalStore::session_bindings_from_conn(&tx, Some(path));
    let antigravity = bindings.for_antigravity_scan();
    if bindings.fault().is_some() || antigravity.fault().is_some() {
        return Err(StoreError::BindingUncertain(
            "range binding registry unavailable".into(),
        ));
    }
    let mount_keys = mounts.clone();
    let flags = FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_DETERMINISTIC;
    tx.create_scalar_function("range_project", 1, flags, move |ctx| {
        let root = ctx.get::<Option<String>>(0)?;
        Ok(RowProject::classify(root.as_deref(), &roots, &mount_keys).to_sql())
    })?;

    // Select only identities anchored by an allowed root and an in-window/time-unknown row. Then
    // inspect their entire current visible session for classification; a LIMIT is never applied.
    // Configuration snapshots are files with a project root, not sessions, and never take part.
    let snapshot = event_type_key(EventType::ConfigSnapshot);
    let sql = format!(
        r#"WITH candidates AS MATERIALIZED (
        SELECT DISTINCT r.source_type, r.source_location, r.source_path, r.source_session_id
        {CURRENT_ROWS} {VISIBLE}
        AND r.event_type <> '{snapshot}'
        AND ((r.occurred_at_unix_ms >= ?1 AND r.occurred_at_unix_ms < ?2)
             OR typeof(r.occurred_at_unix_ms) <> 'integer')
        AND range_project(r.project_root) >= 0
    )
    SELECT r.source_type, r.source_location, r.source_path, r.source_session_id,
           range_project(r.project_root), r.occurred_at_unix_ms
    {CURRENT_ROWS} {VISIBLE}
    AND r.event_type <> '{snapshot}'
    AND (r.source_type, r.source_location, r.source_path, r.source_session_id) IN
        (SELECT * FROM candidates)
    ORDER BY r.source_type, r.source_location, r.source_path, r.source_session_id"#
    );
    {
        let mut stmt = tx.prepare(&sql)?;
        let mut rows = stmt.query(params![query.start_ms, query.end_ms])?;
        let mut current: Option<(SessionKey, Facts)> = None;
        while let Some(row) = rows.next()? {
            let key = SessionKey {
                source_type: row.get(0)?,
                location: row.get(1)?,
                path: row.get(2)?,
                session: row.get(3)?,
            };
            if current
                .as_ref()
                .is_some_and(|(previous, _)| *previous != key)
            {
                let (previous, facts) = current.take().unwrap();
                facts.accumulate(&previous, &bindings, &antigravity, &mut projects);
            }
            let (_, facts) = current.get_or_insert_with(|| (key, Facts::default()));
            let project = RowProject::from_sql(row.get(4)?)?;
            facts.observe(project, row.get(5)?, query);
        }
        if let Some((key, facts)) = current {
            facts.accumulate(&key, &bindings, &antigravity, &mut projects);
        }
    }
    // Release the old snapshot before checking current store_meta and sidecar policy. A comparison
    // inside the original transaction would never observe another writer's committed revocation.
    tx.commit()?;
    let final_bindings = TotalStore::session_bindings_from_conn(&conn, Some(path));
    if bindings.fingerprint()? != final_bindings.fingerprint()?
        || antigravity.fingerprint()? != final_bindings.for_antigravity_scan().fingerprint()?
    {
        return Err(StoreError::BindingUncertain(
            "range binding registry changed during query".into(),
        ));
    }
    verify_data_version(&conn, version)?;
    for project in &mut projects {
        for counts in project.sources.values_mut().flat_map(BTreeMap::values_mut) {
            counts.active_days = counts.days.len();
            counts.days.clear();
        }
    }
    Ok(SessionRangeReport {
        schema_version: 2,
        truncated: false,
        drive_mounts_available: !mounts.is_empty(),
        day_offset_minutes: query.day_offset_minutes,
        projects,
    })
}

#[cfg(test)]
#[allow(clippy::disallowed_methods)] // Only creates uniquely owned synthetic fixture directories.
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn range_invalidates_a_snapshot_after_another_connection_commits() {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        crate::probe::create_dir_all(&target).unwrap();
        let dir = loop {
            let dir = target.join(format!(
                "range-wal-{}-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            match std::fs::create_dir(&dir) {
                Ok(()) => break dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(e) => panic!("create fixture: {e}"),
            }
        };
        let path = dir.join("versions.db");
        let writer = Connection::open(&path).unwrap();
        writer.execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE policy (allow INTEGER); INSERT INTO policy VALUES (1);").unwrap();
        let mut reader =
            Connection::open_with_flags(&path, super::super::OpenFlags::SQLITE_OPEN_READ_ONLY)
                .unwrap();
        let version = data_version(&reader).unwrap();
        verify_data_version(&reader, version).unwrap();
        let tx = reader.transaction().unwrap();
        let allowed = |conn: &Connection| {
            conn.query_row("SELECT allow FROM policy", [], |r| r.get::<_, bool>(0))
                .unwrap()
        };
        assert!(allowed(&tx));
        writer.execute("UPDATE policy SET allow=0", []).unwrap();
        assert!(
            allowed(&tx),
            "a WAL snapshot does not see the committed revocation"
        );
        tx.commit().unwrap();
        assert!(!allowed(&reader));
        assert!(matches!(
            verify_data_version(&reader, version),
            Err(StoreError::BindingUncertain(_))
        ));
        verify_data_version(&reader, data_version(&reader).unwrap()).unwrap();
    }

    #[test]
    fn range_uses_only_proven_mounts_for_alias_conflicts_and_erasure() {
        let store = TotalStore::open_in_memory().unwrap();
        let conn = store.conn.lock().unwrap();
        conn.execute_batch("INSERT INTO project_root_registry VALUES ('c:/demo','C:/demo','git',0,1); INSERT INTO project_identity VALUES ('C:/demo','git:example.com/a',0,1);").unwrap();
        let query = SessionRangeQuery::new(vec![("P".into(), "git:example.com/a".into())], 0, 1, 0)
            .unwrap();
        let mounts = vec![("/mnt/c".into(), "C:".into())];
        let erase = |mounts: &DriveMounts| -> HashSet<String> {
            [registry_key("/mnt/c/demo", mounts)].into_iter().collect()
        };
        let (keys, projects) =
            resolve_projects(&conn, &query, &Vec::new(), &erase(&Vec::new())).unwrap();
        assert!(keys.is_empty() && matches!(projects[0].scope, Scope::Ambiguous));
        let (keys, projects) = resolve_projects(&conn, &query, &mounts, &erase(&mounts)).unwrap();
        assert!(matches!(projects[0].scope, Scope::Resolved));
        assert_eq!(keys.get("c:/demo"), Some(&RowProject::Requested(0)));
        assert!(
            erase(&mounts).contains("c:/demo"),
            "the proven alias filters the same root"
        );
        conn.execute_batch("INSERT INTO project_root_registry VALUES ('/mnt/c/demo','/mnt/c/demo','git',0,1); INSERT INTO project_identity VALUES ('/mnt/c/demo','git:example.com/b',0,1);").unwrap();
        let (keys, projects) = resolve_projects(&conn, &query, &mounts, &HashSet::new()).unwrap();
        assert!(keys.is_empty() && matches!(projects[0].scope, Scope::Ambiguous));
    }
}
