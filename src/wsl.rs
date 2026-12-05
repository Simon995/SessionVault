//! WSL 访问桥（pathnorm 三层里的第②层，Windows 专属）。
//!
//! 动机（移植自 QuotaBar `wsl/mod.rs`）：用户在 Windows 上跑本程序，但 `claude`/`codex`
//! CLI 装在 WSL2 发行版里，JSONL 会话日志落在发行版的 ext4 上。Windows 进程能经
//! `\\wsl$\<distro>\…` UNC 访问，但 9P 协议遍历成百上千个小 `*.jsonl` 极慢
//! （一次 `~/.claude/projects/` 走查可 >10s）。所以重活（`find`/`cat`/`tail`）shell 进
//! `wsl.exe -d <distro> -- bash`，留在 Linux VM 内跑、只让字节过 VM 边界。
//!
//! # 分层（务必分清，呼应 `pathnorm`）
//! - **纯逻辑**（`#[cfg(any(windows, test))]`）：发行版名解析、UTF-16LE 解码、`find -print0`
//!   输出解析、默认发行版选择——无 I/O、可跨平台单测。
//! - **实时层**（`#[cfg(windows)]`）：真正 spawn `wsl.exe`。非 Windows 构建给桩
//!   （`list_*` 返回空、`read_*` 返回 Err），因为本程序若**跑在 WSL 内部**，`~` 已直接
//!   解析到对的位置，调用方走本地 FS 路径即可。
//!
//! # 移植时保留的硬教训（QuotaBar 踩过）
//! - `wsl.exe` 控制台输出是 **UTF-16LE**（带可选 BOM），要先解码。
//! - `wsl.exe -- bash -c '<script>'` 会用 **Windows 侧环境**预替换 argv 里的任何 `$VAR`
//!   （`$HOME` 在 Windows 为空 → bash 收到空串，静默失败）。规避：脚本经 **stdin 喂**给
//!   `bash`（wsl.exe 不碰 stdin），或全程不用 `$`。本模块凡含 `$HOME` 的脚本一律走 stdin。
//! - `find … -print0 | while read` 在 `bash -c` 下 fd0 drain 不到——同样用 stdin 喂脚本规避。

/// 过滤掉 Docker Desktop 的内部发行版，只留用户发行版。
pub fn is_user_distro(distro: &str) -> bool {
    !matches!(distro, "docker-desktop" | "docker-desktop-data")
}

/// 注入给 [`crate::pathnorm::normalize_cwd`] 的「默认发行版」：当且仅当**恰好一个**用户
/// 发行版时返回它；否则 `None`（多发行版无法武断归属裸 Linux 路径，零发行版无可归属）。
///
/// 移植自 QuotaBar `default_wsl_distro_for_bare_posix` 的单发行版启发。注意：WSL **来源**
/// 自身的 cwd 归属用的是该来源的发行版（见 `scan`），不依赖本启发；本启发只兜底
/// 「裸 Linux cwd 记在 local transcript 下」这种 distro 不明的边角。
pub fn default_distro(distros: &[String]) -> Option<String> {
    let mut users = distros.iter().filter(|d| is_user_distro(d));
    let first = users.next()?;
    if users.next().is_none() {
        Some(first.clone())
    } else {
        None
    }
}

/// 本进程至今尝试启动 `wsl.exe` 的次数，包含启动失败。
///
/// 每次约 150 ms 的进程与跨 VM 固定开销（QuotaBar 实测，2026-10-10），一轮扫描的耗时
/// 主要由这个数决定 —— 给调用方记日志、给测试断言「一轮最多起几次」。
pub fn spawn_count() -> usize {
    WSL_SPAWNS.load(std::sync::atomic::Ordering::Relaxed)
}

static WSL_SPAWNS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// 所有生产 `wsl.exe` 调用都经这里启动，计数才不漏。
#[cfg(windows)]
fn spawn(cmd: &mut std::process::Command) -> Result<std::process::Child, String> {
    #[cfg(test)]
    if !LIVE_WSL_TEST.with(|live| live.get()) {
        return Err(ISOLATED_SPAWN_FAILURE.into());
    }
    WSL_SPAWNS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    cmd.spawn()
        .map_err(|e| format!("spawn wsl.exe failed: {e}"))
}

// 单测只替换系统进程这一层，保留上游的分派、错误包装和三态判决。正式构建无此接缝。
// 只有已标 #[ignore] 的实机用例可在自己的线程中临时恢复真实进程。
#[cfg(all(test, windows))]
pub(crate) const ISOLATED_SPAWN_FAILURE: &str =
    "spawn wsl.exe failed: isolated unit test transport";

#[cfg(all(test, windows))]
thread_local! {
    static LIVE_WSL_TEST: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(all(test, windows))]
#[must_use]
pub(crate) struct LiveWslTest(std::marker::PhantomData<std::rc::Rc<()>>);

#[cfg(all(test, windows))]
impl Drop for LiveWslTest {
    fn drop(&mut self) {
        LIVE_WSL_TEST.with(|live| live.set(false));
    }
}

#[cfg(all(test, windows))]
pub(crate) fn live_wsl_test() -> LiveWslTest {
    LIVE_WSL_TEST.with(|live| assert!(!live.replace(true), "nested real WSL test"));
    LiveWslTest(std::marker::PhantomData)
}

// ───────────────────────────── 实时层（Windows 专属） ─────────────────────────────

/// 枚举已安装的 WSL 发行版（`wsl.exe -l -q`，按声明顺序）。
///
/// 非 Windows 构建返回 `Ok(vec![])`（静默——这是个发现调用，不该在 Linux/macOS dev 上
/// 用错误污染日志）。
#[cfg(windows)]
pub fn list_distros(deadline: crate::deadline::Deadline) -> Result<Vec<String>, String> {
    use std::process::Command;

    use std::process::Stdio;

    let mut cmd = Command::new("wsl.exe");
    cmd.args(["-l", "-q"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_no_window(&mut cmd);
    // 🔴 **枚举发行版同样要有上限。** 它是每一轮发现的第一步，`output()` 没有超时 ——
    // 一个卡住的 WSL 会让整轮刷新停在这一行，比后面任何一次探测都更早、更彻底。
    // 修 `run_bash_stdin` 时漏掉它，实测让一次单元测试跑了 10 分钟没结束。
    let budget = deadline
        .budget_for(WSL_LIST_TIMEOUT)
        .ok_or_else(|| "wsl -l -q: round budget exhausted before the call".to_string())?;
    let output = wait_with_deadline(spawn(&mut cmd)?, budget)?;

    if !output.status.success() {
        let err = decode_utf16le(&output.stderr)
            .unwrap_or_else(|| String::from_utf8_lossy(&output.stderr).into_owned());
        return Err(format!(
            "wsl.exe -l -q exited {:?}: {}",
            output.status.code(),
            err.trim()
        ));
    }
    let text = decode_utf16le(&output.stdout)
        .unwrap_or_else(|| String::from_utf8_lossy(&output.stdout).into_owned());
    Ok(parse_distros(&text))
}

#[cfg(not(windows))]
pub fn list_distros(deadline: crate::deadline::Deadline) -> Result<Vec<String>, String> {
    let _ = deadline;
    Ok(Vec::new())
}

/// 把 `script` 经 stdin 喂给发行版内的 `bash` 并取回 `Output`。
///
/// stdin 喂脚本是关键：wsl.exe 会用 Windows 侧环境预替换 argv 里的 `$VAR`，且
/// `find|while` 在 `bash -c` 下 drain 不到 fd0——脚本走 stdin 两者皆避。含 `$` 的脚本
/// 一律走这里。退出码由调用方判（含 exit-7 哨兵）。
#[cfg(windows)]
fn run_bash_stdin(
    distro: &str,
    script: &str,
    deadline: crate::deadline::Deadline,
) -> Result<std::process::Output, String> {
    use std::io::Write;
    // 🔴 **预算耗尽就根本别 spawn**（ADR-051 §4）。传一个零上限进去只会白付一次
    // 进程创建的代价，还会在日志里留下一条看起来像「超时」的失败。
    let budget = deadline
        .budget_for(WSL_CALL_TIMEOUT)
        .ok_or_else(|| format!("wsl {distro}: round budget exhausted before the call"))?;
    use std::process::{Command, Stdio};

    let mut cmd = Command::new("wsl.exe");
    cmd.args(["-d", distro, "--", "bash"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    configure_no_window(&mut cmd);

    let mut child = spawn(&mut cmd)?;
    {
        let stdin = child
            .stdin
            .as_mut()
            .ok_or_else(|| "wsl.exe stdin pipe missing".to_string())?;
        stdin
            .write_all(script.as_bytes())
            .map_err(|e| format!("write to wsl.exe stdin failed: {e}"))?;
    }
    wait_with_deadline(child, budget)
}

/// 一次 `wsl.exe` 调用的上限。
///
/// 🔴 **不是为了「慢」，是为了「永远」。** 原先用 `wait_with_output()`：一个卡住的
/// WSL（内存耗尽、VM 半死、`E_UNEXPECTED`）会让调用方**无限期挂住** —— 而调用方是
/// 后台刷新循环，于是整轮扫描停在那里，连「有多少个候选探测失败」都写不进日志。
/// 实测判例：一次 WSL 卡死让 Codex 卡片红了 19 分钟（v0.8.0-beta.23）。
///
/// 值取得宽：`find` 遍历一棵大目录树本来就可能几十秒，超时不该把正常的慢判成故障。
const WSL_CALL_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(60);

/// 枚举发行版的上限。比 [`WSL_CALL_TIMEOUT`] 短得多：`wsl -l -q` 只读注册表，
/// 正常在 100ms 内返回；它慢就说明 WSL 服务本身有问题，等下去没有意义。
const WSL_LIST_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// 等子进程结束，超时就杀掉并报错。
///
/// 手写而不用 `wait_with_output()`：后者没有超时。管道必须**在等待期间**被读走，
/// 否则子进程写满管道缓冲区就阻塞，形成一个我们自己造的死锁 —— 所以两个流各起一个
/// 读线程，主线程只轮询退出状态。
#[cfg(windows)]
fn wait_with_deadline(
    mut child: std::process::Child,
    timeout: std::time::Duration,
) -> Result<std::process::Output, String> {
    use std::io::Read;

    // 🔴 **先关 stdin。** 标准库的 `wait_with_output()` 第一件事就是
    // `drop(self.stdin.take())` —— 我手写替代它时漏了，于是 `bash` 一直等 stdin 的 EOF、
    // 等不到，**每一次调用都撞满 60 秒超时**。症状极具误导性：日志说
    // 「timed out (distro wedged?)」，而同一条 `find` 手工跑只要 0.6 秒 ——
    // 我差点据此断定 WSL 坏了、超时值太紧。
    //
    // 一般化：**替换一个标准库辅助函数时，先读它到底替你做了什么。**
    // 它的名字（"wait with output"）说不出「顺带关了 stdin」这件事。
    drop(child.stdin.take());

    let mut out_pipe = child.stdout.take();
    let mut err_pipe = child.stderr.take();
    let out_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = out_pipe.as_mut() {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });
    let err_handle = std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(p) = err_pipe.as_mut() {
            let _ = p.read_to_end(&mut buf);
        }
        buf
    });

    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st,
            Ok(None) => {
                if std::time::Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(format!(
                        "wsl.exe timed out after {}s (distro wedged?)",
                        timeout.as_secs()
                    ));
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            Err(e) => return Err(format!("wsl.exe wait failed: {e}")),
        }
    };
    let stdout = out_handle.join().unwrap_or_default();
    let stderr = err_handle.join().unwrap_or_default();
    Ok(std::process::Output {
        status,
        stdout,
        stderr,
    })
}

/// 列出发行版内 `$HOME/<rel_subpath>` 下的全部 `*.jsonl` 绝对路径（仅发现、不读内容）。
/// 目录不存在 → `Ok(vec![])`（脚本 `exit 0`）。
#[cfg(windows)]
pub fn list_jsonl_under_home(
    distro: &str,
    rel_subpath: &str,
    deadline: crate::deadline::Deadline,
) -> Result<Vec<String>, String> {
    list_files_under_home(distro, rel_subpath, ".jsonl", deadline)
}

