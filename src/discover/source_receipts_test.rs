use super::*;
use crate::catalog::ProviderDescriptor;
use std::io;

fn denied(path: &Path) -> ProbeError {
    ProbeError::new(path, io::Error::from(io::ErrorKind::PermissionDenied))
}

fn entry(path: PathBuf, kind: Probed<FileKind>) -> std::result::Result<EntryFacts, ProbeError> {
    Ok(EntryFacts {
        file_name: path.file_name().unwrap().to_owned(),
        path,
        kind,
    })
}

fn discover_fixture(
    source_type: SourceType,
    root: &Path,
    by_source: bool,
    probe: impl Fn(&Path) -> Probed<FileKind>,
    read_entries: impl Fn(&Path) -> DirectoryEntries,
) -> DiscoveryOutcome {
    let desc: ProviderDescriptor = catalog::builtin_descriptors()
        .into_iter()
        .find(|desc| desc.source_type == source_type)
        .unwrap();
    let mut outcome = DiscoveryOutcome::default();
    discover_local_config_with(
        &mut outcome,
        SourceMode::AppendLog,
        &desc,
        root,
        by_source,
        &probe,
        &read_entries,
    );
    outcome
}

#[test]
fn identified_file_failure_leaves_other_local_sources_to_settle() {
    let root = Path::new("/fixture/.claude");
    let dir = root.join("projects");
    let withheld = dir.join("withheld.jsonl");
    let live = dir.join("live.jsonl");
    let gone = dir.join("gone.jsonl");
    let probe = |path: &Path| {
        if path == dir {
            Probed::Found(FileKind::Dir)
        } else if path == withheld {
            Probed::Found(FileKind::File)
        } else {
            Probed::Absent
        }
    };
    let read_entries = |path: &Path| {
        assert_eq!(path, dir);
        Probed::Found(vec![
            entry(withheld.clone(), Probed::Unknown(denied(&withheld))),
            entry(live.clone(), Probed::Found(FileKind::File)),
            entry(gone.clone(), Probed::Absent),
        ])
    };
    let by_source = discover_fixture(SourceType::ClaudeCode, root, true, probe, read_entries);
    assert!(by_source.unreachable.is_empty());
    assert_eq!(by_source.sources.len(), 1);
    assert_eq!(by_source.sources[0].path, live);
    assert_eq!(by_source.unknown_sources.len(), 1);
    assert_eq!(
        decode_discovery_source_key(&by_source.unknown_sources[0]).unwrap(),
        ["claude", "local", withheld.to_str().unwrap()]
    );

    let legacy = discover_fixture(SourceType::ClaudeCode, root, false, probe, read_entries);
    assert_eq!(legacy.sources, by_source.sources);
    assert_eq!(legacy.unreachable, [LOCAL_LOCATION]);
    assert!(legacy.unknown_sources.is_empty());
}

#[test]
fn an_unidentified_subtree_never_becomes_one_unknown_file() {
    let root = Path::new("/fixture/.claude");
    let dir = root.join("projects");
    let entry_path = dir.join("unreadable.jsonl");
    let probe = |path: &Path| {
        if path == dir {
            Probed::Found(FileKind::Dir)
        } else if path == entry_path {
            Probed::Unknown(denied(path))
        } else {
            Probed::Absent
        }
    };
    let outcomes = [
        Probed::Found(vec![entry(
            entry_path.clone(),
            Probed::Unknown(denied(&entry_path)),
        )]),
        Probed::Found(vec![Err(denied(&dir))]),
        Probed::Unknown(denied(&dir)),
    ];
    for observation in outcomes {
        let outcome = discover_fixture(SourceType::ClaudeCode, root, true, probe, |path| {
            assert_eq!(path, dir);
            observation.clone()
        });
        assert_eq!(outcome.unreachable, [LOCAL_LOCATION]);
        assert!(outcome.unknown_sources.is_empty());
        assert!(outcome.sources.is_empty());
    }
    let missing = discover_fixture(SourceType::ClaudeCode, root, true, probe, |_| {
        Probed::Absent
    });
    assert!(missing.unreachable.is_empty());
    assert!(missing.unknown_sources.is_empty());
}

#[test]
fn failures_of_physical_forms_use_the_same_logical_codex_key() {
    let root = Path::new("/fixture/.codex");
    let dir = root.join("sessions");
    let plain = dir.join("rollout.jsonl");
    let packed = crate::compressed::compressed_path(&plain);
    for (failed, visible) in [(&plain, &packed), (&packed, &plain)] {
        let outcome = discover_fixture(
            SourceType::Codex,
            root,
            true,
            |path| {
                if path == dir {
                    Probed::Found(FileKind::Dir)
                } else if path == failed {
                    Probed::Found(FileKind::File)
                } else {
                    Probed::Absent
                }
            },
            |path| {
                assert_eq!(path, dir);
                Probed::Found(vec![
                    entry(failed.clone(), Probed::Unknown(denied(failed))),
                    entry(visible.clone(), Probed::Found(FileKind::File)),
                ])
            },
        );
        assert!(outcome.unreachable.is_empty());
        assert_eq!(
            outcome.unknown_sources,
            [encode_discovery_source_key(
                "codex",
                "local",
                plain.to_str().unwrap()
            )]
        );
        assert!(outcome.sources.is_empty());
    }
}

#[test]
fn source_keys_preserve_the_index_columns_without_separator_ambiguity() {
    for (location, path) in [
        ("local", r"C:\a,b\p.jsonl"),
        ("wsl:Fixture", "/home/dev/a:\"b\n.jsonl"),
    ] {
        let key = encode_discovery_source_key("claude", location, path);
        assert_eq!(
            decode_discovery_source_key(&key).unwrap(),
            ["claude", location, path]
        );
    }
    assert!(decode_discovery_source_key(r#"["claude","local"]"#).is_err());
    assert!(decode_discovery_source_key(r#"["claude","local",null]"#).is_err());
    assert!(decode_discovery_source_key(r#"["claude","local","/p/a.jsonl","extra"]"#).is_err());
}
