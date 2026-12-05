//! Opt-in Windows test. All filesystem requests are scoped to explicit fixtures.
#![allow(clippy::disallowed_methods)] // Check fixture containment and read its marker, not production data.
use super::{
    discover_local_config, discover_wsl_locations, home_rel_base, DiscoveryOutcome, SourceRef,
};
use crate::attribution::RootSource;
use crate::deadline::Deadline;
use crate::discovery::{probe_path, Probe};
use crate::identity::{canonical_repo_id_with, find_git_root_with, GitRoot};
use crate::probe::{FileKind, ProbeBackend, Probed, WslUncBackend};
use crate::{catalog, wsl, SourceLocation, SourceMode, SourceType, TotalStore};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const CLAUDE: &str = ".claude/projects/fixture/active.jsonl";
const CODEX: &str = ".codex/sessions/2026/01/01/rollout-fixture.jsonl";
const ID: &str = "git:example.invalid/fixture/host-exit";

fn deadline() -> Deadline {
    Deadline::at(Instant::now() + Duration::from_secs(20))
}

fn local_discovery(home: &Path) -> (Vec<SourceRef>, Vec<String>) {
    let mut outcome = DiscoveryOutcome::default();
    for desc in catalog::builtin_descriptors() {
        if let Some(base) = home_rel_base(desc.source_type) {
            discover_local_config(
                &mut outcome,
                SourceMode::AppendLog,
                &desc,
                &home.join(base),
                None,
            );
        }
    }
    (outcome.sources, outcome.unreachable)
}

fn bridge_discovery(distro: &str, home: &str, empty: bool) -> (Vec<SourceRef>, Vec<String>) {
    let mut sources = Vec::new();
    let mut unreachable = Vec::new();
    discover_wsl_locations(
        &mut sources,
        &mut unreachable,
        SourceMode::AppendLog,
        &[distro.to_owned()],
        |distro, queries| {
            if empty {
                let queries: Vec<_> = queries
                    .iter()
                    .map(|(subdir, suffix)| (format!("no-transcripts/{subdir}"), suffix.clone()))
                    .collect();
                wsl::list_fixture_files_many(distro, home, &queries, deadline())
            } else {
                wsl::list_fixture_files_many(distro, home, queries, deadline())
            }
        },
    );
    (sources, unreachable)
}

fn assert_sources(sources: &[SourceRef], home: &Path, location: SourceLocation) {
    assert_eq!(sources.len(), 2);
    for (kind, rel) in [(SourceType::ClaudeCode, CLAUDE), (SourceType::Codex, CODEX)] {
        assert!(sources.iter().any(|source| {
            source.source_type == kind
                && source.source_location == location
                && source.source_mode == SourceMode::AppendLog
                && source.path == home.join(rel)
        }));
    }
}

fn unc_prefix(distro: &str) -> String {
    format!(r"\\wsl.localhost\{distro}")
}

fn unc_home(prefix: &str, home: &str) -> PathBuf {
    Path::new(prefix).join(home.trim_start_matches('/').replace('/', "\\"))
}