/// 发行版内的 `$HOME`（POSIX 形式，如 `/home/<user>`）。
///
/// 本模块其它函数都是「在 `$HOME` 下做点什么」，从不需要那个值本身。这一个需要：
/// 调用方要用它拼出宿主可达的 UNC 路径 `\\wsl.localhost\<distro>\home\<user>`，
/// 而那条路**不再起 `wsl.exe`**（走 9P 共享），是每次读都省一次进程的关键。
///
/// 🔴 **`Err` 是「没问成」，不是「这个发行版没有 HOME」。** 两者的处置完全不同：
/// 前者意味着该发行版**本轮的答案不作数**（调用方必须报出去，见 `roots::enumerate`），
/// 后者不可能发生。返回 `Result` 而不是 `Option` 就是为了让这件事在类型上说得出口 ——
/// 上游 QuotaBar 那份曾是 `Option`，于是「WSL 卡住」与「没这个发行版」在调用点长得一样。
#[cfg(windows)]
pub fn home_of(distro: &str, deadline: crate::deadline::Deadline) -> Result<String, String> {
    // `printf` 而不是 `echo`：后者对以 `-` 开头的值会当成选项。
    // 不用 `$HOME` 之外的任何变量 —— 本模块头部记着 wsl.exe 传参会篡改 `$`。
    let output = run_bash_stdin(distro, "set -eu\nprintf '%s' \"$HOME\"\n", deadline)?;
    if !output.status.success() {
        return Err(format!(
            "wsl.exe -d {distro} $HOME exited {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    let home = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if home.is_empty() || !home.starts_with('/') {
        // 空串是那个已知失败模式（`$HOME` 在某些调用形式下会变空），不是一个合法答案。
        return Err(format!(
            "wsl.exe -d {distro} returned a non-POSIX $HOME: {home:?}"
        ));
    }
    Ok(home)
}

/// 递归列出 `$HOME/<rel_subpath>` 下指定后缀的普通文件。后缀来自内置 catalog，
/// 统一走 `find -print0`，保留空格和非 ASCII 路径。
#[cfg(windows)]
pub fn list_files_under_home(
    distro: &str,
    rel_subpath: &str,
    suffix: &str,
    deadline: crate::deadline::Deadline,
) -> Result<Vec<String>, String> {
    let script = format!(
        "set -eu\nDIR=\"$HOME/{rel}\"\n[ -d \"$DIR\" ] || exit 0\nfind \"$DIR\" -type f -name \"{pattern}\" -print0\n",
        rel = shell_escape(rel_subpath),
        pattern = shell_escape(&format!("*{suffix}")),
    );
    let output = run_bash_stdin(distro, &script, deadline)?;
    if !output.status.success() {
        return Err(format!(
            "wsl.exe -d {distro} find exited {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(parse_nul_paths(&output.stdout))
}

/// [`list_files_many`] 对一族文件的答案，与 [`list_files_under_home`] 同语义：
/// `Ok(路径)`（目录不存在时为空），`Err` 这一族没问成。
pub type ListAnswer = Result<Vec<String>, String>;

/// 一次 `wsl.exe` 列完一个发行版 `$HOME` 下的几族文件；`queries` 是 `(相对子目录, 后缀)`，
/// 每族与 [`list_files_under_home`] 跑同一条 `find`。
///
/// 发现阶段逐族问时，一个发行版要起 4 次 `wsl.exe`（QuotaBar 实测，2026-10-10）。
/// 返回与 `queries` 一一对应；每族带着自己 `find` 的退出码，一族失败不连累别族。
/// 整批没问成（进程起不来、超时、`bash` 本身失败）返回外层 `Err`。
#[cfg(windows)]
pub fn list_files_many(
    distro: &str,
    queries: &[(String, String)],
    deadline: crate::deadline::Deadline,
) -> Result<Vec<ListAnswer>, String> {
    list_files_many_with(distro, queries, "", deadline)
}

#[cfg(windows)]
fn list_files_many_with(
    distro: &str,
    queries: &[(String, String)],
    setup: &str,
    deadline: crate::deadline::Deadline,
) -> Result<Vec<ListAnswer>, String> {
    if queries.is_empty() {
        return Ok(Vec::new());
    }
    let mut script = list_many_script(queries);
    if !setup.is_empty() {
        script.insert_str(0, setup);
    }
    let out = run_bash_stdin(distro, &script, deadline)?;
    if !out.status.success() {
        return Err(format!(
            "wsl list_files_many {distro} exited {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(parse_list_many(
        &out.stdout,
        queries,
        String::from_utf8_lossy(&out.stderr).trim(),
    ))
}

#[cfg(all(windows, test, feature = "store"))]
pub(crate) fn list_fixture_files_many(
    distro: &str,
    home: &str,
    queries: &[(String, String)],
    deadline: crate::deadline::Deadline,
) -> Result<Vec<ListAnswer>, String> {
    let suffix = home
        .strip_prefix("/tmp/svault-host-exit-")
        .expect("isolated WSL path");
    assert!(
        !suffix.is_empty()
            && suffix
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
    );
    // Test-only HOME substitution. The production listing script and parser are unchanged.
    let setup = format!(
        "HOME=\"{home}\"\n[[ ! -L \"$HOME\" && ! -L \"$HOME/.claude\" && ! -L \"$HOME/.codex\" ]] || exit 8\n\
         read -r marker < \"$HOME/fixture-ready\" && [[ \"$marker\" = svault-host-exit-fixture-v1 ]] || exit 8\n"
    );
    list_files_many_with(distro, queries, &setup, deadline)
}

/// [`list_files_many`] 的脚本：每族先打 `B\t<序号>\0`，再是 `find -print0` 的路径，
/// 最后 `E\t<序号>\t<退出码>\0`。路径都以 `$HOME` 开头（绝对路径），不会被认成标记。
/// 目录不存在时与 [`list_files_under_home`] 一样算「问了、没有」（退出码 0）。
#[cfg(any(windows, test))]
fn list_many_script(queries: &[(String, String)]) -> String {
    let mut script = String::from("set -u\n");
    for (i, (rel, suffix)) in queries.iter().enumerate() {
        script.push_str(&format!(
            "DIR=\"$HOME/{rel}\"\nprintf 'B\\t{i}\\0'\n\
             if [ -d \"$DIR\" ]; then if find \"$DIR\" -type f -name \"{pattern}\" -print0; then rc=0; else rc=$?; fi; else rc=0; fi\n\
             printf 'E\\t{i}\\t%s\\0' \"$rc\"\n",
            rel = shell_escape(rel),
            pattern = shell_escape(&format!("*{suffix}")),
        ));
    }
    script
}

/// 解析 [`list_files_many`] 的输出。一族的 `E` 标记没出现（输出被截断）就是「没问成」，
/// 已收到的那部分路径不作数 —— 半份列表会被调用方当成「其余的文件不在了」。
#[cfg(any(windows, test))]
fn parse_list_many(bytes: &[u8], queries: &[(String, String)], stderr: &str) -> Vec<ListAnswer> {
    let mut answers: Vec<Option<ListAnswer>> = vec![None; queries.len()];
    let mut current: Option<(usize, Vec<String>)> = None;
    for record in bytes.split(|b| *b == 0) {
        let text = String::from_utf8_lossy(record);
        if let Some(idx) = text.strip_prefix("B\t") {
            current = idx.parse::<usize>().ok().map(|i| (i, Vec::new()));
        } else if let Some(rest) = text.strip_prefix("E\t") {
            let Some((idx, rc)) = rest.split_once('\t') else {
                continue;
            };
            let (Ok(idx), Some((open, paths))) = (idx.parse::<usize>(), current.take()) else {
                continue;
            };
            if idx != open || idx >= answers.len() {
                continue;
            }
            answers[idx] = Some(if rc == "0" {
                Ok(paths)
            } else {
                Err(format!("find {} exited {rc}: {stderr}", queries[idx].0))
            });
        } else if let (Some((_, paths)), Some(path)) = (current.as_mut(), nul_record_path(record)) {
            paths.push(path);
        }
    }
    answers
        .into_iter()
        .zip(queries)
        .map(|(answer, (rel, _))| {
            answer.unwrap_or_else(|| Err(format!("wsl list_files_many: no answer for {rel}")))
        })
        .collect()
}

/// 取发行版内**绝对路径**文件的 `(size, mtime_secs)`；`Ok(None)` = 文件不存在（exit 7）。
/// 供增量扫描的 `(size,mtime)` 回退检测用（对应本地 `fs::metadata`）。
#[cfg(windows)]
/// 沿 `abs_path` 的祖先链找项目根 —— **一次 `wsl.exe` 调用走完整条链**。
///
/// 返回 `Some((目录, "git" | "marker:<file>"))`，一路没找到则 `None`。
///
/// ## 🔴 为什么把循环放进 WSL 里
///
/// 从 Windows 侧逐级 `stat` 要 N 次 `wsl.exe` 调用（每次都是一次进程启动 + 跨 VM
/// 往返，实测单次约 0.1–0.3s）。一条 8 层深的路径就是 8 次 —— 而全库有 68 个
/// WSL 形式的 `project_root`。把 `while` 写进脚本，**一次调用解决一条链**。
///
/// ## 🔴 `.git` 优先，但只找**最近的那个**
///
/// 先整条链找 `.git`；找不到才回退到最近的构建 marker。这实现了 ADR-050 决定 5
/// （`.git` 优先于构建 marker），而**不引入**原 P3 那个「一路走到根会命中
/// `~/.git`（dotfiles 仓）」的风险 —— 因为路径上任何更近的 `.git` 都会先命中。
///
/// 唯一还能走到 home 的情况是「这条链上一个 `.git` 都没有」，所以脚本**显式排除
/// `$HOME` 本身**：把 home 当项目根，会让它名下每个散落目录都归到同一个「项目」。
///
/// `-e` 而不是 `-d`：子模块的 `.git` 是**文件**（`gitdir: …`），不是目录。
/// 发行版里 **Windows 盘的实际挂载表**：`(Linux 挂载点, Windows 路径)`。
///
/// 例：`[("/mnt/c", "C:\\"), ("/mnt/d", "D:\\")]`
///
/// ## 🔴 读 `mount`，不读 `wsl.conf`
///
/// 想把 `/mnt/d/proj` 换算成 `D:\proj`，需要知道「挂载点 ↔ 盘」的对应。
/// 一个自然的做法是读 `/etc/wsl.conf` 的 `[automount] root`，**而那有三个漏洞**：
///
/// 1. **配置可以不存在** —— 实测本机 `wsl.conf` 只有 `[boot] systemd=true`，
///    没有 `[automount]` 段。那时得靠「默认是 `/mnt/`」这个知识去推，而默认值
///    不是保证；
/// 2. **意图 ≠ 生效** —— 改了 `wsl.conf` 不 `wsl --shutdown` 就不生效，
///    于是配置说的和实际挂的不是一回事；
/// 3. **并非所有 `/mnt/x` 都是 Windows 盘** —— `/mnt/data` 可以是普通 Linux 挂载，
///    按盘符猜会把它误当成 `D:\`（而那个盘可能根本不存在）。
///
/// `mount` 是**运行期事实**，三个漏洞一起没有：
///
/// ```text
/// C:\ on /mnt/c type 9p (rw,noatime,aname=drvfs;path=C:\;uid=1000;…)
/// ```
///
/// 判据用 **device 形如 `<盘符>:\`**：那是 drvfs 挂载最稳的标记，且天然排除了
/// 非 Windows 挂载。`aname=drvfs` 也能用，但 WSL1/WSL2 的 fstype 不同
/// （`drvfs` vs `9p`），device 那一列两代一致。
///
/// 失败 ⇒ `Err`。调用方据此**不做映射**（那些路径照旧「说不出来」），
/// 而不是退回「猜 `/mnt/<字母>` 就是盘」。
#[cfg(windows)]
pub fn drive_mounts(
    distro: &str,
    deadline: crate::deadline::Deadline,
) -> Result<Vec<(String, String)>, String> {
    let out = run_bash_stdin(distro, "set -eu\nmount\n", deadline)?;
    if out.status.code() != Some(0) {
        return Err(format!(
            "wsl mount {distro} exited {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    let text = String::from_utf8_lossy(&out.stdout);
    let mut mounts = Vec::new();
    for line in text.lines() {
        // `<device> on <mountpoint> type <fstype> (<options>)`
        let Some((device, rest)) = line.split_once(" on ") else {
            continue;
        };
        let Some((mountpoint, _)) = rest.split_once(" type ") else {
            continue;
        };
        let device = device.trim();
        let mountpoint = mountpoint.trim();
        if !is_windows_drive_device(device) || mountpoint.is_empty() {
            continue;
        }
        mounts.push((mountpoint.to_string(), device.to_string()));
    }
    // 最长挂载点优先 —— `/mnt/c/sub` 若也是个挂载点，它比 `/mnt/c` 更精确。
    mounts.sort_by_key(|m| std::cmp::Reverse(m.0.len()));
    Ok(mounts)
}

#[cfg(not(windows))]
pub fn drive_mounts(
    _distro: &str,
    _deadline: crate::deadline::Deadline,
) -> Result<Vec<(String, String)>, String> {
    Err("wsl.exe access is only available on Windows builds".to_string())
}

/// device 是不是 Windows 盘根（`C:\` / `D:\` / 少数场景下无尾斜杠的 `C:`）。
///
/// 纯函数，好让上面那个解析在没有 WSL 的机器上也能测。
pub fn is_windows_drive_device(device: &str) -> bool {
    let b = device.as_bytes();
    match b.len() {
        2 => b[0].is_ascii_alphabetic() && b[1] == b':',
        3 => b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/'),
        _ => false,
    }
}

/// 归属脚本的构造 —— **抽出来是为了能被测到**。
///
/// 内联在 `find_project_root` 里时，「marker 列表是不是真的来自 `MARKERS`」
/// 只能靠读代码确认，而那正是它上一版硬抄一份、无人发现的原因。
fn find_project_root_script(abs_path: &str) -> String {
    let esc = shell_escape(abs_path);
    // 🔴 **marker 列表由 `MARKERS` 生成，不再手抄。**
    //
    // 这里从前硬编码着 `Cargo.toml package.json pyproject.toml go.mod .hg` ——
    // `project_root::MARKERS` 的一份副本。两份都活着的时候，往 `MARKERS` 里加一个
    // 新 marker 不会有任何东西报错：本机路径认得它，WSL 里的同一个项目认不得，
    // 症状是「同一个项目在 Windows 侧是一个根、在 WSL 侧不是」——而这正是本仓
    // 刚为「同一个项目两个身份」付过代价的形状。
    //
    // `.git` 不在这一串里：它由下面**第一遍**单独走（优先级高于所有 marker，
    // 且 `-e` 要覆盖子模块那种 `.git` 是文件的情形）。
    let markers = crate::project_root::MARKERS
        .iter()
        .filter(|m| **m != ".git")
        .map(|m| shell_escape(m))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        r#"set -eu
D="{esc}"
[ -n "$D" ] || exit 7
# 第一遍：最近的 .git（-e：子模块的 .git 是文件）
P="$D"
while [ "$P" != "/" ] && [ -n "$P" ]; do
  if [ "$P" != "$HOME" ] && [ -e "$P/.git" ]; then
    printf 'git	%s
' "$P"
    exit 0
  fi
  P=$(dirname "$P")
done
# 第二遍：最近的构建 marker（顺序即优先级，列表由 `project_root::MARKERS` 生成）
P="$D"
while [ "$P" != "/" ] && [ -n "$P" ]; do
  for M in {markers}; do
    if [ "$P" != "$HOME" ] && [ -e "$P/$M" ]; then
      printf 'marker:%s	%s
' "$M" "$P"
      exit 0
    fi
  done
  P=$(dirname "$P")
done
exit 7
"#
    )
}

#[cfg(windows)]
pub fn find_project_root(
    distro: &str,
    abs_path: &str,
    deadline: crate::deadline::Deadline,
) -> Result<Option<(String, String)>, String> {
    let script = find_project_root_script(abs_path);
    let out = run_bash_stdin(distro, &script, deadline)?;
    match out.status.code() {
        Some(0) => {
            let text = String::from_utf8_lossy(&out.stdout);
            let line = text.trim();
            let (kind, dir) = line.split_once('\t').ok_or_else(|| {
                format!("wsl find_project_root {distro}:{abs_path} bad output: {line:?}")
            })?;
            Ok(Some((dir.to_string(), kind.to_string())))
        }
        // 7 = 这条链上没有项目根。**不是错误** —— 归属会据此报 Unattributed。
        Some(7) => Ok(None),
        other => Err(format!(
            "wsl find_project_root {distro}:{abs_path} exited {other:?}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
    }
}

#[cfg(windows)]
pub fn stat(
    distro: &str,
    abs_path: &str,
    deadline: crate::deadline::Deadline,
) -> Result<Option<(u64, i64)>, String> {
    let esc = shell_escape(abs_path);
    let script = format!(
        "set -eu\nF=\"{esc}\"\n[ -f \"$F\" ] || exit 7\nprintf '%s\\t%s\\n' \"$(stat -c %Y \"$F\")\" \"$(stat -c %s \"$F\")\"\n"
    );
    let out = run_bash_stdin(distro, &script, deadline)?;
    match out.status.code() {
        Some(0) => {
            let text = String::from_utf8_lossy(&out.stdout);
            let line = text.trim();
            let (m, s) = line
                .split_once('\t')
                .ok_or_else(|| format!("wsl stat {distro}:{abs_path} bad output: {line:?}"))?;
            let mtime = m
                .trim()
                .parse::<i64>()
                .map_err(|e| format!("wsl stat bad mtime {m:?}: {e}"))?;
            let size = s
                .trim()
                .parse::<u64>()
                .map_err(|e| format!("wsl stat bad size {s:?}: {e}"))?;
            Ok(Some((size, mtime)))
        }
        Some(7) => Ok(None),
        Some(code) => Err(format!(
            "wsl stat {distro}:{abs_path} exited {code}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        None => Err(format!("wsl stat {distro}:{abs_path} terminated by signal")),
    }
}

/// [`stat_many`] 对一条路径的答案，与 [`stat`] 同语义：`Ok(Some((size, mtime)))` 有，
/// `Ok(None)` 确认不是普通文件（含不存在），`Err` 这一条没问成 —— 调用方退回单独问。
pub type StatAnswer = Result<Option<(u64, i64)>, String>;

/// 一次 `wsl.exe` 问完一批文件的 `(size, mtime)`。
///
/// 增量扫描里没变化的文件只需要这个；逐个问时每个文件一次 `wsl.exe`（QuotaBar 实测一轮
/// 354 个约 50 s）。每条请求的路径都有答案；整批没问成（进程起不来、超时）返回外层 `Err`。
/// 用 GNU `stat --printf`；发行版里没有它时这一批全是 `Err`，调用方逐个问，与以前一样。
#[cfg(windows)]
pub fn stat_many(
    distro: &str,
    paths: &[String],
    deadline: crate::deadline::Deadline,
) -> Result<std::collections::HashMap<String, StatAnswer>, String> {
    if paths.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let mut script = String::from("A=()\n");
    for path in paths {
        let esc = shell_escape(path);
        script.push_str(&format!(
            "if [ -f \"{esc}\" ]; then A+=(\"{esc}\"); else printf 'M\\t%s\\0' \"{esc}\"; fi\n"
        ));
    }
    script.push_str(
        "[ ${#A[@]} -eq 0 ] || stat --printf 'S\\t%Y\\t%s\\t%n\\0' -- \"${A[@]}\" || true\n",
    );
    let out = run_bash_stdin(distro, &script, deadline)?;
    if !out.status.success() {
        return Err(format!(
            "wsl stat_many {distro} exited {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(parse_stat_many(&out.stdout, paths))
}

/// 解析 [`stat_many`] 的输出：`M\t<路径>\0` = 不是普通文件，`S\t<mtime>\t<size>\t<路径>\0` = 有。
/// 请求了却没出现在输出里的路径（`[ -f ]` 之后被删、`stat` 不支持 `--printf`）是「没问成」。
#[cfg(any(windows, test))]
fn parse_stat_many(
    bytes: &[u8],
    requested: &[String],
) -> std::collections::HashMap<String, StatAnswer> {
    let mut answers = std::collections::HashMap::new();
    for record in bytes.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let text = String::from_utf8_lossy(record);
        if let Some(path) = text.strip_prefix("M\t") {
            answers.insert(path.to_string(), Ok(None));
        } else if let Some(rest) = text.strip_prefix("S\t") {
            let mut parts = rest.splitn(3, '\t');
            let (Some(m), Some(sz), Some(path)) = (parts.next(), parts.next(), parts.next()) else {
                continue;
            };
            let answer = match (m.parse::<i64>(), sz.parse::<u64>()) {
                (Ok(mtime), Ok(size)) => Ok(Some((size, mtime))),
                _ => Err(format!("wsl stat_many bad record: {text:?}")),
            };
            answers.insert(path.to_string(), answer);
        }
    }
    requested
        .iter()
        .map(|p| {
            let answer = answers
                .remove(p)
                .unwrap_or_else(|| Err(format!("wsl stat_many: no answer for {p}")));
            (p.clone(), answer)
        })
        .collect()
}

/// 一个文件的身份：内容改写、原子替换（写临时文件再换名进来）都会更新 `ctime`，所以三项都没变
/// 就当内容没变。按它缓存从内容算出来的东西（压缩件解压后的长度）。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileIdentity {
    pub size: u64,
    pub mtime: i64,
    pub ctime: i64,
}

/// [`identify_many`] 对一条路径的答案，语义同 [`StatAnswer`]。
pub type IdentityAnswer = Result<Option<FileIdentity>, String>;

/// 同 [`stat_many`]，另带 `ctime`：一次 `wsl.exe` 问完一批文件的 [`FileIdentity`]。
#[cfg(windows)]
pub fn identify_many(
    distro: &str,
    paths: &[String],
    deadline: crate::deadline::Deadline,
) -> Result<std::collections::HashMap<String, IdentityAnswer>, String> {
    if paths.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let mut script = String::from("A=()\n");
    for path in paths {
        let esc = shell_escape(path);
        script.push_str(&format!(
            "if [ -f \"{esc}\" ]; then A+=(\"{esc}\"); else printf 'M\\t%s\\0' \"{esc}\"; fi\n"
        ));
    }
    script.push_str(
        "[ ${#A[@]} -eq 0 ] || stat --printf 'S\\t%Y\\t%Z\\t%s\\t%n\\0' -- \"${A[@]}\" || true\n",
    );
    let out = run_bash_stdin(distro, &script, deadline)?;
    if !out.status.success() {
        return Err(format!(
            "wsl identify_many {distro} exited {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(parse_identify_many(&out.stdout, paths))
}

/// 解析 [`identify_many`] 的输出：`M\t<路径>\0` = 不是普通文件，`S\t<mtime>\t<ctime>\t<size>\t<路径>\0` = 有。
/// 请求了却没出现在输出里的路径是「没问成」。
#[cfg(any(windows, test))]
fn parse_identify_many(
    bytes: &[u8],
    requested: &[String],
) -> std::collections::HashMap<String, IdentityAnswer> {
    let mut answers = std::collections::HashMap::new();
    for record in bytes.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let text = String::from_utf8_lossy(record);
        if let Some(path) = text.strip_prefix("M\t") {
            answers.insert(path.to_string(), Ok(None));
        } else if let Some(rest) = text.strip_prefix("S\t") {
            let mut parts = rest.splitn(4, '\t');
            let (Some(m), Some(c), Some(sz), Some(path)) =
                (parts.next(), parts.next(), parts.next(), parts.next())
            else {
                continue;
            };
            let answer = match (m.parse::<i64>(), c.parse::<i64>(), sz.parse::<u64>()) {
                (Ok(mtime), Ok(ctime), Ok(size)) => Ok(Some(FileIdentity { size, mtime, ctime })),
                _ => Err(format!("wsl identify_many bad record: {text:?}")),
            };
            answers.insert(path.to_string(), answer);
        }
    }
    requested
        .iter()
        .map(|p| {
            let answer = answers
                .remove(p)
                .unwrap_or_else(|| Err(format!("wsl identify_many: no answer for {p}")));
            (p.clone(), answer)
        })
        .collect()
}

/// [`read_many`] 读到的一个文件：全文与读它那一刻的 mtime。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileRead {
    pub bytes: Vec<u8>,
    pub mtime: i64,
}

/// [`read_many`] 对一条路径的答案：`Ok(Some)` 读到了，`Ok(None)` 确认不是普通文件（含不存在），
/// `Err` 这一条没在批里读（超过上限、读失败）—— 调用方退回单独读。
pub type ReadAnswer = Result<Option<FileRead>, String>;

/// 单个文件超过它就不在批里读，留给调用方单独读。
pub const READ_MANY_MAX_EACH: u64 = 8 * 1024 * 1024;
/// 一批累计超过它，余下的文件不在批里读。
pub const READ_MANY_MAX_TOTAL: u64 = 32 * 1024 * 1024;

/// 一次 `wsl.exe` 读完一批文件的全文与 mtime。
///
/// 快照文件每轮都要整份读来比对内容；逐个读时每个文件一次 `wsl.exe`（本机实测 319 个约
/// 60 s）。内容经 `base64` 传回，文件里的任意字节都不会打乱分隔。每条请求的路径都有答案；
/// 整批没读成返回外层 `Err`。
#[cfg(windows)]
pub fn read_many(
    distro: &str,
    paths: &[String],
    deadline: crate::deadline::Deadline,
) -> Result<std::collections::HashMap<String, ReadAnswer>, String> {
    if paths.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let mut script = String::from("T=0\n");
    for path in paths {
        let esc = shell_escape(path);
        script.push_str(&format!(
            "F=\"{esc}\"\n\
             if [ ! -f \"$F\" ]; then printf 'M\\t%s\\0' \"$F\"\n\
             elif set -- $(stat -c '%s %Y' -- \"$F\" 2>/dev/null) && [ -n \"${{2:-}}\" ]; then\n\
             T=$((T + $1))\n\
             if [ \"$1\" -gt {READ_MANY_MAX_EACH} ] || [ \"$T\" -gt {READ_MANY_MAX_TOTAL} ]; then printf 'B\\t%s\\0' \"$F\"\n\
             else printf 'F\\t%s\\t%s\\t' \"$2\" \"$F\"; base64 -w0 -- \"$F\" || printf '!'; printf '\\0'; fi\n\
             fi\n"
        ));
    }
    let out = run_bash_stdin(distro, &script, deadline)?;
    if !out.status.success() {
        return Err(format!(
            "wsl read_many {distro} exited {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    Ok(parse_read_many(&out.stdout, paths))
}

/// 解析 [`read_many`] 的输出：`M\t<路径>\0` 不是普通文件，`B\t<路径>\0` 超过上限，
/// `F\t<mtime>\t<路径>\t<base64>\0` 读到了。路径里带制表符也认得出（mtime 在前、base64 在后）。
#[cfg(any(windows, test))]
fn parse_read_many(
    bytes: &[u8],
    requested: &[String],
) -> std::collections::HashMap<String, ReadAnswer> {
    use base64::Engine;
    let mut answers = std::collections::HashMap::new();
    for record in bytes.split(|b| *b == 0).filter(|r| !r.is_empty()) {
        let text = String::from_utf8_lossy(record);
        if let Some(path) = text.strip_prefix("M\t") {
            answers.insert(path.to_string(), Ok(None));
        } else if let Some(path) = text.strip_prefix("B\t") {
            answers.insert(
                path.to_string(),
                Err("larger than the batch read limit".to_string()),
            );
        } else if let Some(rest) = text.strip_prefix("F\t") {
            let Some((mtime, rest)) = rest.split_once('\t') else {
                continue;
            };
            let Some((path, encoded)) = rest.rsplit_once('\t') else {
                continue;
            };
            let answer = match (
                mtime.parse::<i64>(),
                base64::engine::general_purpose::STANDARD.decode(encoded),
            ) {
                (Ok(mtime), Ok(bytes)) => Ok(Some(FileRead { bytes, mtime })),
                _ => Err(format!("wsl read_many {path}: bad record")),
            };
            answers.insert(path.to_string(), answer);
        }
    }
    requested
        .iter()
        .map(|p| {
            let answer = answers
                .remove(p)
                .unwrap_or_else(|| Err(format!("wsl read_many: no answer for {p}")));
            (p.clone(), answer)
        })
        .collect()
}

/// 发行版内一条路径上**有什么东西**。
///
/// 🔴 **与 [`stat`] 的分工是「问什么」，不是「怎么问」。** 那个问 `[ -f ]` ——
/// 它要的是 mtime/size，而这两样只对普通文件有意义。拿它去答「这里有没有目录」，
/// **每一个目录都会被报成「不存在」**：`WslBackend` 的文档从第一天就写着这条边界
/// （「要问『这里有没有目录』的调用方必须先扩访问桥」），本函数就是它说的那次扩。
///
/// `[ -L ]` 那一支不能省：一个**断掉的**符号链接下 `[ -e ]` 为假，而那条路径上
/// 确实有东西。把它报成「没有」，就又造了一个「没问成长得像这里是空的」。
///
/// 退出码即三态：`0` = 有（stdout 是 `dir` / `file` / `other`），`7` = 确认没有，
/// 其余 = 没问成。**「没问成」绝不折进「没有」。**
#[cfg(windows)]
pub fn stat_kind(
    distro: &str,
    abs_path: &str,
    deadline: crate::deadline::Deadline,
) -> Result<Option<PathKind>, String> {
    let esc = shell_escape(abs_path);
    let script = format!(
        "set -eu\nF=\"{esc}\"\n\
         if [ -d \"$F\" ]; then printf 'dir\\n'\n\
         elif [ -f \"$F\" ]; then printf 'file\\n'\n\
         elif [ -e \"$F\" ] || [ -L \"$F\" ]; then printf 'other\\n'\n\
         else exit 7\n\
         fi\n"
    );
    let out = run_bash_stdin(distro, &script, deadline)?;
    match out.status.code() {
        Some(0) => {
            let text = String::from_utf8_lossy(&out.stdout);
            match text.trim() {
                "dir" => Ok(Some(PathKind::Dir)),
                "file" => Ok(Some(PathKind::File)),
                "other" => Ok(Some(PathKind::Other)),
                // 认不出来的输出不是「没有」—— 脚本被谁改坏了也是「没问成」。
                other => Err(format!(
                    "wsl stat_kind {distro}:{abs_path} bad output: {other:?}"
                )),
            }
        }
        Some(7) => Ok(None),
        Some(code) => Err(format!(
            "wsl stat_kind {distro}:{abs_path} exited {code}: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        )),
        None => Err(format!(
            "wsl stat_kind {distro}:{abs_path} terminated by signal"
        )),
    }
}

/// [`stat_kind`] 的答案。**不是** `probe::FileKind` —— 本模块在它下面一层
/// （`probe.rs` 调用 `wsl.rs`，反向依赖会成环），翻译由 `probe.rs` 做。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PathKind {
    Dir,
    File,
    /// 符号链接（含指向宿主看不见处的、以及断掉的）、设备文件、FIFO……
    Other,
}

/// 身份预取批内联带回的单文件字节上限（1 MiB）。
///
/// `.git` 指针、`commondir` 与 `.git/config` 正常只有数十字节到数 KiB；
/// 超过上限只返回存在性与类型，读取按需回落到单件调用。
pub const GIT_PROBE_TEXT_MAX: u64 = 1024 * 1024;

/// 预取脚本在发行版内解码展开下一跳（`.git` 指针 / `commondir`）的字节上限（64 KiB）。
#[cfg(any(windows, test))]
const GIT_REF_EXPAND_MAX: u64 = 64 * 1024;

/// [`probe_git_roots`] 对单条候选路径的正文预取状态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitTextProbe {
    /// 未请求正文（如仅需存在性的项目根），或超过 [`GIT_PROBE_TEXT_MAX`] 留给单件读。
    NotPrefetched,
    /// 已从同一打开的普通文件描述符读出原始字节（调用方在需要文本时核 UTF-8）。
    Bytes(Vec<u8>),
    /// 路径是普通文件，但打开或读取失败（权限拒绝、中途不再是普通文件、I/O 错误）。
    ReadFailed(String),
}

/// [`probe_git_roots`] 对单条候选路径的探测快照 —— 三态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GitPathProbe {
    /// 路径存在：附带类型与可选的正文预取结果。
    Present { kind: PathKind, text: GitTextProbe },
    /// 确认不存在（`No such file or directory` / `Not a directory` 且非断链）。
    Absent,
    /// 没问成（权限拒绝、符号链接环、I/O 错误等）。
    Unknown(String),
}

/// [`probe_git_roots`] 对一批根返回的快照（或发行版级桥错误）。
pub type GitRootsSnapshot = Result<std::collections::HashMap<String, GitPathProbe>, String>;

/// 一次 `wsl.exe` 预取一个或多个项目根在发行版内的 git 身份相关路径状态与小文本。
///
/// 只收集路径事实（`<root>`、`<root>/.git`、以及 `.git` 文件展开出的 `commondir` / `config`
/// 候选），不做身份判决 —— 判决仍由 `identity.rs` 的唯一规则在内存快照上完成。
/// 单条路径的权限错误或读取失败记入对应条目，不中断同批其余根；外层 `Err` 仅表示桥进程失败、
/// 预算耗尽或线协议损坏。
#[cfg(windows)]
pub fn probe_git_roots(
    distro: &str,
    roots: &[String],
    deadline: crate::deadline::Deadline,
) -> GitRootsSnapshot {
    let script = probe_git_roots_script(roots);
    if script.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let out = run_bash_stdin(distro, &script, deadline)?;
    if !out.status.success() {
        return Err(format!(
            "wsl probe_git_roots {distro} exited {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    parse_probe_git_roots(&out.stdout)
}

#[cfg(any(windows, test))]
fn probe_git_roots_script(roots: &[String]) -> String {
    let deduped: std::collections::BTreeSet<&str> = roots
        .iter()
        .map(|r| r.trim_end_matches('/'))
        .filter(|r| !r.is_empty() && r.starts_with('/'))
        .collect();
    if deduped.is_empty() {
        return String::new();
    }
    let read_cap = GIT_PROBE_TEXT_MAX + 3;
    let b64_cap = GIT_PROBE_TEXT_MAX.div_ceil(3) * 4;
    let ref_b64_cap = GIT_REF_EXPAND_MAX.div_ceil(3) * 4;
    let mut script = format!(
        r#"LC_ALL=C
set -u

trim_ws() {{
    local s="$1"
    s="${{s#"${{s%%[![:space:]]*}}"}}"
    s="${{s%"${{s##*[![:space:]]}}"}}"
    TRIMMED="$s"
}}

strip_trailing_slashes() {{
    local s="$1"
    while [ "$s" != "/" ] && [ "${{s%/}}" != "$s" ]; do
        s="${{s%/}}"
    done
    STRIPPED="$s"
}}

join_ref() {{
    local base="$1" raw="$2"
    raw="${{raw//\\//}}"
    if [ -z "$raw" ]; then
        JOINED="$base"
    elif [ "${{raw#/}}" != "$raw" ] || [[ "$raw" == [A-Za-z]:/* ]] || [[ "$raw" == [A-Za-z]: ]]; then
        JOINED="$raw"
    else
        strip_trailing_slashes "$base"
        if [ "$STRIPPED" = "/" ]; then
            JOINED="/$raw"
        else
            JOINED="$STRIPPED/$raw"
        fi
    fi
}}

join_child() {{
    strip_trailing_slashes "$1"
    if [ "$STRIPPED" = "/" ]; then
        JOINED="/$2"
    else
        JOINED="$STRIPPED/$2"
    fi
}}

find_gitdir_line() {{
    FOUND_GITDIR=0
    GITDIR_VAL=""
    local text="$1" line=""
    while IFS= read -r line || [ -n "$line" ]; do
        trim_ws "$line"
        case "$TRIMMED" in
            gitdir:*)
                trim_ws "${{TRIMMED#gitdir:}}"
                FOUND_GITDIR=1
                GITDIR_VAL="$TRIMMED"
                return 0
                ;;
        esac
    done <<< "$text"
}}

capture_regular_b64() (
    set -o pipefail
    exec 3<"$1"
    if [ ! -f /proc/self/fd/3 ]; then
        printf 'opened file is no longer regular\n' >&2
        exit 1
    fi
    head -c {read_cap} <&3 | base64 | tr -d '\r\n'
)

probe_one() {{
    local p="$1" want="$2" out="" detail="" sp=""
    LAST_KIND=""
    LAST_TEXT_OK="0"
    LAST_TEXT=""
    if [ -d "$p" ]; then
        LAST_KIND="D"
        printf 'D\0%s\0\0' "$p"
        return 0
    fi
    if [ -f "$p" ]; then
        LAST_KIND="F"
        if [ "$want" = "0" ]; then
            printf 'P\0%s\0\0' "$p"
            return 0
        fi
        if out=$(capture_regular_b64 "$p" 2>&1); then
            if [ "${{#out}}" -gt {b64_cap} ]; then
                printf 'P\0%s\0\0' "$p"
            else
                printf 'F\0%s\0%s\0' "$p" "$out"
                if [ "$want" = "2" ] && [ "${{#out}}" -le {ref_b64_cap} ]; then
                    LAST_TEXT_OK="1"
                    LAST_TEXT=$(printf '%s' "$out" | base64 -d 2>/dev/null | tr -d '\0' || true)
                fi
            fi
        else
            out=${{out//$'\n'/ }}
            printf 'X\0%s\0%s\0' "$p" "$out"
        fi
        return 0
    fi
    if [ -e "$p" ]; then
        LAST_KIND="O"
        printf 'O\0%s\0\0' "$p"
        return 0
    fi
    case "$p" in
        /*) sp="$p" ;;
        *) sp="./$p" ;;
    esac
    if detail=$(stat -L "$sp" 2>&1); then
        if [ -d "$p" ]; then
            LAST_KIND="D"
            printf 'D\0%s\0\0' "$p"
        elif [ -f "$p" ]; then
            LAST_KIND="F"
            printf 'P\0%s\0\0' "$p"
        else
            LAST_KIND="O"
            printf 'O\0%s\0\0' "$p"
        fi
        return 0
    fi
    case "$detail" in
        *': No such file or directory'|*': Not a directory')
            if [ -L "$p" ]; then
                LAST_KIND="O"
                printf 'O\0%s\0\0' "$p"
            else
                LAST_KIND="M"
                printf 'M\0%s\0\0' "$p"
            fi
            ;;
        *)
            LAST_KIND="U"
            detail=${{detail//$'\n'/ }}
            printf 'U\0%s\0%s\0' "$p" "$detail"
            ;;
    esac
}}

probe_root() {{
    local base="$1"
    strip_trailing_slashes "$base"
    base="$STRIPPED"
    [ -n "$base" ] && [ "$base" != "/" ] || return 0

    local dot_git="$base/.git"
    probe_one "$dot_git" 2
    case "$LAST_KIND" in
        D)
            probe_one "$dot_git/config" 1
            ;;
        M|O)
            probe_one "$base" 0
            ;;
        F)
            if [ "$LAST_TEXT_OK" = "1" ]; then
                find_gitdir_line "$LAST_TEXT"
                if [ "$FOUND_GITDIR" = "1" ]; then
                    join_ref "$base" "$GITDIR_VAL"
                    local gitdir="$JOINED"
                    join_child "$gitdir" "commondir"
                    local commondir_path="$JOINED"
                    probe_one "$commondir_path" 2
                    case "$LAST_KIND" in
                        M)
                            join_child "$gitdir" "config"
                            probe_one "$JOINED" 1
                            ;;
                        F)
                            if [ "$LAST_TEXT_OK" = "1" ]; then
                                trim_ws "$LAST_TEXT"
                                join_ref "$gitdir" "$TRIMMED"
                                join_child "$JOINED" "config"
                                probe_one "$JOINED" 1
                            fi
                            ;;
                        D|O)
                            probe_one "$base" 0
                            ;;
                    esac
                else
                    probe_one "$base" 0
                fi
            fi
            ;;
    esac
}}
"#
    );
    for root in deduped {
        script.push_str(&format!("probe_root \"{}\"\n", shell_escape(root)));
    }
    script
}

/// 解析 [`probe_git_roots`] 的 `<tag>\0<path>\0<payload>\0` 帧流。
#[cfg(any(windows, test))]
fn parse_probe_git_roots(bytes: &[u8]) -> GitRootsSnapshot {
    use base64::Engine;
    if bytes.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    if bytes.last() != Some(&0) {
        return Err("wsl probe_git_roots: unterminated stream".to_string());
    }
    let fields: Vec<&[u8]> = bytes[..bytes.len() - 1].split(|b| *b == 0).collect();
    let chunks = fields.chunks_exact(3);
    if !chunks.remainder().is_empty() {
        return Err(format!(
            "wsl probe_git_roots: malformed stream ({} fields, expected multiple of 3)",
            fields.len()
        ));
    }
    let mut out = std::collections::HashMap::with_capacity(chunks.len());
    for chunk in chunks {
        let tag = std::str::from_utf8(chunk[0])
            .map_err(|_| "wsl probe_git_roots: non-UTF-8 record tag".to_string())?;
        let Ok(path) = std::str::from_utf8(chunk[1]) else {
            // 候选路径若由非 UTF-8 `gitdir:` 派生，Rust `Path`/`to_linux` 不会按原始非 UTF-8 键命中；
            // 跳过该派生条目，交由按需回落报告 UTF-8 错误。
            if tag == "D"
                || tag == "O"
                || tag == "M"
                || tag == "P"
                || tag == "F"
                || tag == "U"
                || tag == "X"
            {
                continue;
            }
            return Err(format!("wsl probe_git_roots: unknown record tag {tag:?}"));
        };
        let entry = match tag {
            "D" if chunk[2].is_empty() => GitPathProbe::Present {
                kind: PathKind::Dir,
                text: GitTextProbe::NotPrefetched,
            },
            "O" if chunk[2].is_empty() => GitPathProbe::Present {
                kind: PathKind::Other,
                text: GitTextProbe::NotPrefetched,
            },
            "M" if chunk[2].is_empty() => GitPathProbe::Absent,
            "P" if chunk[2].is_empty() => GitPathProbe::Present {
                kind: PathKind::File,
                text: GitTextProbe::NotPrefetched,
            },
            "F" => {
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(chunk[2])
                    .map_err(|e| format!("wsl probe_git_roots {path}: bad base64: {e}"))?;
                let text = if decoded.len() as u64 > GIT_PROBE_TEXT_MAX {
                    GitTextProbe::NotPrefetched
                } else {
                    GitTextProbe::Bytes(decoded)
                };
                GitPathProbe::Present {
                    kind: PathKind::File,
                    text,
                }
            }
            "U" => {
                let detail = String::from_utf8_lossy(chunk[2]).trim().to_string();
                GitPathProbe::Unknown(if detail.is_empty() {
                    "wsl probe_git_roots: unknown stat error".to_string()
                } else {
                    detail
                })
            }
            "X" => {
                let detail = String::from_utf8_lossy(chunk[2]).trim().to_string();
                GitPathProbe::Present {
                    kind: PathKind::File,
                    text: GitTextProbe::ReadFailed(if detail.is_empty() {
                        "wsl probe_git_roots: read failed".to_string()
                    } else {
                        detail
                    }),
                }
            }
            _ => {
                return Err(format!(
                    "wsl probe_git_roots: malformed record tag={tag:?} path={path:?}"
                ))
            }
        };
        out.insert(path.to_string(), entry);
    }
    Ok(out)
}

// 🔴 **非 Windows 的桩曾经是「第二份签名」，而开发机永远不编译它**
// （2026-08-14 CI 实测：`stat` 的真实现丢了 `#[cfg(windows)]` ⇒ 与桩重复定义；
// `list_distros` / `find_project_root` 的桩少了 `deadline` 参数 —— 三处都是加参数时
// 只改了看得见的那一半）。这与本仓反复栽的「两份实现只跑一份」同族，只是这次
// **那一份连编译都没编译过**。
//
// 现在桩由 `stub_on_non_windows!` 生成：**签名只写一次**，真实现与桩共用同一行 ——
// 漂移在类型上表达不出来。要加参数就得改那一行，两边同时跟着走。
#[cfg(not(windows))]
macro_rules! stub_on_non_windows {
    ($( $(#[$m:meta])* pub fn $name:ident ( $($arg:ident : $ty:ty),* $(,)? ) -> $ret:ty ; )+) => {
        $(
            $(#[$m])*
            pub fn $name($($arg : $ty),*) -> $ret {
                $( let _ = $arg; )*
                Err("wsl.exe access is only available on Windows builds".to_string())
            }
        )+
    };
}

#[cfg(not(windows))]
stub_on_non_windows! {
    pub fn list_jsonl_under_home(
        distro: &str,
        rel_subpath: &str,
        deadline: crate::deadline::Deadline,
    ) -> Result<Vec<String>, String>;

    pub fn list_files_under_home(
        distro: &str,
        rel_subpath: &str,
        suffix: &str,
        deadline: crate::deadline::Deadline,
    ) -> Result<Vec<String>, String>;

    pub fn list_files_many(
        distro: &str,
        queries: &[(String, String)],
        deadline: crate::deadline::Deadline,
    ) -> Result<Vec<ListAnswer>, String>;

    pub fn home_of(
        distro: &str,
        deadline: crate::deadline::Deadline,
    ) -> Result<String, String>;

    pub fn stat(
        distro: &str,
        abs_path: &str,
        deadline: crate::deadline::Deadline,
    ) -> Result<Option<(u64, i64)>, String>;

    pub fn stat_kind(
        distro: &str,
        abs_path: &str,
        deadline: crate::deadline::Deadline,
    ) -> Result<Option<PathKind>, String>;

    pub fn probe_git_roots(
        distro: &str,
        roots: &[String],
        deadline: crate::deadline::Deadline,
    ) -> GitRootsSnapshot;

    pub fn stat_many(
        distro: &str,
        paths: &[String],
        deadline: crate::deadline::Deadline,
    ) -> Result<std::collections::HashMap<String, StatAnswer>, String>;

    pub fn identify_many(
        distro: &str,
        paths: &[String],
        deadline: crate::deadline::Deadline,
    ) -> Result<std::collections::HashMap<String, IdentityAnswer>, String>;

    pub fn read_many(
        distro: &str,
        paths: &[String],
        deadline: crate::deadline::Deadline,
    ) -> Result<std::collections::HashMap<String, ReadAnswer>, String>;

    pub fn find_project_root(
        distro: &str,
        abs_path: &str,
        deadline: crate::deadline::Deadline,
    ) -> Result<Option<(String, String)>, String>;

    pub fn read_whole(
        distro: &str,
        abs_path: &str,
        deadline: crate::deadline::Deadline,
    ) -> Result<Option<FileRead>, String>;

    pub fn read_range(
        distro: &str,
        abs_path: &str,
        start: u64,
        end: u64,
        deadline: crate::deadline::Deadline,
    ) -> Result<Vec<u8>, String>;

    pub fn read_file_at(
        distro: &str,
        abs_path: &str,
        deadline: crate::deadline::Deadline,
    ) -> Result<Option<String>, String>;

    pub fn existing_files(
        distro: &str,
        paths: &[String],
    ) -> Result<std::collections::HashSet<String>, String>;
}

/// 读发行版内一个文件的全部字节与 mtime。`Ok(None)` = 不是普通文件（含不存在）。
///
/// 一次 `wsl.exe` 返回短元数据头与原始字节，不受批读上限限制，也不用 base64。
/// 元数据与内容取自同一打开的描述符；普通非零长度文件只读 stat 时的长度，追加留给下一轮。
/// 零长度文件及 procfs/sysfs 读到 EOF：这些虚拟文件的 stat 长度可能为零或大于实际内容。
/// 退出失败、坏头、短读均为 `Err`，不能把没读成当作不存在或推进到未读的偏移。
#[cfg(windows)]
pub fn read_whole(
    distro: &str,
    abs_path: &str,
    deadline: crate::deadline::Deadline,
) -> Result<Option<FileRead>, String> {
    let out = run_bash_stdin(distro, &read_whole_script(abs_path), deadline)?;
    if out.status.code() == Some(7) && out.stdout.is_empty() {
        return Ok(None);
    }
    if !out.status.success() {
        return Err(format!(
            "wsl read_whole {distro}:{abs_path} exited {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    parse_read_whole(out.stdout).map(Some)
}

#[cfg(any(windows, test))]
fn read_whole_script(abs_path: &str) -> String {
    let esc = shell_escape(abs_path);
    format!(
        r#"set -eu
p="{esc}"
if [ ! -f "$p" ]; then
    if detail=$(LC_ALL=C stat -L -- "$p" 2>&1); then
        exit 7
    else
        case "$detail" in
            *': No such file or directory'|*': Not a directory') exit 7 ;;
            *) printf '%s\n' "$detail" >&2; exit 1 ;;
        esac
    fi
fi
exec 3<"$p"
# 路径检查后仍可能被替换；只读取已打开描述符指向的普通文件。
if [ ! -f /proc/self/fd/3 ]; then
    printf 'wsl read_whole: opened file is no longer regular\n' >&2
    exit 1
fi
meta=$(stat -L --printf '%s\t%Y' -- /proc/self/fd/3)
fs=$(stat -f -L --printf '%T' -- /proc/self/fd/3)
case "$fs:${{meta%%$'\t'*}}" in
    proc:*|sysfs:*|*:0)
        # 这些长度不是精确字节数；协议明确标作未知长度流。
        printf 'Z\t0\t%s\n' "${{meta#*$'\t'}}"
        cat <&3
        ;;
    *)
        printf 'F\t%s\n' "$meta"
        head -c "${{meta%%$'\t'*}}" <&3
        ;;
esac
"#
    )
}

/// 头与正文只按第一个换行切开，正文中的 NUL、换行和非 UTF-8 字节不参与解析。
#[cfg(any(windows, test))]
fn parse_read_whole(mut bytes: Vec<u8>) -> Result<FileRead, String> {
    let end = bytes
        .iter()
        .position(|b| *b == b'\n')
        .ok_or("wsl read_whole: missing header")?;
    let header =
        std::str::from_utf8(&bytes[..end]).map_err(|_| "wsl read_whole: non-UTF-8 header")?;
    let mut parts = header.split('\t');
    let (Some(kind @ ("F" | "Z")), Some(size), Some(mtime), None) =
        (parts.next(), parts.next(), parts.next(), parts.next())
    else {
        return Err("wsl read_whole: malformed header".into());
    };
    let size = size
        .parse::<u64>()
        .map_err(|_| "wsl read_whole: invalid size")?;
    let mtime = mtime
        .parse::<i64>()
        .map_err(|_| "wsl read_whole: invalid mtime")?;
    let got = bytes.len() - end - 1;
    // Z 显式表示实际流长度未知（零长度或虚拟文件），协议声明必须归零。
    if (kind == "Z" && size != 0) || (kind == "F" && got as u64 != size) {
        return Err(format!(
            "wsl read_whole: length mismatch: got {got} want {size} (truncated/rotated?)"
        ));
    }
    bytes.drain(..=end);
    Ok(FileRead { bytes, mtime })
}

/// 读发行版内绝对路径文件的字节区间 `[start, end)`（对应本地 `read_range`/`Seek`）。
///
/// `tail -c +K`（1-indexed）取 `[start, EOF)`，再 `head -c (end-start)` 截到 `end`——
/// append-only 文件下即精确 `[start, end)`。`end <= start` 直接空。
#[cfg(windows)]
pub fn read_range(
    distro: &str,
    abs_path: &str,
    start: u64,
    end: u64,
    deadline: crate::deadline::Deadline,
) -> Result<Vec<u8>, String> {
    if end <= start {
        return Ok(Vec::new());
    }
    let esc = shell_escape(abs_path);
    let from = start + 1; // tail -c + 是 1-indexed
    let take = end - start;
    let script = format!("set -eu\ntail -c +{from} \"{esc}\" | head -c {take}\n");
    let out = run_bash_stdin(distro, &script, deadline)?;
    if !out.status.success() {
        return Err(format!(
            "wsl read_range {distro}:{abs_path} exited {:?}: {}",
            out.status.code(),
            String::from_utf8_lossy(&out.stderr).trim()
        ));
    }
    // 必须拿到恰好 `take` 字节，与本地 `read_exact` 同语义：若文件在 stat 与读取之间被
    // 截断/轮转、或 start 已越过新 EOF，`tail|head` 仍会成功退出但少返回字节——直接返回
    // 短读则上层会按**旧 size** 推进 safe_offset 而跳过数据。故短读即 Err，让上层不前进、
    // 下轮重 stat 检测回退、从头重读。
    let got = out.stdout.len() as u64;
    if got != take {
        return Err(format!(
            "wsl read_range {distro}:{abs_path} short read: got {got} want {take} (truncated/rotated between stat and read?)"
        ));
    }
    Ok(out.stdout)
}

/// 读发行版内**绝对路径**文件的全文。`Ok(None)` = 文件不存在（exit 7 哨兵），
/// 据此区分「该来源没跑过 CLI」与「wsl.exe 挂了」。
///
#[cfg(any(windows, test))]
fn read_file_at_script(abs_path: &str) -> String {
    let escaped = shell_escape(abs_path);
    format!("set -eu\n[ -f \"{escaped}\" ] || exit 7\ncat -- \"{escaped}\"\n")
}

/// 经 `run_bash_stdin` 读取发行版内普通 UTF-8 文件。
///
/// 🔴 **不许走 `wsl.exe -d <distro> -- bash -c <script>`**（2026-11-16 实测踩中）：
/// 没有 `--exec` 时 `wsl.exe` 先经发行版默认 shell 二次解析 argv，路径含单引号 `'`、
/// `$` 或反引号 `` ` `` 时外层引号错配直接报 `exit 2`（`unexpected EOF while looking for matching '''`）。
/// 脚本走 stdin 只经一层 `bash`，`shell_escape` 的双引号转义才完备。
#[cfg(windows)]
pub fn read_file_at(
    distro: &str,
    abs_path: &str,
    deadline: crate::deadline::Deadline,
) -> Result<Option<String>, String> {
    let output = run_bash_stdin(distro, &read_file_at_script(abs_path), deadline)?;

    match output.status.code() {
        Some(0) => String::from_utf8(output.stdout)
            .map(Some)
            .map_err(|e| format!("wsl read {distro}:{abs_path} not valid UTF-8: {e}")),
        Some(7) => Ok(None),
        Some(code) => Err(format!(
            "wsl read {distro}:{abs_path} exited {code}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        )),
        None => Err(format!("wsl read {distro}:{abs_path} terminated by signal")),
    }
}

/// 一次 WSL 进程批量探测多条绝对路径，避免最新快照查询为每个文件各 spawn
/// 一个 `wsl.exe`。返回实际存在的原始路径集合。
#[cfg(windows)]
pub fn existing_files(
    distro: &str,
    paths: &[String],
) -> Result<std::collections::HashSet<String>, String> {
    let mut script = String::from("set -eu\n");
    for path in paths {
        let escaped = shell_escape(path);
        script.push_str(&format!(
            "[ ! -f \"{escaped}\" ] || printf '%s\\0' \"{escaped}\"\n"
        ));
    }
    let output = run_bash_stdin(distro, &script, crate::deadline::Deadline::unbounded())?;
    if !output.status.success() {
        return Err(format!(
            "wsl batch exists {distro} exited {:?}: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stderr).trim()
        ));
    }
    Ok(parse_nul_paths(&output.stdout).into_iter().collect())
}

/// 在 Windows 上给 spawn 打 `CREATE_NO_WINDOW`，避免 GUI 宿主弹出闪烁的控制台窗口。
/// 移植自 QuotaBar `utils::process::configure_no_window`（硬编码常量，不为一个常量拉
/// windows-sys）。
fn configure_no_window(cmd: &mut std::process::Command) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    #[cfg(not(windows))]
    let _ = cmd;
}

// ───────────────────────────── 纯逻辑（可跨平台单测） ─────────────────────────────

/// 解码 `wsl.exe` 控制台输出的 UTF-16LE 字节为 String；长度非偶或含非法代理对返回 `None`
/// （调用方回落 lossy UTF-8）。剥除可选 BOM（0xFF 0xFE）。
#[cfg(any(windows, test))]
fn decode_utf16le(bytes: &[u8]) -> Option<String> {
    let trimmed = if bytes.starts_with(&[0xFF, 0xFE]) {
        &bytes[2..]
    } else {
        bytes
    };
    if trimmed.len() % 2 != 0 {
        return None;
    }
    let units: Vec<u16> = trimmed
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    String::from_utf16(&units).ok()
}

/// 解析 `wsl.exe -l -q` 纯文本为去重发行版列表。跳空行、滤 NUL/控制字符
/// （wsl.exe 偶尔在字形间夹 NUL）。
#[cfg(any(windows, test))]
fn parse_distros(text: &str) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for raw in text.lines() {
        let cleaned: String = raw
            .chars()
            .filter(|c| *c != '\0' && !c.is_control())
            .collect();
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            continue;
        }
        if seen.insert(trimmed.to_string()) {
            out.push(trimmed.to_string());
        }
    }
    out
}

/// 解析 `find -print0` 的 NUL 分隔输出为路径列表（去空、UTF-8 lossy）。
#[cfg(any(windows, test))]
fn parse_nul_paths(bytes: &[u8]) -> Vec<String> {
    bytes
        .split(|b| *b == 0)
        .filter_map(nul_record_path)
        .collect()
}

/// `find -print0` 的一条记录 → 路径（去空白、UTF-8 lossy；空记录为 `None`）。
/// [`parse_nul_paths`] 与 [`parse_list_many`] 共用：两条路必须给出逐字节相同的路径。
#[cfg(any(windows, test))]
fn nul_record_path(chunk: &[u8]) -> Option<String> {
    if chunk.is_empty() {
        return None;
    }
    let s = String::from_utf8_lossy(chunk);
    let t = s.trim();
    if t.is_empty() {
        None
    } else {
        Some(t.to_string())
    }
}

/// 为嵌入双引号 bash 串转义 segment：只转义在双引号内仍生效的四个字符（`\ " $ ` `）。
/// 输入是本 crate 自己的常量/已发现路径，非不可信粘贴，故防御性足够。
// 纯字符串变换 —— **不能** gate 到 windows：`find_project_root_script`（无 cfg，
// 为了可测而抽出）在 Linux 构建里也要用它。
fn shell_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\\' | '"' | '$' | '`' => {
                out.push('\\');
                out.push(c);
            }
            _ => out.push(c),
        }
    }
    out
}

#[cfg(test)]
// 测试要造 fixture（建目录、写文件、再核一遍），允许直接碰盘 —— 文件系统边界
// 管的是**生产行为**，而 `#[cfg(test)]` 不在生产路径上。
#[allow(clippy::disallowed_methods)]
mod marker_list_tests {
    /// 🔴 **归属脚本的 marker 列表必须来自 `MARKERS`，不能是手抄的第二份。**
    ///
    /// 它曾硬编码着 `Cargo.toml package.json pyproject.toml go.mod .hg`。两份都活着
    /// 的时候，往 `MARKERS` 里加一个新 marker **不会有任何东西报错** —— 本机路径
    /// 认得它、WSL 里的同一个项目认不得，症状是「同一个项目在 Windows 侧是一个根、
    /// 在 WSL 侧不是」。本仓刚为「同一个项目两个身份」付过一次代价。
    ///
    /// 判据按**内容**写，不按当下这八个的拼写 —— 否则下次加 marker 时它自己就成了
    /// 第三份要维护的清单。
    ///
    /// ⚠️ 只在 Windows 上跑：脚本构造本身与平台无关，但它的宿主函数是
    /// `#[cfg(windows)]` 的（`wsl.exe` 只在那儿）。
    #[test]
    #[cfg(windows)]
    fn the_attribution_script_takes_its_markers_from_the_one_list() {
        let script = super::find_project_root_script("/home/u/proj");
        for m in crate::project_root::MARKERS {
            if m == ".git" {
                // `.git` 由第一遍单独走，且优先级高于所有 marker。
                assert!(
                    script.contains(r#"[ -e "$P/.git" ]"#),
                    "第一遍必须单独探 .git（它全局优先于 marker）"
                );
                continue;
            }
            assert!(
                script.contains(m),
                "`MARKERS` 里的 {m:?} 没进 WSL 归属脚本 —— \
                 同一个项目会在 Windows 侧是根、在 WSL 侧不是，而不会有任何东西报错"
            );
        }
    }
}

#[cfg(test)]
// 测试要造 fixture（建目录、写文件、再核一遍），允许直接碰盘 —— 文件系统边界
// 管的是**生产行为**，而 `#[cfg(test)]` 不在生产路径上。
#[allow(clippy::disallowed_methods)]
mod tests {
    use super::*;

    #[test]
    fn is_user_distro_filters_docker() {
        assert!(is_user_distro("Ubuntu-22.04"));
        assert!(is_user_distro("Debian"));
        assert!(!is_user_distro("docker-desktop"));
        assert!(!is_user_distro("docker-desktop-data"));
    }

    #[test]
    fn default_distro_single_user_distro_only() {
        assert_eq!(
            default_distro(&["Ubuntu".to_string()]),
            Some("Ubuntu".to_string())
        );
        // docker 内部发行版不计入：只剩一个用户发行版 → 仍返回它。
        assert_eq!(
            default_distro(&["docker-desktop".to_string(), "Ubuntu".to_string()]),
            Some("Ubuntu".to_string())
        );
        // 多个用户发行版 → None（不武断）。
        assert_eq!(
            default_distro(&["Ubuntu".to_string(), "Debian".to_string()]),
            None
        );
        // 零发行版 → None。
        assert_eq!(default_distro(&[]), None);
    }

    #[test]
    fn decode_utf16le_strips_bom_and_rejects_odd() {
        assert_eq!(
            decode_utf16le(b"\xff\xfeU\x00b\x00u\x00n\x00t\x00u\x00").unwrap(),
            "Ubuntu"
        );
        assert_eq!(
            decode_utf16le(b"U\x00b\x00u\x00n\x00t\x00u\x00").unwrap(),
            "Ubuntu"
        );
        assert!(decode_utf16le(b"\x00\x00\x00").is_none());
    }

    #[test]
    fn parse_distros_dedupes_trims_and_strips_nul() {
        assert_eq!(
            parse_distros("Ubuntu-22.04\r\nDebian\r\n\r\nUbuntu-22.04\r\n"),
            vec!["Ubuntu-22.04", "Debian"]
        );
        assert!(parse_distros("\r\n\r\n").is_empty());
        assert_eq!(
            parse_distros("Ubu\0ntu\0\nDeb\0ian\n"),
            vec!["Ubuntu", "Debian"]
        );
    }

    #[test]
    fn parse_nul_paths_splits_and_drops_empty() {
        let bytes = b"/home/u/.claude/projects/a/s1.jsonl\0/home/u/.claude/projects/b/s2.jsonl\0";
        assert_eq!(
            parse_nul_paths(bytes),
            vec![
                "/home/u/.claude/projects/a/s1.jsonl",
                "/home/u/.claude/projects/b/s2.jsonl"
            ]
        );
        assert!(parse_nul_paths(b"").is_empty());
        assert!(parse_nul_paths(b"\0\0").is_empty());
    }

    fn families(n: usize) -> Vec<(String, String)> {
        (0..n)
            .map(|i| (format!(".claude/f{i}"), ".jsonl".to_string()))
            .collect()
    }

    /// 每族各有答案：有文件 / 目录空或不在 / `find` 失败（只这一族）/ 输出里没有它。
    #[test]
    fn parse_list_many_answers_each_family_on_its_own() {
        let bytes = b"B\t0\0/h/a.jsonl\0/h/b c.jsonl\0E\t0\t0\0\
                      B\t1\0E\t1\t0\0\
                      B\t2\0/h/x.jsonl\0E\t2\t1\0";
        let answers = parse_list_many(bytes, &families(4), "find: denied");
        assert_eq!(
            answers[0],
            Ok(vec!["/h/a.jsonl".to_string(), "/h/b c.jsonl".to_string()])
        );
        assert_eq!(answers[1], Ok(Vec::new()));
        let failed = answers[2].as_ref().unwrap_err();
        assert!(
            failed.contains("exited 1") && failed.contains("find: denied"),
            "{failed}"
        );
        assert!(answers[3].as_ref().unwrap_err().contains("no answer"));
    }

    /// 输出在一族中途断掉：已收到的路径不作数 —— 半份列表会被当成「其余文件不在了」。
    #[test]
    fn a_family_cut_off_mid_list_is_not_a_short_list() {
        let bytes = b"B\t0\0/h/a.jsonl\0E\t0\t0\0B\t1\0/h/b.jsonl\0";
        let answers = parse_list_many(bytes, &families(2), "");
        assert_eq!(answers[0], Ok(vec!["/h/a.jsonl".to_string()]));
        assert!(answers[1].is_err(), "{:?}", answers[1]);
        // 结束标记的序号对不上正在收的那族：同样不作数。
        let answers = parse_list_many(b"B\t0\0/h/a.jsonl\0E\t1\t0\0", &families(2), "");
        assert!(answers.iter().all(Result::is_err), "{answers:?}");
    }

    /// 同一段 `find -print0` 输出，批量与单族两条路给出逐字节相同的路径（空白、空记录、非 ASCII）。
    #[test]
    fn list_many_paths_match_the_single_family_parser() {
        let find_output = "/h/ a.jsonl \0\0/h/中文 b.jsonl\0  \0/h/c.jsonl\0".as_bytes();
        let mut bytes = b"B\t0\0".to_vec();
        bytes.extend_from_slice(find_output);
        bytes.extend_from_slice(b"E\t0\t0\0");
        assert_eq!(
            parse_list_many(&bytes, &families(1), ""),
            vec![Ok(parse_nul_paths(find_output))]
        );
    }

    /// 脚本里每族一段、序号与 `queries` 对齐，子目录与后缀照单族那条转义。
    #[test]
    fn list_many_script_has_one_numbered_section_per_family() {
        let script = list_many_script(&[
            (".claude/projects".to_string(), ".jsonl".to_string()),
            ("odd$dir".to_string(), ".md".to_string()),
        ]);
        assert!(script.contains("DIR=\"$HOME/.claude/projects\"\nprintf 'B\\t0\\0'"));
        assert!(script.contains("DIR=\"$HOME/odd\\$dir\"\nprintf 'B\\t1\\0'"));
        assert!(script.contains("-name \"*.md\" -print0"));
        assert!(script.contains("printf 'E\\t1\\t%s\\0' \"$rc\""));
    }

    /// 实机：批量的每族答案与逐族单独问逐字节相同，且整批只起一次 `wsl.exe`；一族 `find` 失败
    /// 不连累别族。单独跑（`--test-threads=1`）。
    ///
    /// 夹具建在 Windows 临时目录，发行版经 `/mnt/<盘>` 读 —— 不往发行版里写，也不从这边删它的文件。
    #[test]
    #[ignore = "requires real WSL and a mounted Windows fixture directory"]
    #[cfg(windows)]
    fn list_files_many_agrees_with_one_call_per_family_it() {
        let _live_wsl = live_wsl_test();
        let unbounded = crate::deadline::Deadline::unbounded;
        let distro = list_distros(unbounded())
            .unwrap()
            .into_iter()
            .find(|d| is_user_distro(d))
            .expect("need a user distro");
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("svault-it-listmany-{nanos}"));
        std::fs::create_dir_all(dir.join("a").join("sub")).unwrap();
        std::fs::create_dir_all(dir.join("b")).unwrap();
        for f in ["a/x.jsonl", "a/sub/y z.jsonl", "a/中文.jsonl", "a/n.md"] {
            std::fs::write(dir.join(f), b"{}\n").unwrap();
        }
        let win = dir.to_string_lossy().into_owned();
        let (drive, rest) = win.split_once(":\\").expect("drive-letter temp dir");
        let mnt = format!("{}/{}", drive.to_lowercase(), rest.replace('\\', "/"));
        // `queries` 相对 `$HOME`：从家目录退到根，再进 `/mnt/<盘>`。
        let home = home_of(&distro, unbounded()).unwrap();
        let up = "../".repeat(home.trim_matches('/').split('/').count());
        let q = |rel: &str, suffix: &str| (format!("{up}{rel}"), suffix.to_string());
        let queries = vec![
            q(&format!("mnt/{mnt}/a"), ".jsonl"),
            q(&format!("mnt/{mnt}/b"), ".jsonl"),
            q(&format!("mnt/{mnt}/missing"), ".jsonl"),
            q(&format!("mnt/{mnt}/a"), ".md"),
            // 普通用户读不了 `/root` ⇒ 这一族 `find` 失败；以 root 跑的发行版则两边都成功。
            q("root", ".jsonl"),
        ];
        let single: Vec<ListAnswer> = queries
            .iter()
            .map(|(rel, suffix)| list_files_under_home(&distro, rel, suffix, unbounded()))
            .collect();
        let before = spawn_count();
        let batch = list_files_many(&distro, &queries, unbounded()).expect("batch");
        let spawns = spawn_count() - before;
        let _ = std::fs::remove_dir_all(&dir);

        assert_eq!(spawns, 1, "整批应只起一次 wsl.exe");
        assert_eq!(batch.len(), queries.len());
        for (i, (s, b)) in single.iter().zip(&batch).enumerate() {
            match (s, b) {
                (Ok(s), Ok(b)) => assert_eq!(s, b, "family {i}"),
                (Err(_), Err(_)) => {}
                _ => panic!("family {i}: single={s:?} batch={b:?}"),
            }
        }
        let mut a = batch[0].clone().unwrap();
        a.sort();
        let expected: Vec<String> = ["a/sub/y z.jsonl", "a/x.jsonl", "a/中文.jsonl"]
            .iter()
            .map(|f| format!("{home}/{}mnt/{mnt}/{f}", up))
            .collect();
        assert_eq!(a, expected);
        assert_eq!(batch[1], Ok(Vec::new()), "空目录");
        assert_eq!(batch[2], Ok(Vec::new()), "目录不在 = 问了、没有");
        assert_eq!(batch[3].as_ref().unwrap().len(), 1);
    }

    #[test]
    fn whole_read_script_escapes_paths_and_uses_open_descriptor() {
        let script = read_whole_script("/a/$x`y\"z\\file");
        assert!(script.contains(r#"p="/a/\$x\`y\"z\\file""#));
        assert!(script.contains("exec 3<\"$p\""));
        assert!(script.contains("-- /proc/self/fd/3"));
        assert!(script.contains("<&3"));
    }

    #[test]
    fn parse_whole_read_preserves_binary_and_empty_files() {
        let payload = b"\0\n\xff\tF\t0\t1\n";
        let mut wire = format!("F\t{}\t-1\n", payload.len()).into_bytes();
        wire.extend_from_slice(payload);
        assert_eq!(
            parse_read_whole(wire),
            Ok(FileRead {
                bytes: payload.to_vec(),
                mtime: -1
            })
        );
        assert_eq!(
            parse_read_whole(b"Z\t0\t0\n".to_vec()),
            Ok(FileRead {
                bytes: Vec::new(),
                mtime: 0
            })
        );
    }

    #[test]
    fn parse_whole_read_zero_stat_can_have_stream_content() {
        assert_eq!(
            parse_read_whole(b"Z\t0\t7\nproc content\0\xff".to_vec()),
            Ok(FileRead {
                bytes: b"proc content\0\xff".to_vec(),
                mtime: 7
            })
        );
        assert_eq!(parse_read_whole(b"F\t0\t7\n".to_vec()).unwrap().bytes, b"");
    }

    #[test]
    #[cfg(not(windows))]
    fn read_whole_non_windows_is_unavailable() {
        assert!(read_whole("dev", "/fixture", crate::deadline::Deadline::unbounded()).is_err());
    }

    #[test]
    fn parse_whole_read_rejects_bad_metadata_and_length_mismatch() {
        for wire in [
            &b""[..],
            b"F\t0\t1",
            b"\xff\n",
            b"M\t0\t1\n",
            b"F\t0\t1\textra\n",
            b"F\t-1\t1\n",
            b"F\tx\t1\n",
            b"F\t18446744073709551616\t1\n",
            b"F\t0\tx\n",
            b"F\t0\t9223372036854775808\n",
            b"F\t2\t1\na",
            b"F\t1\t1\nab",
            b"F\t0\t1\na",
            b"Z\t1\t1\na",
        ] {
            assert!(parse_read_whole(wire.to_vec()).is_err(), "wire={wire:?}");
        }
    }

    /// 合成文件只建在本仓 target 下，经挂载路径只读，不碰发行版文件或真实来源。
    #[test]
    #[ignore = "requires real WSL and a mounted Windows fixture directory"]
    #[cfg(windows)]
    fn read_whole_binary_large_missing_and_deadline_it() {
        let _live_wsl = live_wsl_test();
        let unbounded = crate::deadline::Deadline::unbounded;
        let distro = list_distros(unbounded())
            .unwrap()
            .into_iter()
            .find(|d| is_user_distro(d))
            .expect("need a user distro");
        // 只删原子创建的私有目录中自己记下的文件；remove_dir 只接受空目录。
        struct Fixture {
            dir: std::path::PathBuf,
            files: Vec<std::path::PathBuf>,
            removed: bool,
        }
        impl Fixture {
            fn cleanup(&mut self) -> std::io::Result<()> {
                while let Some(path) = self.files.last() {
                    std::fs::remove_file(path)?;
                    self.files.pop();
                }
                if !self.removed {
                    std::fs::remove_dir(&self.dir)?;
                    self.removed = true;
                }
                Ok(())
            }
        }
        impl Drop for Fixture {
            fn drop(&mut self) {
                if let Err(e) = self.cleanup() {
                    eprintln!("whole-read fixture cleanup failed: {e}");
                }
            }
        }
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let parent = std::env::current_dir().unwrap().join("target");
        std::fs::create_dir_all(&parent).unwrap();
        let dir = parent.join(format!("wsl-whole-it-{nanos}"));
        std::fs::create_dir(&dir).unwrap();
        let mut fixture = Fixture {
            dir,
            files: Vec::new(),
            removed: false,
        };
        let win = fixture.dir.to_string_lossy();
        let convert = format!("set -eu\nwslpath -a -u \"{}\"\n", shell_escape(&win));
        let output = run_bash_stdin(&distro, &convert, unbounded()).unwrap();
        assert!(
            output.status.success(),
            "wslpath failed: {:?}",
            output.stderr
        );
        let mounted = String::from_utf8(output.stdout).unwrap();
        let mounted = mounted.trim_end_matches(['\r', '\n']);
        assert!(
            mounted.starts_with('/'),
            "wslpath must return an absolute path"
        );
        // 同一转换脚本必须接受发行版给出的自定义挂载布局，不能猜 /mnt/<盘>。
        let custom = format!("wslpath() {{ printf '/custom/drives/project\\n'; }}\n{convert}");
        let converted = run_bash_stdin(&distro, &custom, unbounded()).unwrap();
        assert!(converted.status.success());
        assert_eq!(converted.stdout, b"/custom/drives/project\n");
        for size in [0, 256, READ_MANY_MAX_EACH as usize + 1] {
            let name = format!("binary ' $; 中文-{size}.dat");
            let bytes: Vec<u8> = (0..size).map(|i| (i % 256) as u8).collect();
            let local_path = fixture.dir.join(&name);
            let mut file = std::fs::File::create_new(&local_path).unwrap();
            fixture.files.push(local_path);
            std::io::Write::write_all(&mut file, &bytes).unwrap();
            drop(file);
            let path = format!("{mounted}/{name}");
            let before = spawn_count();
            let read = read_whole(&distro, &path, unbounded()).unwrap().unwrap();
            assert_eq!(spawn_count() - before, 1);
            assert_eq!(read.bytes, bytes);
            assert_eq!(
                Some((size as u64, read.mtime)),
                stat(&distro, &path, unbounded()).unwrap()
            );
        }
        for path in [mounted.to_owned(), format!("{mounted}/missing")] {
            let before = spawn_count();
            assert_eq!(read_whole(&distro, &path, unbounded()), Ok(None));
            assert_eq!(spawn_count() - before, 1);
        }
        let before = spawn_count();
        assert!(read_whole(
            &distro,
            mounted,
            crate::deadline::Deadline::after(std::time::Duration::ZERO)
        )
        .is_err());
        assert_eq!(spawn_count(), before, "expired deadline must not spawn");

        let before = spawn_count();
        let virtual_file = read_whole(&distro, "/proc/version", unbounded())
            .unwrap()
            .unwrap();
        assert_eq!(spawn_count() - before, 1);
        assert!(
            !virtual_file.bytes.is_empty(),
            "procfs stat reports zero but has content"
        );
        assert_eq!(
            virtual_file.bytes,
            read_file_at(&distro, "/proc/version", unbounded())
                .unwrap()
                .unwrap()
                .as_bytes()
        );

        // sysfs 会报告大于实际内容的非零长度，也必须保留原整件读取能力。
        let path = "/sys/kernel/uevent_seqnum";
        let declared = stat(&distro, path, unbounded()).unwrap().unwrap().0;
        let before = spawn_count();
        let virtual_file = read_whole(&distro, path, unbounded()).unwrap().unwrap();
        assert_eq!(spawn_count() - before, 1);
        assert!(!virtual_file.bytes.is_empty());
        assert!((virtual_file.bytes.len() as u64) < declared);
        assert!(virtual_file
            .bytes
            .iter()
            .all(|b| b.is_ascii_digit() || b.is_ascii_whitespace()));

        let read_script = read_whole_script(&format!("{mounted}/binary ' $; 中文-256.dat"));
        // 让真实脚本的正文读取失败：set -e 必须将失败传回，而不是只留下成功的头。
        let script = format!("head() {{ return 2; }}\n{read_script}");
        let failed = run_bash_stdin(&distro, &script, unbounded()).unwrap();
        assert!(!failed.status.success());
        assert!(parse_read_whole(failed.stdout).is_err());

        // 模拟检查后的路径替换：实际打开设备，不能当作零长度普通文件返回。
        let script = format!("exec() {{ builtin exec 3</dev/null; }}\n{read_script}");
        let replaced = run_bash_stdin(&distro, &script, unbounded()).unwrap();
        assert!(!replaced.status.success());
        assert!(replaced.stdout.is_empty());
        assert!(String::from_utf8_lossy(&replaced.stderr).contains("no longer regular"));
        fixture.cleanup().unwrap();
        assert!(
            std::fs::symlink_metadata(&fixture.dir).unwrap_err().kind()
                == std::io::ErrorKind::NotFound
        );
    }

    /// 每条请求的路径都有答案：读到了 / 不是普通文件 / 超过上限 / 没读成（坏记录、输出里没有它）。
    /// 内容是任意字节（含 NUL、制表符），路径里带制表符也认得出。
    #[test]
    fn parse_read_many_answers_every_requested_path() {
        use base64::Engine;
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);
        let requested: Vec<String> = [
            "/a/CLAUDE.md",
            "/b/gone.md",
            "/c/huge.jsonl",
            "/d/t\tab.md",
            "/e/bad.md",
            "/f/silent.md",
        ]
        .map(String::from)
        .to_vec();
        let mut out = Vec::new();
        out.extend(format!("F\t1700000000\t/a/CLAUDE.md\t{}\0", b64(b"# hi\n\0\tx")).bytes());
        out.extend(b"M\t/b/gone.md\0B\t/c/huge.jsonl\0");
        out.extend(format!("F\t1700000001\t/d/t\tab.md\t{}\0", b64(b"tab")).bytes());
        out.extend(b"F\t1700000002\t/e/bad.md\tnot base64!\0");
        let answers = parse_read_many(&out, &requested);
        assert_eq!(answers.len(), requested.len());
        assert_eq!(
            answers["/a/CLAUDE.md"],
            Ok(Some(FileRead {
                bytes: b"# hi\n\0\tx".to_vec(),
                mtime: 1_700_000_000
            }))
        );
        assert_eq!(answers["/b/gone.md"], Ok(None));
        assert!(answers["/c/huge.jsonl"].is_err(), "超过上限不是「不在」");
        assert_eq!(
            answers["/d/t\tab.md"],
            Ok(Some(FileRead {
                bytes: b"tab".to_vec(),
                mtime: 1_700_000_001
            }))
        );
        assert!(answers["/e/bad.md"].is_err(), "坏记录不是答案");
        assert!(answers["/f/silent.md"].is_err(), "输出里没有 ≠ 不在");
    }

    /// 每条请求的路径都有答案：有 / 确认不是普通文件 / 没问成（坏记录、输出里没有它）。
    /// 路径里带制表符也认得出（只按前两个制表符切）。
    #[test]
    fn parse_stat_many_answers_every_requested_path() {
        let requested: Vec<String> = [
            "/a/s1.jsonl",
            "/b/gone.jsonl",
            "/c/t\tab.jsonl",
            "/d/bad.jsonl",
            "/e/silent.jsonl",
        ]
        .map(String::from)
        .to_vec();
        let out = b"S\t1700000000\t42\t/a/s1.jsonl\0M\t/b/gone.jsonl\0S\t1700000001\t7\t/c/t\tab.jsonl\0S\tnot-a-number\t1\t/d/bad.jsonl\0";
        let answers = parse_stat_many(out, &requested);
        assert_eq!(answers.len(), requested.len());
        assert_eq!(answers["/a/s1.jsonl"], Ok(Some((42, 1_700_000_000))));
        assert_eq!(answers["/b/gone.jsonl"], Ok(None));
        assert_eq!(answers["/c/t\tab.jsonl"], Ok(Some((7, 1_700_000_001))));
        assert!(answers["/d/bad.jsonl"].is_err(), "坏记录不是答案");
        assert!(answers["/e/silent.jsonl"].is_err(), "输出里没有 ≠ 不在");
    }

    #[test]
    fn parse_identify_many_answers_every_requested_path() {
        let requested: Vec<String> = ["/a/s1.zst", "/b/gone.zst", "/c/t\tab.zst", "/d/silent.zst"]
            .map(String::from)
            .to_vec();
        let out =
            b"S\t1700000000\t1700000500\t42\t/a/s1.zst\0M\t/b/gone.zst\0S\t1\t2\t7\t/c/t\tab.zst\0";
        let answers = parse_identify_many(out, &requested);
        assert_eq!(answers.len(), requested.len());
        assert_eq!(
            answers["/a/s1.zst"],
            Ok(Some(FileIdentity {
                size: 42,
                mtime: 1_700_000_000,
                ctime: 1_700_000_500
            }))
        );
        assert_eq!(answers["/b/gone.zst"], Ok(None));
        assert_eq!(
            answers["/c/t\tab.zst"],
            Ok(Some(FileIdentity {
                size: 7,
                mtime: 1,
                ctime: 2
            }))
        );
        assert!(answers["/d/silent.zst"].is_err(), "输出里没有 ≠ 不在");
    }

    #[test]
    fn shell_escape_escapes_double_quote_expansion_chars() {
        assert_eq!(shell_escape(".claude/projects"), ".claude/projects");
        assert_eq!(shell_escape(r#"a"b"#), r#"a\"b"#);
        assert_eq!(shell_escape("$HOME/x"), "\\$HOME/x");
        assert_eq!(shell_escape("a`b\\c"), "a\\`b\\\\c");
        let s = read_file_at_script("/mnt/c/repo ' $` 中文/.git/config");
        assert_eq!(
            s,
            "set -eu\n[ -f \"/mnt/c/repo ' \\$\\` 中文/.git/config\" ] || exit 7\ncat -- \"/mnt/c/repo ' \\$\\` 中文/.git/config\"\n"
        );
    }

    /// 实机集成测试：验证 `stat` + `read_range`（含 `start>0` 增量 tail）打通真实
    /// `wsl.exe`。合成文件建在 Windows 侧，发行版只读。覆盖冷扫不会走的增量尾读支线。
    #[test]
    #[ignore = "requires real WSL and a mounted Windows fixture directory"]
    #[cfg(windows)]
    fn wsl_stat_and_read_range_roundtrip_it() {
        let _live_wsl = live_wsl_test();
        let deadline = crate::deadline::Deadline::unbounded();
        let distros = list_distros(deadline).expect("list_distros");
        let distro = distros
            .iter()
            .find(|d| is_user_distro(d))
            .expect("need at least one user distro");
        let parent = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target");
        std::fs::create_dir_all(&parent).unwrap();
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = parent.join(format!("wsl-roundtrip-{}-{nanos}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let host_path = dir.join("roundtrip.txt");
        std::fs::write(&host_path, b"line1\nline2\nline3\n").unwrap();
        let script = format!(
            "set -eu\nwslpath -a -u \"{}\"\n",
            shell_escape(&dir.to_string_lossy())
        );
        let output = run_bash_stdin(distro, &script, deadline).unwrap();
        assert!(output.status.success(), "wslpath failed: {output:?}");
        let mounted = String::from_utf8(output.stdout).unwrap();
        let mounted = mounted.trim_end_matches(['\r', '\n']);
        assert!(
            mounted.starts_with('/'),
            "not an absolute WSL path: {mounted:?}"
        );
        let path = &format!("{mounted}/roundtrip.txt");

        let (size, mtime) = stat(distro, path, crate::deadline::Deadline::unbounded())
            .expect("stat ok")
            .expect("file exists");
        assert_eq!(size, 18, "size mismatch");
        assert!(mtime > 0, "mtime should be a real epoch second");

        // 全读 [0, size)。
        let full = read_range(
            distro,
            path,
            0,
            size,
            crate::deadline::Deadline::unbounded(),
        )
        .expect("full read");
        assert_eq!(full, b"line1\nline2\nline3\n");

        // 增量 tail [6, size)：跳过 "line1\n"，得 "line2\nline3\n"（12 字节）。
        let tail = read_range(
            distro,
            path,
            6,
            size,
            crate::deadline::Deadline::unbounded(),
        )
        .expect("tail read");
        assert_eq!(tail, b"line2\nline3\n", "read_range(start>0) wrong");

        // 区间到中段 [6, 12)：恰 "line2\n"。
        let mid = read_range(distro, path, 6, 12, crate::deadline::Deadline::unbounded())
            .expect("mid read");
        assert_eq!(mid, b"line2\n", "bounded read_range wrong");

        // 短读必须报错（P1 修复）：请求超出文件实际字节（截断/轮转/越过 EOF 的模拟）→ Err，
        // 与本地 read_exact 同语义，绝不静默返回少于 take 的字节。
        let short = read_range(
            distro,
            path,
            0,
            1000,
            crate::deadline::Deadline::unbounded(),
        );
        assert!(
            short.is_err(),
            "read_range asking 1000B from an 18B file must Err (short read), got {short:?}"
        );

        // 不存在文件 → stat 返回 None（exit-7 哨兵）。
        assert!(
            stat(distro, &format!("{mounted}/absent.txt"), deadline)
                .expect("stat missing ok")
                .is_none(),
            "missing file should stat to None"
        );

        std::fs::remove_file(host_path).unwrap();
        std::fs::remove_dir(dir).unwrap();
    }

    #[test]
    fn probe_git_roots_script_escapes_dedupes_and_skips_empty_roots() {
        assert!(probe_git_roots_script(&[]).is_empty());
        assert!(probe_git_roots_script(&["/".into(), "".into(), "rel/path".into()]).is_empty());

        let roots = vec![
            "/home/u/a$b`c\"d\\e/".to_string(),
            "/home/u/a$b`c\"d\\e".to_string(),
        ];
        let script = probe_git_roots_script(&roots);
        let expected_call = r#"probe_root "/home/u/a\$b\`c\"d\\e""#;
        assert_eq!(script.matches(expected_call).count(), 1);
        assert!(script.contains("exec 3<\"$1\""));
        assert!(script.contains("/proc/self/fd/3"));
    }

    #[test]
    fn parse_probe_git_roots_decodes_all_tags_and_rejects_corruption() {
        use base64::Engine;
        let b64 = |b: &[u8]| base64::engine::general_purpose::STANDARD.encode(b);

        assert!(parse_probe_git_roots(b"").unwrap().is_empty());

        let payload = b"[remote \"origin\"]\n\turl = git@github.com:o/r.git\n";
        let mut wire = Vec::new();
        wire.extend_from_slice(b"D\0/w/repo/.git\0\0");
        wire.extend_from_slice(format!("F\0/w/repo/.git/config\0{}\0", b64(payload)).as_bytes());
        wire.extend_from_slice(b"M\0/w/plain/.git\0\0");
        wire.extend_from_slice(b"D\0/w/plain\0\0");
        wire.extend_from_slice(b"O\0/w/broken/.git\0\0");
        wire.extend_from_slice(b"P\0/w/huge/.git/config\0\0");
        wire.extend_from_slice(b"U\0/w/denied/.git\0stat: Permission denied\0");
        wire.extend_from_slice(b"X\0/w/unreadable/.git/config\0open: Permission denied\0");

        let parsed = parse_probe_git_roots(&wire).unwrap();
        assert_eq!(
            parsed["/w/repo/.git"],
            GitPathProbe::Present {
                kind: PathKind::Dir,
                text: GitTextProbe::NotPrefetched,
            }
        );
        assert_eq!(
            parsed["/w/repo/.git/config"],
            GitPathProbe::Present {
                kind: PathKind::File,
                text: GitTextProbe::Bytes(payload.to_vec()),
            }
        );
        assert_eq!(parsed["/w/plain/.git"], GitPathProbe::Absent);
        assert_eq!(
            parsed["/w/broken/.git"],
            GitPathProbe::Present {
                kind: PathKind::Other,
                text: GitTextProbe::NotPrefetched,
            }
        );
        assert_eq!(
            parsed["/w/huge/.git/config"],
            GitPathProbe::Present {
                kind: PathKind::File,
                text: GitTextProbe::NotPrefetched,
            }
        );
        assert_eq!(
            parsed["/w/denied/.git"],
            GitPathProbe::Unknown("stat: Permission denied".to_string())
        );
        assert_eq!(
            parsed["/w/unreadable/.git/config"],
            GitPathProbe::Present {
                kind: PathKind::File,
                text: GitTextProbe::ReadFailed("open: Permission denied".to_string()),
            }
        );

        let over_limit = vec![b'a'; GIT_PROBE_TEXT_MAX as usize + 1];
        let over_wire = format!("F\0/w/over/.git/config\0{}\0", b64(&over_limit));
        assert_eq!(
            parse_probe_git_roots(over_wire.as_bytes()).unwrap()["/w/over/.git/config"],
            GitPathProbe::Present {
                kind: PathKind::File,
                text: GitTextProbe::NotPrefetched,
            }
        );

        for bad in [
            &b"D\0/w/a\0"[..],
            b"D\0/w/a\0\0F\0/w/b\0",
            b"Z\0/w/a\0\0",
            b"D\0/w/a\0unexpected\0",
            b"F\0/w/a\0!!!not-base64!!!\0",
        ] {
            assert!(parse_probe_git_roots(bad).is_err(), "bad={bad:?}");
        }
    }

    #[test]
    #[cfg(not(windows))]
    fn probe_git_roots_non_windows_is_unavailable() {
        assert!(probe_git_roots(
            "dev",
            &["/home/u/proj".to_string()],
            crate::deadline::Deadline::unbounded()
        )
        .is_err());
    }

    #[test]
    #[ignore = "requires real WSL and a mounted Windows fixture directory"]
    #[cfg(windows)]
    fn wsl_read_file_at_and_probe_git_roots_special_chars_it() {
        let _live_wsl = live_wsl_test();
        let distros = list_distros(crate::deadline::Deadline::unbounded()).expect("list_distros");
        let distro = distros
            .iter()
            .find(|d| is_user_distro(d))
            .expect("need at least one user distro");

        let host_base = std::env::temp_dir().join(format!(
            "svault-wsl-special-{}-repo ' $` 中文",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&host_base);
        let git_dir = host_base.join(".git");
        std::fs::create_dir_all(&git_dir).expect("mkdir");
        let cfg_body = "[remote \"origin\"]\n\turl = git@github.com:o/special.git\n";
        std::fs::write(git_dir.join("config"), cfg_body.as_bytes()).expect("write config");

        let out = std::process::Command::new("wsl.exe")
            .args(["-d", distro, "--exec", "wslpath", "-a", "-u"])
            .arg(&host_base)
            .output()
            .expect("wslpath");
        assert!(out.status.success(), "wslpath failed: {out:?}");
        let linux_root = String::from_utf8(out.stdout)
            .unwrap()
            .trim()
            .trim_end_matches('/')
            .to_string();
        let linux_cfg = format!("{linux_root}/.git/config");

        let d = crate::deadline::Deadline::unbounded();
        let read_res = read_file_at(distro, &linux_cfg, d);
        let snap_res = probe_git_roots(distro, std::slice::from_ref(&linux_root), d);
        let _ = std::fs::remove_dir_all(&host_base);

        assert_eq!(
            read_res.expect("read_file_at special chars"),
            Some(cfg_body.to_string())
        );
        let snap = snap_res.expect("probe_git_roots special chars");
        assert_eq!(
            snap.get(&linux_cfg),
            Some(&GitPathProbe::Present {
                kind: PathKind::File,
                text: GitTextProbe::Bytes(cfg_body.as_bytes().to_vec()),
            })
        );
    }
}
