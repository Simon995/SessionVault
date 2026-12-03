//! 合成夹具：只启动独立预检子命令，不枚举本机内置来源，不创建总库或凭据。
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

#[cfg(target_os = "linux")]
const BIND_UTILITIES: [&str; 2] = ["findmnt", "mount"];

struct Fixture {
    root: PathBuf,
    cleanup_allowed: bool,
}

impl Fixture {
    fn new() -> Self {
        use std::sync::atomic::{AtomicU64, Ordering};
        use std::time::{SystemTime, UNIX_EPOCH};

        static NONCE: AtomicU64 = AtomicU64::new(0);
        let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!(
            "dsh-preflight-{}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            NONCE.fetch_add(1, Ordering::Relaxed),
        ));
        std::fs::create_dir(&dir).unwrap();
        Self {
            root: dir,
            cleanup_allowed: true,
        }
    }

    fn dir(&self, relative: &str) -> PathBuf {
        let dir = self.root.join(relative.split('/').collect::<PathBuf>());
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn configure_preflight(&self, cmd: &mut Command, roots: &[(&str, &Path)]) {
        cmd.arg("dsh-preflight")
            .env("SVAULT_DSH_SESSIONS_DIR", self.root.join("unregistered"))
            .env("SVAULT_DSH_HOME", self.root.join("not-dsh-home"))
            .env("SVAULT_DSH_NODE", self.root.join("not-node"))
            .env("SVAULT_DSH_PACKAGE", self.root.join("not-package"))
            .env("SVAULT_SESSION_BINDINGS", self.root.join("not-bindings"))
            .env("LOCALAPPDATA", &self.root)
            .env("XDG_DATA_HOME", &self.root);
        for (project, root) in roots {
            cmd.arg("--project-root")
                .arg(format!("{project}={}", root.display()));
        }
    }

    fn run(&self, roots: &[(&str, &Path)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_svault"));
        self.configure_preflight(&mut cmd, roots);
        cmd.output().unwrap()
    }

    #[cfg(target_os = "linux")]
    fn run_with_bind(&mut self, source: &Path, target: &Path, roots: &[(&str, &Path)]) -> Output {
        use std::ffi::OsStr;

        self.run_bind_probe(source, target, roots, BIND_UTILITIES.map(OsStr::new), None)
    }

    #[cfg(target_os = "linux")]
    fn run_bind_probe(
        &mut self,
        source: &Path,
        target: &Path,
        roots: &[(&str, &Path)],
        utilities: [&std::ffi::OsStr; 2],
        trace: Option<&Path>,
    ) -> Output {
        use std::os::unix::fs::MetadataExt;

        let before = std::fs::symlink_metadata(target).unwrap();
        let parent_ns = std::fs::read_link("/proc/self/ns/mnt").unwrap();
        // 唯一可执行 mount 的路径在 unshare 子进程里，不接收继承的命名空间标记。
        // CLI（启用跟踪时还有 tracer）退出即释放私有挂载；父进程的夹具始终没挂载。
        let mut cmd = Command::new("unshare");
        cmd.args([
            "--user",
            "--map-root-user",
            "--mount",
            "--propagation",
            "private",
            "--",
            "/bin/sh",
            "-ceu",
            r#"
                child_ns=$(readlink /proc/self/ns/mnt)
                if [ "$child_ns" = "$1" ]; then
                    printf '%s\n' 'refuse to mount in the parent namespace' >&2
                    exit 125
                fi
                propagation=$("$4" -n -o PROPAGATION --target "$3")
                if [ "$propagation" != private ]; then
                    printf '%s\n' 'refuse to mount on a target without private propagation' >&2
                    exit 125
                fi
                "$5" --bind "$2" "$3"
                /usr/bin/test "$2" -ef "$3"
                shift 5
                exec "$@"
            "#,
            "dsh-preflight-test",
        ])
        .arg(parent_ns)
        .arg(source)
        .arg(target)
        .args(utilities);
        if let Some(trace) = trace {
            cmd.args(["strace", "-f", "-y", "-e", "trace=getdents64", "-o"])
                .arg(trace)
                .arg("--");
        }
        cmd.arg(env!("CARGO_BIN_EXE_svault"));
        self.configure_preflight(&mut cmd, roots);
        // 若父命名空间里的目标没核成原目录，保留夹具，不递归删除。
        self.cleanup_allowed = false;
        let output = cmd.output();
        let after = std::fs::symlink_metadata(target).unwrap();
        assert_eq!(
            (before.dev(), before.ino()),
            (after.dev(), after.ino()),
            "bind mount must not propagate back to the fixture parent"
        );
        self.cleanup_allowed = true;
        output.unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.cleanup_allowed {
            std::fs::remove_dir_all(&self.root).unwrap();
        }
    }
}

fn report(output: Output) -> Value {
    assert!(output.status.success(), "{:?}", output);
    let result: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["kind"], "dsh_preflight");
    result
}