#[test]
#[ignore = "requires explicit synthetic WSL and Windows fixtures"]
fn real_wsl_unc_and_identity_exits() {
    assert_eq!(std::env::var("SVAULT_WSL_IT").as_deref(), Ok("1"));
    let distro = std::env::var("SVAULT_HOST_EXIT_DISTRO").unwrap();
    let home = std::env::var("SVAULT_HOST_EXIT_WSL").unwrap();
    let windows = PathBuf::from(std::env::var_os("SVAULT_HOST_EXIT_WINDOWS").unwrap());
    let suffix = home.strip_prefix("/tmp/svault-host-exit-").unwrap();
    assert!(
        !suffix.is_empty()
            && suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    );
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
    let windows = windows.canonicalize().unwrap();
    assert_eq!(
        windows.parent(),
        Some(target.canonicalize().unwrap().as_path())
    );
    assert!(windows
        .file_name()
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("svault-host-exit-"));
    assert_eq!(
        std::fs::read(windows.join("fixture-ready")).unwrap(),
        b"svault-host-exit-fixture-v1\n"
    );
    let distros = wsl::list_distros(deadline()).unwrap();
    assert!(distros.contains(&distro) && wsl::is_user_distro(&distro));
    let unavailable = format!("SvaultFixtureUnregistered-{suffix}");
    assert!(!distros
        .iter()
        .any(|item| item.eq_ignore_ascii_case(&unavailable)));

    let prefix = unc_prefix(&distro);
    let unc = unc_home(&prefix, &home);
    let backend = WslUncBackend::new(&distro, &prefix);
    let spawns = wsl::spawn_count();
    assert_eq!(
        backend.probe(&unc, deadline()),
        Probed::Found(FileKind::Dir)
    );
    for (root, expected_label) in [(&windows, "windows"), (&unc, "unc")] {
        let (sources, unreachable) = local_discovery(root);
        assert_sources(&sources, root, SourceLocation::Local);
        assert!(unreachable.is_empty(), "{expected_label}");
    }
    let unc_git = unc.join("project");
    assert_eq!(
        find_git_root_with(&unc_git.join("nested"), &backend, deadline()),
        GitRoot::Found(unc_git.clone())
    );
    assert_eq!(
        canonical_repo_id_with(&unc_git, &backend, deadline()).unwrap(),
        ID
    );
    assert_eq!(
        backend.probe(&unc.join("no-transcripts"), deadline()),
        Probed::Absent
    );
    assert_eq!(
        wsl::spawn_count(),
        spawns,
        "ordinary UNC must not use the WSL process bridge"
    );

    let (sources, unreachable) = bridge_discovery(&distro, &home, false);
    assert_sources(
        &sources,
        Path::new(&home),
        SourceLocation::Wsl(distro.clone()),
    );
    assert!(unreachable.is_empty());
    for rel in [CLAUDE.to_owned(), format!("{CODEX}.zst")] {
        let (size, _) = wsl::stat(&distro, &format!("{home}/{rel}"), deadline())
            .unwrap()
            .unwrap();
        assert!(size > 0);
        assert_eq!(
            backend.probe(&unc.join(rel), deadline()),
            Probed::Found(FileKind::File)
        );
    }
    assert_eq!(
        wsl::stat(&distro, &format!("{home}/{CODEX}"), deadline()),
        Ok(None)
    );
    assert_eq!(backend.probe(&unc.join(CODEX), deadline()), Probed::Absent);

    let wsl_git = format!("wsl:{distro}:{home}/project");
    let mounts = Vec::new();
    assert!(
        matches!(probe_path(&format!("{wsl_git}/nested"), None, &mounts, deadline()), Probe::Found {root, source: RootSource::Git} if root == wsl_git)
    );
    assert!(
        matches!(probe_path(unc_git.join("nested").to_str().unwrap(), None, &mounts, deadline()), Probe::Found {root, source: RootSource::Git} if root == wsl_git)
    );
    let store = TotalStore::open_in_memory().unwrap();
    let local_git = windows.join("project");
    let local_git = local_git
        .to_str()
        .unwrap()
        .strip_prefix(r"\\?\")
        .unwrap_or(local_git.to_str().unwrap());
    for root in [&wsl_git, local_git] {
        store.register_project_root(root, RootSource::Git);
    }
    let sweep = store.sweep_registered_root_identities(None, &mounts, deadline());
    assert_eq!(
        (sweep.registered, sweep.recorded, sweep.unresolved),
        (2, 2, 0)
    );
    for root in [&wsl_git, local_git] {
        assert_eq!(store.project_identity(root).as_deref(), Some(ID));
    }

    let missing_prefix = unc_prefix(&unavailable);
    let unc_unavailable = unc_home(&missing_prefix, &home);
    let unavailable_backend = WslUncBackend::new(&unavailable, &missing_prefix);
    assert!(matches!(
        unavailable_backend.probe(&unc_unavailable.join(CLAUDE), deadline()),
        Probed::Unknown(_)
    ));
    assert!(wsl::stat(&unavailable, &format!("{home}/{CLAUDE}"), deadline()).is_err());
    assert!(matches!(
        probe_path(
            &format!("wsl:{unavailable}:{home}/project/nested"),
            None,
            &mounts,
            deadline()
        ),
        Probe::Failed { .. }
    ));
    let (unknown_wsl, wsl_keys) = bridge_discovery(&unavailable, &home, false);
    let (unknown_unc, unc_keys) = local_discovery(&unc_unavailable);
    assert!(unknown_wsl.is_empty() && unknown_unc.is_empty());
    assert_eq!(wsl_keys, [format!("wsl:{unavailable}")]);
    assert_eq!(unc_keys, ["local"]);
    for (sources, unreachable) in [
        bridge_discovery(&distro, &home, true),
        local_discovery(&unc.join("no-transcripts")),
    ] {
        assert!(sources.is_empty() && unreachable.is_empty());
    }
    println!(
        "HOST_EXIT_DISCOVERY {}",
        serde_json::json!({"wsl_unreachable": wsl_keys, "unc_unreachable": unc_keys})
    );
    println!("HOST_EXIT_PASS windows=2 unc=2 wsl=2 identity_written=2 absent_controls=2 unreachable_controls=2");
}
