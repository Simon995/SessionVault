"""Build and test a pinned QuotaBar refresh with synthetic inputs on Windows.

Only Git objects are read from the consumer checkout. The archive, compiler
output, payloads and databases stay below this repository's target directory.
"""

import argparse
import hashlib
import json
import os
import re
import stat
import subprocess
import tarfile
import tempfile
from pathlib import Path

from compression import zstd

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
WORK = ROOT / "target" / "synthetic-ssh-refresh"
CANDIDATE = "75005f61df64dada505fceb60b10652c433ee3f4"
DEPENDENCY = "934c40aa0e551d253a626ee6c92390a4a326db65"
TEST_FILTER = "session_index::synthetic_ssh_refresh::"


def git(repo, *args):
    return subprocess.check_output(["git", "-C", str(repo), *args])


def archive(repo, revision, destination):
    destination.mkdir(exist_ok=False)
    with subprocess.Popen(
        ["git", "-C", str(repo), "archive", revision], stdout=subprocess.PIPE
    ) as proc:
        with tarfile.open(fileobj=proc.stdout, mode="r|") as files:
            files.extractall(destination, filter="data")
        assert proc.wait() == 0


def check_ordinary(path, directory):
    m = path.lstat()
    test = stat.S_ISDIR if directory else stat.S_ISREG
    assert (
        test(m.st_mode) and not m.st_file_attributes & stat.FILE_ATTRIBUTE_REPARSE_POINT
    )
    assert directory or m.st_nlink == 1


def write_owned(path, data):
    assert path.is_relative_to(WORK)
    for parent in path.parents:
        check_ordinary(parent, True)
    if path.exists():
        check_ordinary(path, False)
        if path.read_bytes() == data:
            return
    path.write_bytes(data)


def once(text, before, after):
    assert before != after and text.count(before) == 1, before[:120]
    return text.replace(before, after)


def splice(text, first, following, replacement):
    assert text.count(first) == text.count(following) == 1, first
    start = text.index(first)
    end = text.index(following, start)
    return text[:start] + replacement + text[end:]


def patch_index(text):
    prefix = "synthetic_ssh_refresh::"
    text = once(
        text,
        "pub fn refresh_index(\n",
        '#[path = "synthetic_ssh_refresh.rs"]\nmod synthetic_ssh_refresh;\n\npub fn refresh_index(\n',
    )
    text = once(
        text,
        "    let _guard = INDEX_WRITE_GUARD.lock()",
        f"    {prefix}admit(db, store)?;\n    let _guard = INDEX_WRITE_GUARD.lock()",
    )
    text = splice(
        text,
        "    #[cfg(test)]\n    let sources = session_vault::discover_transcripts_local()",
        "    let mut unreachable_locations = unreachable_locations;",
        f"    let (sources, unreachable_locations) = {prefix}discover();\n",
    )
    text = once(
        text,
        "std::sync::Arc::new(discover_project_roots(db, store, force, deadline))",
        f"std::sync::Arc::new({prefix}roots(db, store, force, deadline))",
    )
    text = once(
        text,
        "session_vault::scan::StatPrefetch::for_sources(&sources, deadline)\n        .reading_whole(&read_plan.whole, deadline)",
        f"{prefix}prefetch(&sources, &read_plan.whole)",
    )
    text = splice(
        text,
        "    for (provider, locations) in locations_by_provider(cfg) {",
        "    // 🔴 把没问成的位置",
        f"    for location in {prefix}locations() {{\n        kept.entry(location).or_default();\n    }}\n",
    )
    text = splice(
        text,
        "    let facts = host_facts(false, deadline);\n    let (id_distro, id_mounts)",
        "    if let Some(why) = &sweep.unreadable",
        f"    let after_host = std::time::Instant::now();\n    let identity_spawns_before = session_vault::wsl::spawn_count();\n    let sweep = {prefix}identity(store);\n",
    )
    stat = re.search(
        r"    use session_vault::probe::\{LocalBackend, Probed\};\n\n    let stat = \|path: &std::path::Path\| match &source.source_location \{.*?\n    \};",
        text,
        re.DOTALL,
    )
    assert (
        stat
        and "LocalBackend::unanchored().stat" in stat[0]
        and "session_vault::wsl::stat" in stat[0]
    )
    text = once(
        text,
        stat[0],
        f"    let stat = |path: &std::path::Path| {prefix}stat(source, path, deadline);",
    )
    text = once(
        text,
        "    let known = registry.len();",
        f"    {prefix}record_initial(&registry, mounts);\n    let known = registry.len();",
    )
    text = once(
        text,
        "        store.probe_misses()\n    };\n    let now_ms = now_unix_secs() as i64 * 1000;",
        f"        {prefix}misses()\n    }};\n    let now_ms = {prefix}decision_secs() * 1000;",
    )
    text = once(
        text,
        "        match probe(path) {",
        f"        let verdict = probe(path);\n        {prefix}record_root(path, &verdict);\n        match verdict {{",
    )
    text = once(
        text,
        "\n        if over_deadline || vm_tripped {",
        f"\n        if over_deadline || vm_tripped {{\n            {prefix}record_skip(path, over_deadline, vm_tripped);",
    )
    text = once(
        text,
        "        Some(&bindings_fingerprint),\n        now_unix_secs() as i64,",
        f"        Some(&bindings_fingerprint),\n        {prefix}decision_secs(),",
    )
    assert text.count("probe_source_stamp(source, deadline)") == 3
    return text