fn assert_blocked(output: Output, reason: &str) {
    assert_eq!(output.status.code(), Some(1), "{:?}", output);
    assert!(output.stdout.is_empty(), "{:?}", output);
    assert!(
        String::from_utf8_lossy(&output.stderr).contains(reason),
        "{:?}",
        output
    );
}

#[test]
fn only_registered_project_roots_are_enumerated_and_old_leaf_identity_is_stable() {
    let fx = Fixture::new();
    let a = fx.dir("sessions/project-a");
    let b = fx.dir("sessions/project-b=extra");
    let a_leaf = fx.dir("sessions/project-a/same-leaf");
    let b_leaf = fx.dir("sessions/project-b=extra/same-leaf");
    let nested = fx.dir("sessions/project-a/same-leaf/do-not-recurse");
    let outside = fx.dir("unregistered/do-not-enumerate");
    let other_owner = fx.dir("different-owner/project-a/do-not-enumerate");
    let unsupported = fx.dir("sessions/project-b=extra/future");
    let conflict = fx.dir("sessions/project-b=extra/mixed");
    fx.dir("sessions/project-b=extra/empty");
    for dir in [
        &a_leaf,
        &nested,
        &outside,
        &other_owner,
        &unsupported,
        &conflict,
    ] {
        std::fs::write(dir.join("session.v4.jsonl"), b"not a valid transcript").unwrap();
    }
    std::fs::write(b_leaf.join("session.v4.jsonl.zstd"), b"not zstd").unwrap();
    std::fs::write(unsupported.join("session.v5.jsonl"), b"ignored").unwrap();
    std::fs::write(conflict.join("session.v4.jsonl.zstd"), b"ignored").unwrap();
    std::fs::write(a.join("generic.jsonl"), b"not a DSH logical source").unwrap();

    let one = report(fx.run(&[("a", &a)]));
    let two = report(fx.run(&[("b", &b), ("a", &a), ("a", &a)]));
    assert_eq!(two, report(fx.run(&[("a", &a), ("b", &b)])));
    let projects = two["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 2);
    assert_eq!(projects[0], one["projects"][0]);
    assert_eq!(projects[0]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(
        projects[0]["entries"][0]["session_dir"],
        a_leaf.to_str().unwrap()
    );
    assert_eq!(projects[0]["entries"][0]["outcome"]["status"], "ready_v4");
    assert_eq!(projects[1]["project"], "b");
    assert_eq!(projects[1]["entries"].as_array().unwrap().len(), 4);
    assert_eq!(projects[1]["blocked_count"], 3);
    assert_eq!(projects[1]["ready_v4_count"], 1);
    let ready = &projects[1]["entries"][3];
    assert_eq!(ready["session_dir"], b_leaf.to_str().unwrap());
    assert_eq!(ready["outcome"]["compression"], "zstd");
    for (index, name, reason) in [
        (1, "future", "physical_generation"),
        (2, "mixed", "encoding_conflict"),
    ] {
        let entry = &projects[1]["entries"][index];
        assert_eq!(entry["dir_name"], name);
        assert_eq!(entry["outcome"]["status"], "blocked");
        assert_eq!(entry["outcome"]["blocked"]["kind"], "unsupported");
        assert_eq!(entry["outcome"]["blocked"]["reason"], reason);
    }
    assert!(!fx.root.join("svault").exists());

    // 合法换编码不改变同一叶的来源路径。
    std::fs::remove_file(a_leaf.join("session.v4.jsonl")).unwrap();
    std::fs::write(a_leaf.join("session.v4.jsonl.zstd"), b"not zstd").unwrap();
    let switched = report(fx.run(&[("a", &a)]));
    assert_eq!(
        switched["projects"][0]["entries"][0]["session_dir"],
        a_leaf.to_str().unwrap()
    );
    assert_eq!(
        switched["projects"][0]["entries"][0]["outcome"]["compression"],
        "zstd"
    );
}

#[test]
fn an_unverified_root_or_ambiguous_scope_returns_no_partial_list() {
    let fx = Fixture::new();
    let a = fx.dir("a");
    let a_session = fx.dir("a/leaf");
    let a_sibling = fx.dir("a-other");
    std::fs::write(a_session.join("session.v4.jsonl"), b"fixture").unwrap();
    let not_root = a.join("not-root");
    std::fs::write(&not_root, b"fixture").unwrap();
    assert_blocked(
        fx.run(&[("a", &a), ("b", &not_root)]),
        "cannot verify project root",
    );
    assert_blocked(
        fx.run(&[("a", &a), ("b", &fx.root.join("missing"))]),
        "cannot verify project root",
    );
    assert_blocked(fx.run(&[("a", &a), ("b", &a)]), "conflicting registrations");
    assert_blocked(
        fx.run(&[("b", &a_session), ("a", &a)]),
        "overlapping project roots",
    );
    let alias = PathBuf::from(format!("{}/", a.display()));
    assert_blocked(
        fx.run(&[("a", &alias), ("a", &a)]),
        "conflicting registrations",
    );
    let dot = PathBuf::from(format!("{}/./a", fx.root.display()));
    assert_blocked(fx.run(&[("a", &dot)]), "without path aliases");
    assert_blocked(
        fx.run(&[("a", Path::new("relative"))]),
        "without path aliases",
    );
    let empty = report(fx.run(&[("sibling", &a_sibling), ("a", &a)]));
    assert_eq!(empty["projects"][1]["entries"], serde_json::json!([]));
    let no_args = fx.run(&[]);
    assert_eq!(no_args.status.code(), Some(2));
    assert!(no_args.stdout.is_empty());
}

#[cfg(windows)]
fn directory_link(target: &Path, path: &Path) {
    let out = Command::new("powershell.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", "$ErrorActionPreference = 'Stop'; New-Item -ItemType Junction -Path $env:SV_TEST_LINK -Target $env:SV_TEST_TARGET | Out-Null"])
        .env("SV_TEST_LINK", path)
        .env("SV_TEST_TARGET", target)
        .output()
        .unwrap();
    assert!(out.status.success(), "{:?}", out);
}

#[cfg(unix)]
fn directory_link(target: &Path, path: &Path) {
    std::os::unix::fs::symlink(target, path).unwrap();
}

#[cfg(any(unix, windows))]
#[test]
fn links_or_reparse_points_at_root_ancestor_or_leaf_are_not_followed() {
    let fx = Fixture::new();
    let a = fx.dir("allowed");
    let outside = fx.dir("unregistered");
    let leaf = fx.dir("unregistered/project/leaf");
    std::fs::write(leaf.join("session.v4.jsonl"), b"fixture").unwrap();
    let alias = fx.root.join("alias");
    directory_link(&outside, &alias);
    assert_blocked(
        fx.run(&[("a", &a), ("b", &alias)]),
        "cannot verify project root",
    );
    assert_blocked(
        fx.run(&[("b", &alias.join("project"))]),
        "cannot verify project root",
    );
    let trailing = PathBuf::from(format!("{}/", alias.display()));
    #[cfg(unix)]
    let link_error = "symbolic link";
    #[cfg(windows)]
    let link_error = "reparse point";
    assert_blocked(fx.run(&[("b", &trailing)]), link_error);
    directory_link(&leaf, &a.join("linked-leaf"));
    assert_blocked(fx.run(&[("a", &a)]), "sessions_root_entry_unverified");

    let b = fx.dir("approved-b");
    let b_leaf = fx.dir("approved-b/leaf");
    directory_link(&leaf, &b_leaf.join("session.v4.jsonl"));
    let blocked = report(fx.run(&[("b", &b)]));
    assert_eq!(
        blocked["projects"][0]["entries"][0]["outcome"]["status"],
        "blocked"
    );
    assert_eq!(blocked["projects"][0]["ready_v4_count"], 0);
}

#[cfg(windows)]
#[test]
#[ignore = "requires an NTFS test directory with permission to enable case sensitivity"]
fn ntfs_case_sensitive_siblings_keep_distinct_source_paths() {
    let fx = Fixture::new();
    let parent = fx.dir("case-sensitive");
    let output = Command::new("fsutil.exe")
        .args(["file", "setCaseSensitiveInfo"])
        .arg(&parent)
        .arg("enable")
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    let upper = fx.dir("case-sensitive/Project");
    let lower = fx.dir("case-sensitive/project");
    let upper_leaf = fx.dir("case-sensitive/Project/upper");
    let lower_leaf = fx.dir("case-sensitive/project/lower");
    for leaf in [&upper_leaf, &lower_leaf] {
        std::fs::write(leaf.join("session.v4.jsonl"), b"fixture").unwrap();
    }
    let two = report(fx.run(&[("lower", &lower), ("upper", &upper)]));
    assert_eq!(two, report(fx.run(&[("upper", &upper), ("lower", &lower)])));
    let projects = two["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 2);
    for (project, leaf) in [("upper", &upper_leaf), ("lower", &lower_leaf)] {
        let item = projects
            .iter()
            .find(|item| item["project"] == project)
            .unwrap();
        let entries = item["entries"].as_array().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0]["session_dir"], leaf.to_str().unwrap());
    }
}

