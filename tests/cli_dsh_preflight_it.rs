//! 合成夹具：只启动独立预检子命令，不枚举本机内置来源，不创建总库或凭据。
#![allow(clippy::disallowed_methods)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

struct Fixture(PathBuf);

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
        Self(dir)
    }

    fn dir(&self, relative: &str) -> PathBuf {
        let dir = self.0.join(relative.split('/').collect::<PathBuf>());
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn run(&self, roots: &[(&str, &Path)]) -> Output {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_svault"));
        cmd.arg("dsh-preflight")
            .env("SVAULT_DSH_SESSIONS_DIR", self.0.join("unregistered"))
            .env("SVAULT_DSH_HOME", self.0.join("not-dsh-home"))
            .env("SVAULT_DSH_NODE", self.0.join("not-node"))
            .env("SVAULT_DSH_PACKAGE", self.0.join("not-package"))
            .env("SVAULT_SESSION_BINDINGS", self.0.join("not-bindings"))
            .env("LOCALAPPDATA", &self.0)
            .env("XDG_DATA_HOME", &self.0);
        for (project, root) in roots {
            cmd.arg("--project-root")
                .arg(format!("{project}={}", root.display()));
        }
        cmd.output().unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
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
    assert!(two.to_string().contains("physical_generation"));
    assert!(two.to_string().contains("encoding_conflict"));
    assert!(!fx.0.join("svault").exists());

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
        fx.run(&[("a", &a), ("b", &fx.0.join("missing"))]),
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
    let dot = PathBuf::from(format!("{}/./a", fx.0.display()));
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
    let alias = fx.0.join("alias");
    directory_link(&outside, &alias);
    assert_blocked(
        fx.run(&[("a", &a), ("b", &alias)]),
        "cannot verify project root",
    );
    assert_blocked(
        fx.run(&[("b", &alias.join("project"))]),
        "cannot verify project root",
    );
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