def patch_scan(text):
    first = "    if source.source_type == crate::rawevent::SourceType::AntigravityCli {\n        return scan_antigravity("
    end = "\n/// 其余形态骨架未实装"
    # Keep the parser, cursor, RawEvent source key and bindings on their real
    # path. This archive has no live byte-source dispatch on this entry point.
    return splice(
        text,
        first,
        end,
        """    let _ = (deadline, prefetch);
    let (bytes, mtime) = REPLAY_READER.get().expect("uninitialized synthetic body reader")(source);
    scan_append_log(&ReplayBytes(bytes, mtime), source, cursor_in, prior_fingerprint, profile, roots, bindings)
}

type ReplayReader = fn(&SourceRef) -> (Vec<u8>, i64);
static REPLAY_READER: std::sync::OnceLock<ReplayReader> = std::sync::OnceLock::new();

#[doc(hidden)]
pub fn set_synthetic_ssh_reader(reader: ReplayReader) {
    if let Some(installed) = REPLAY_READER.get() {
        assert!(std::ptr::fn_addr_eq(*installed, reader));
    } else {
        assert!(REPLAY_READER.set(reader).is_ok());
    }
}

struct ReplayBytes(Vec<u8>, i64);
impl ByteSource for ReplayBytes {
    fn stat(&self) -> Result<(u64, Option<i64>), String> {
        Ok((self.0.len() as u64, Some(self.1)))
    }

    fn read_range(&self, start: u64, end: u64) -> Result<Vec<u8>, String> {
        self.0.get(start as usize..end as usize).map(<[u8]>::to_vec)
            .ok_or_else(|| "range outside frozen synthetic bytes".to_owned())
    }
}
""",
    )


def host_discovery_evidence(path):
    path = path.resolve(strict=True)
    assert path.is_relative_to(WORK.parent)
    check_ordinary(path, False)
    output = path.read_text(encoding="utf-8")
    assert "HOST_EXIT_PASS " in output and "test result: ok. 1 passed;" in output
    reports = re.findall(r"HOST_EXIT_DISCOVERY (\{[^\n]+\})", output)
    assert len(reports) == 1
    report = json.loads(reports[0])
    assert set(report) == {"wsl_unreachable", "unc_unreachable"}
    assert report["unc_unreachable"] == ["local"]
    assert len(report["wsl_unreachable"]) == 1 and re.fullmatch(
        r"wsl:SvaultFixtureUnregistered-[A-Za-z0-9_]+", report["wsl_unreachable"][0]
    )
    return reports[0].encode()