#[cfg(windows)]
#[test]
#[ignore = "requires an NTFS test directory supporting verbatim names"]
fn ntfs_leaf_name_aliases_do_not_select_another_directorys_artifacts() {
    struct EmptyVerbatimDir(PathBuf);
    impl Drop for EmptyVerbatimDir {
        fn drop(&mut self) {
            std::fs::remove_dir(&self.0).unwrap();
        }
    }

    let fx = Fixture::new();
    let root = fx.dir("project");
    let good = fx.dir("project/slot");
    std::fs::write(good.join("session.v4.jsonl"), b"fixture").unwrap();
    let ordinary = || report(fx.run(&[("a", &root)]));
    let control = ordinary();
    assert_eq!(control["projects"][0]["ready_v4_count"], 1);
    assert_eq!(
        control["projects"][0]["entries"][0]["session_dir"],
        good.to_str().unwrap()
    );
    let verbatim_root = std::fs::canonicalize(&root).unwrap();
    for name in ["slot.", "slot "] {
        let alias = verbatim_root.join(name);
        std::fs::create_dir(&alias).unwrap();
        let alias = EmptyVerbatimDir(alias);
        assert!(std::fs::read_dir(&alias.0).unwrap().next().is_none());
        let mut names: Vec<_> = std::fs::read_dir(&root)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        names.sort_unstable();
        assert_eq!(names, ["slot", name]);
        assert_blocked(fx.run(&[("a", &root)]), "session_name_has_path_alias");
        drop(alias);
        assert_eq!(ordinary(), control);
    }
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires unshare with private user and mount namespaces"]
fn bind_mount_guard_refuses_shared_target_before_calling_mount() {
    use std::os::unix::fs::PermissionsExt;

    let mut fx = Fixture::new();
    let source = fx.dir("source");
    let target = fx.dir("target");
    let findmnt = fx.root.join("findmnt");
    let mount = fx.root.join("mount");
    let propagation = fx.root.join("findmnt.propagation");
    let called = fx.root.join("mount.called");
    for (path, body) in [
        (
            &findmnt,
            r#"#!/bin/sh
set -eu
if [ "$#" != 5 ] || [ "$1" != -n ] || [ "$2" != -o ] || [ "$3" != PROPAGATION ] ||
   [ "$4" != --target ] || [ "$5" != "${0%/*}/target" ]; then
    printf '%s\n' 'unexpected findmnt arguments' >&2
    exit 124
fi
IFS= read -r value < "$0.propagation"
printf '%s\n' "$value"
"#,
        ),
        (
            &mount,
            r#"#!/bin/sh
set -eu
if [ "$#" != 3 ] || [ "$1" != --bind ] || [ "$2" != "${0%/*}/source" ] ||
   [ "$3" != "${0%/*}/target" ]; then
    printf '%s\n' 'unexpected mount arguments' >&2
    exit 124
fi
printf '%s\n' called > "$0.called"
exit 126
"#,
        ),
    ] {
        std::fs::write(path, body).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    let roots = [("target", target.as_path())];
    let utilities = [findmnt.as_os_str(), mount.as_os_str()];
    // 同一个入口验证 private 确实调用替身；替身只记调用，从不挂载。
    std::fs::write(&propagation, b"private\n").unwrap();
    let control = fx.run_bind_probe(&source, &target, &roots, utilities, None);
    assert_eq!(control.status.code(), Some(126), "{control:?}");
    assert_eq!(std::fs::read(&called).unwrap(), b"called\n");
    std::fs::remove_file(&called).unwrap();

    std::fs::write(&propagation, b"shared\n").unwrap();
    let output = fx.run_bind_probe(&source, &target, &roots, utilities, None);
    assert_eq!(
        std::fs::symlink_metadata(&called).unwrap_err().kind(),
        std::io::ErrorKind::NotFound
    );
    assert_eq!(output.status.code(), Some(125), "{output:?}");
    assert!(output.stdout.is_empty(), "{output:?}");
    assert!(
        String::from_utf8_lossy(&output.stderr)
            .contains("refuse to mount on a target without private propagation"),
        "{output:?}"
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires unshare with private user and mount namespaces and bind mount support"]
fn bind_mount_aliases_and_observed_ancestors_block_the_batch() {
    let mut fx = Fixture::new();
    let root = fx.dir("registered");
    let leaf = fx.dir("registered/leaf");
    let alias = fx.dir("alias");
    std::fs::write(leaf.join("session.v4.jsonl"), b"fixture").unwrap();
    let alias_leaf = alias.join("leaf");
    let single = report(fx.run_with_bind(&root, &alias, &[("a", &alias)]));
    assert_eq!(single["projects"][0]["ready_v4_count"], 1);
    assert_eq!(
        single["projects"][0]["entries"][0]["session_dir"],
        alias_leaf.to_str().unwrap()
    );
    assert_blocked(
        fx.run_with_bind(&root, &alias, &[("a", &root), ("b", &alias)]),
        "conflicting registrations",
    );
    assert_blocked(
        fx.run_with_bind(&root, &alias, &[("b", &alias_leaf), ("a", &root)]),
        "overlapping project roots",
    );
    let view = fx.dir("registered/view");
    assert_eq!(
        report(fx.run(&[("a", &view)]))["projects"][0]["ready_v4_count"],
        0
    );
    assert_blocked(
        fx.run_with_bind(&root, &view, &[("a", &view)]),
        "same physical identity as one of its ancestors",
    );
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires unshare with private user and mount namespaces and bind mount support"]
fn bind_mounted_session_leaf_cannot_appear_twice_or_as_a_root() {
    let mut fx = Fixture::new();
    let a = fx.dir("a");
    let b = fx.dir("b");
    let leaf = fx.dir("a/leaf");
    let alias = fx.dir("b/alias-leaf");
    std::fs::write(leaf.join("session.v4.jsonl"), b"fixture").unwrap();
    let roots = [("a", a.as_path()), ("b", b.as_path())];
    let control = report(fx.run(&roots));
    assert_eq!(control["projects"][0]["ready_v4_count"], 1);
    assert_eq!(control["projects"][1]["blocked_count"], 1);
    assert_eq!(control["projects"][1]["ready_v4_count"], 0);
    assert_blocked(
        fx.run_with_bind(&leaf, &alias, &roots),
        "same physical session directory discovered",
    );
    assert_blocked(
        fx.run_with_bind(&leaf, &alias, &[("a", &a), ("b", &alias)]),
        "is also registered as a project root",
    );
    let sibling = fx.dir("a/alias-leaf");
    assert_blocked(
        fx.run_with_bind(&leaf, &sibling, &[("a", &a)]),
        "same physical session directory discovered",
    );
    assert_eq!(
        report(fx.run(&[("b", &b)]))["projects"][0],
        control["projects"][1]
    );
}

#[cfg(target_os = "linux")]
fn trace_enumerated(trace: &str, dir: &Path) -> bool {
    let fd_path = format!("<{}>,", dir.display());
    trace
        .lines()
        .any(|line| line.contains("getdents64(") && line.contains(&fd_path))
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "requires unshare, private bind mounts, and strace with ptrace support"]
fn bind_mounted_root_ancestor_cannot_be_a_session_leaf() {
    use std::ffi::OsStr;

    let mut fx = Fixture::new();
    let grandparent = fx.dir("outer");
    let parent = fx.dir("outer/parent");
    let nested_root = fx.dir("outer/parent/registered");
    let ordinary = fx.dir("outer/parent/registered/ordinary");
    let own_alias = fx.dir("outer/parent/registered/up");
    // 跨根用例依次遇到正常根、冲突叶所在根、拥有该祖先的根。
    let first_root = fx.dir("first");
    let first_leaf = fx.dir("first/ordinary");
    let other_root = fx.dir("other");
    let other_alias = fx.dir("other/up");
    for dir in [&parent, &ordinary, &first_leaf] {
        std::fs::write(dir.join("session.v4.jsonl"), b"fixture").unwrap();
    }
    // 祖父目录只有中间目录，没有可供选代的工件，仍必须拒绝。
    assert_eq!(
        std::fs::read_dir(&grandparent)
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect::<Vec<_>>()
            .as_slice(),
        std::slice::from_ref(&parent)
    );
    let roots = [
        ("nested", nested_root.as_path()),
        ("other", other_root.as_path()),
        ("first", first_root.as_path()),
    ];
    let control = report(fx.run(&roots));
    let projects = control["projects"].as_array().unwrap();
    let names: Vec<_> = projects
        .iter()
        .map(|project| project["project"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["first", "other", "nested"]);
    for (project, leaf) in [(&projects[0], &first_leaf), (&projects[2], &ordinary)] {
        assert_eq!(project["ready_v4_count"], 1);
        assert_eq!(project["entries"][0]["session_dir"], leaf.to_str().unwrap());
    }
    assert_eq!(projects[1]["ready_v4_count"], 0);
    assert_eq!(projects[1]["blocked_count"], 1);
    assert_eq!(projects[2]["blocked_count"], 1);

    let clean_source = fx.dir("unregistered-control");
    std::fs::write(clean_source.join("session.v4.jsonl"), b"fixture").unwrap();
    let traces = fx.dir("traces");
    let own_roots = [("nested", nested_root.as_path())];
    let utilities = BIND_UTILITIES.map(OsStr::new);
    for (scope, alias, batch, other_leaves) in [
        (
            "own",
            &own_alias,
            own_roots.as_slice(),
            [&ordinary].as_slice(),
        ),
        (
            "cross",
            &other_alias,
            roots.as_slice(),
            [&first_leaf, &ordinary, &own_alias].as_slice(),
        ),
    ] {
        // 用同一路径和真实 bind mount 校准：选代时必须看到该路径的 getdents64。
        let positive = traces.join(format!("{scope}-ready"));
        let selected =
            report(fx.run_bind_probe(&clean_source, alias, batch, utilities, Some(&positive)));
        assert!(selected["projects"]
            .as_array()
            .unwrap()
            .iter()
            .any(|project| {
                project["entries"].as_array().unwrap().iter().any(|entry| {
                    entry["session_dir"] == alias.to_str().unwrap()
                        && entry["outcome"]["status"] == "ready_v4"
                })
            }));
        let trace = std::fs::read_to_string(&positive).unwrap();
        let leaves = other_leaves.iter().copied().chain([alias]);
        for leaf in leaves.clone() {
            assert!(trace_enumerated(&trace, leaf), "{leaf:?}:\n{trace}");
        }

        for (depth, ancestor) in [("parent", &parent), ("grandparent", &grandparent)] {
            let rejected = traces.join(format!("{scope}-{depth}"));
            assert_blocked(
                fx.run_bind_probe(ancestor, alias, batch, utilities, Some(&rejected)),
                "is an ancestor of a registered project root",
            );
            let trace = std::fs::read_to_string(&rejected).unwrap();
            assert!(trace_enumerated(&trace, alias.parent().unwrap()), "{trace}");
            for leaf in leaves.clone() {
                assert!(
                    !trace_enumerated(&trace, leaf),
                    "selection enumerated {} before rejecting {scope}-{depth}:\n{trace}",
                    leaf.display()
                );
            }
        }
    }
    assert_eq!(report(fx.run(&roots)), control);
}

#[cfg(windows)]
#[test]
fn wsl_unc_root_is_not_a_host_directory() {
    let fx = Fixture::new();
    assert_blocked(
        fx.run(&[(
            "wsl",
            Path::new(r"\\wsl.localhost\fixture\project\sessions"),
        )]),
        "without path aliases",
    );
}