def ssh_transport_evidence(path):
    path = path.resolve(strict=True)
    assert path.is_relative_to(WORK.parent)
    check_ordinary(path, False)
    rows = [json.loads(line) for line in path.read_text(encoding="utf-8").splitlines()]
    expected = [
        ("online", "a", 0, "present"),
        ("online", "b", 0, "present"),
        ("stopped", "a", 0, "present"),
        ("stopped", "b", 255, "unreachable"),
        ("restarted", "b", 0, "present"),
        ("absent", "b", 3, "confirmed_absent"),
        ("restored", "b", 0, "present"),
    ]
    fields = ("phase", "endpoint", "rc", "verdict")
    assert [tuple(row[key] for key in fields) for row in rows] == expected
    for row in rows:
        hashes = {
            "present": {"sha256", "sentinel", "git_config"},
            "confirmed_absent": {"sentinel", "git_config"},
            "unreachable": set(),
        }[row["verdict"]]
        assert set(row) == set(fields) | hashes
        assert all(re.fullmatch(r"[0-9a-f]{64}", row[name]) for name in hashes)
        baseline = rows[0 if row["endpoint"] == "a" else 1]
        assert all(row[name] == baseline[name] for name in hashes)
    assert rows[0]["sha256"] != rows[1]["sha256"]
    assert rows[0]["sentinel"] != rows[1]["sentinel"]
    states = {"unreachable": "unknown", "confirmed_absent": "confirmed_absent"}
    return json.dumps(
        {
            "unavailable": {"state": states[rows[3]["verdict"]]},
            "absent": {"state": states[rows[5]["verdict"]]},
        }
    ).encode()


def run(args):
    transport = (
        ssh_transport_evidence(args.ssh_transport_log)
        if args.ssh_transport_log
        else None
    )
    consumer = args.consumer.resolve(strict=True)
    assert (
        git(consumer, "rev-parse", f"{CANDIDATE}:third_party/SessionVault")
        .decode()
        .strip()
        == DEPENDENCY
    )
    for parent in reversed(WORK.parents):
        if parent == WORK.parent:
            parent.mkdir(exist_ok=True)
        check_ordinary(parent, True)
    WORK.mkdir(exist_ok=True)
    check_ordinary(WORK, True)
    target = WORK / "cargo-target"
    target.mkdir(exist_ok=True)
    check_ordinary(target, True)
    # Reuse compiler output, not a previously patched source archive.
    source = Path(tempfile.mkdtemp(prefix="run-", dir=WORK)) / "source"
    dependency = source / "third_party/SessionVault"
    archive(consumer, CANDIDATE, source)
    if dependency.exists():
        check_ordinary(dependency, True)
        dependency.rmdir()  # an empty Git-link placeholder from git archive
    archive(ROOT, DEPENDENCY, dependency)
    qb_path = "src-tauri/src/session_index.rs"
    sv_path = "src/scan.rs"
    qb = patch_index(git(consumer, "show", f"{CANDIDATE}:{qb_path}").decode())
    sv = patch_scan(git(ROOT, "show", f"{DEPENDENCY}:{sv_path}").decode())
    write_owned(source / qb_path, qb.encode())
    write_owned(dependency / sv_path, sv.encode())
    harness = (HERE / "synthetic_ssh_refresh.rs").read_bytes()
    write_owned(source / "src-tauri/src/synthetic_ssh_refresh.rs", harness)
    cases = (HERE / "synthetic_ssh_refresh_cases.rs").read_bytes()
    write_owned(source / "src-tauri/src/synthetic_ssh_refresh_cases.rs", cases)
    records = [
        {
            "type": "session_meta",
            "timestamp": "2026-01-01T00:00:00Z",
            "payload": {"id": "packed", "cwd": "/home/u/work"},
        },
        {
            "type": "event_msg",
            "timestamp": "2026-01-01T00:00:01Z",
            "payload": {
                "type": "token_count",
                "info": {
                    "total_token_usage": {
                        "input_tokens": 17,
                        "output_tokens": 3,
                        "cached_input_tokens": 0,
                    }
                },
            },
        },
    ]
    raw = b"".join(json.dumps(row).encode() + b"\n" for row in records)
    write_owned(
        source / "src-tauri/src/synthetic-ssh-codex.jsonl.zst", zstd.compress(raw)
    )
    print(
        f"SYNTHETIC_CANDIDATE qb={CANDIDATE} sv={DEPENDENCY} harness_sha256={hashlib.sha256(harness + cases).hexdigest()}",
        flush=True,
    )
    bindings = source / "src-tauri/synthetic-bindings.json"
    write_owned(bindings, b"[]\n")
    env = dict(
        os.environ,
        CARGO_TARGET_DIR=str(target),
        CARGO_INCREMENTAL="0",
        CARGO_PROFILE_TEST_DEBUG="0",
        CARGO_PROFILE_DEV_DEBUG="0",
        RUSTC_WRAPPER="",
        SVAULT_SESSION_BINDINGS=str(bindings),
    )
    command = [
        "cargo",
        "test",
        "--locked",
        "--offline",
        "--manifest-path",
        str(source / "src-tauri/Cargo.toml"),
        "--lib",
    ]
    expected = {
        "GUARDS": (
            "guard_",
            [
                f"SYNTHETIC_OUTLET_DENIED {outlet}"
                for outlet in (
                    "Discovery",
                    "Prefetch",
                    "Body",
                    "Roots",
                    "Identity",
                    "Locations",
                )
            ],
        ),
        "REFRESH": (
            "full_rounds",
            [
                "SYNTHETIC_CHECKPOINT",
                "SYNTHETIC_ROUND round=1",
                "SYNTHETIC_ROUND round=2",
            ],
        ),
        "SSH_ENDPOINT": (
            "ssh_endpoint_archive_guard",
            ["SSH_ENDPOINT_ARCHIVE_PASS unavailable=0 recovered=0 confirmed_absent=1"],
        ),
    }
    if transport is not None:
        write_owned(source / "src-tauri/ssh-transport-receipts.json", transport)
        expected["SSH_TRANSPORT"] = (
            "ssh_transport_archive_guard",
            ["SSH_TRANSPORT_ARCHIVE_PASS unavailable=0 recovered=0 confirmed_absent=1"],
        )
    if args.host_exit_log is not None:
        evidence = host_discovery_evidence(args.host_exit_log)
        write_owned(source / "src-tauri/host-exit-discovery.json", evidence)
        print(
            f"HOST_EXIT_EVIDENCE_SHA256={hashlib.sha256(evidence).hexdigest()}",
            flush=True,
        )
        expected["ARCHIVE_GUARD"] = (
            "host_exit_archive_guard",
            [
                f"HOST_EXIT_ARCHIVE_PASS {kind} unreachable=0 confirmed_absent=1"
                for kind in ("wsl", "unc")
            ],
        )
    for label, (filter_name, markers) in expected.items():
        test = TEST_FILTER + "cases::" + filter_name
        outcome = subprocess.run(
            [*command, test, "--", "--nocapture", "--test-threads=1"],
            cwd=source,
            env=env,
            stdout=subprocess.PIPE,
            stderr=subprocess.STDOUT,
            timeout=900,
            check=False,
        )
        output = outcome.stdout.decode("utf-8", errors="replace")
        print(output, end="", flush=True)
        print(f"SYNTHETIC_{label}_RC={outcome.returncode}", flush=True)
        if outcome.returncode:
            return outcome.returncode
        assert all(marker in output for marker in markers), (
            f"incomplete {label} evidence"
        )
    return 0


def main():
    assert __debug__ and os.name == "nt"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--consumer",
        type=Path,
        required=True,
        help="read-only source of the pinned Git object",
    )
    parser.add_argument(
        "--host-exit-log",
        type=Path,
        help="also feed the captured WSL/UNC unreachable verdicts to the archive guard test",
    )
    parser.add_argument(
        "--ssh-transport-log",
        type=Path,
        help="also replay validated loopback SSH verdicts from a JSONL capture under target",
    )
    return run(parser.parse_args())


if __name__ == "__main__":
    raise SystemExit(main())
