//! `svault` CLI：SessionVault 的跨语言主接口（§12 / ADR-024）。
//!
//! **stdout = NDJSON 结果**（每行一条 JSON，供 TumeFlow 子进程消费）；
//! **stderr = 日志**（env_logger 自装 sink；库本身不装 sink，见 ADR-026）。
//! 日志级别：`SVAULT_LOG`（优先）/ `RUST_LOG`，默认 `info`。

use std::collections::HashMap;
use std::io::Write;
use std::path::PathBuf;

use clap::{Parser, Subcommand};
use serde::{Deserialize, Serialize};
use session_vault::catalog::Profile;
use session_vault::cursor::Cursor;
use session_vault::logging::tag;
use session_vault::rawevent::{RawEvent, SourceLocation, SourceMode, SourceType};
// 门就是 `feature = "store"`：`run_scan_all` 的 `--write-store` 路径（task #44）现在
// 无条件用到 `Projection`，它在**所有** store 构建里都在。
//
// 📌 这里从前是三个使用点的**并集**（`run_fixture_append` / `mod tests` / 无），门写成
// `all(store, any(acceptance-fixtures+debug, test))`。那种门每加一个使用点就要重算一次，
// 而算错只在**特定 feature 组合**下现形（少了 ⇒ 某个组合编译失败；多了 ⇒ 另一个组合
// unused import 告警）。使用点覆盖到整个 store feature 之后，那个精算就该退场。
#[cfg(feature = "store")]
use session_vault::store::{ExclusionReason, Projection};
use session_vault::SourceRef;

/// `<发布号> (<提交>)`：发布版是 `2026.10.10.1 (…)`，从源码自己编的是 `dev (…)`（见 `build.rs`）。
/// 判断是哪个构建只看括号里的提交 —— 消费方的检查依赖的是它。
const VERSION: &str = concat!(
    env!("SVAULT_RELEASE"),
    " (",
    env!("SVAULT_BUILD_COMMIT"),
    ")"
);

#[derive(Parser)]
#[command(name = "svault", version = VERSION, about = "SessionVault ingestion CLI")]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// 发现本机内置 provider 的来源清单（不读内容）。
    Discover,
    /// 预检明确登记的 DSH 项目会话父目录，只枚举、选代，不读会话正文或开库。
    DshPreflight {
        /// 同一 owner/host 的已核验项目及其绝对会话父目录（可重复）。
        #[arg(long = "project-root", required = true, value_name = "PROJECT=ABSOLUTE_PATH", value_parser = parse_dsh_project_root)]
        project_roots: Vec<session_vault::dsh_provider::DshProjectRoot>,
    },
    /// 一轮增量扫描。游标默认持久化到状态文件，跨运行续扫（真正增量）。
    ///
    /// 默认**只吐 NDJSON 事件流、不写总库**。带 `--write-store` 才写 —— 见该参数。
    ScanAll {
        /// 扫描 profile。**默认随 `--write-store` 变**：只吐流时 `metadata`，
        /// 写总库时 `full`（总库按 §13.1 以 full 物化，含正文）。
        #[arg(long, value_enum)]
        profile: Option<ProfileArg>,
        /// 游标状态文件的基础路径（默认 `<data_local_dir>/svault/cursors.json`）。
        /// Antigravity CLI 的游标使用追加 `.antigravity.json` 后缀的独立文件。
        #[arg(long)]
        state: Option<PathBuf>,
        /// 无状态：忽略且不写状态文件，每次从头全量扫（调试/一次性用）。
        #[arg(long)]
        stateless: bool,
        /// 按类型筛选发现结果（可重复）。常规发现仍会枚举宿主及 WSL。
        /// 单独选择 antigravity-cli 时仅访问其配置根。--root 仅支持 jsonl。
        #[arg(long, value_enum)]
        only: Vec<SourceTypeArg>,
        /// 仅扫描指定本机绝对目录下的普通 JSONL。要求 --store，并隐含 --stateless。
        /// 跳过宿主来源发现和 WSL 挂载探测。
        #[cfg(feature = "store")]
        #[arg(long, value_name = "DIR", requires = "store", conflicts_with = "state")]
        root: Option<PathBuf>,
        /// 把扫到的事件**写进总库** —— Class-A 的写入口（TumeFlow task #44）。
        ///
        /// 🔴 **没有这个口的时候，写总库只能经 `TotalStore` 这个 Rust 库 API，
        /// 于是只有能直链 crate 的消费者做得到（实际上只有 QuotaBar）。** 后果是
        /// 「证据什么时候刷新」被绑在「哪个宿主在跑」上：只装 TumeFlow + TumeChat
        /// 的机器上总库没人写 ⇒ Class-A 恒为 0，而界面上什么都不说。
        /// 这与 `sync-snapshots`（Class-B 的写入口）是同一件事的另一半。
        ///
        /// ⚠️ 带上它之后**不再逐条吐 `event` 行**（一次全量是几个 GB 的 stdout，
        /// 而写库的调用方本来就要从库里读）。观测走每来源一条 `store_write`
        /// 加收尾的 `store_write_summary`，`source_report` 照常吐。
        ///
        /// ⚠️ **不为它加文件锁**：单写者由 SQLite 保证（`busy_timeout` +
        /// `BEGIN IMMEDIATE`，见 `store.rs::write_tx`）。再套一把文件锁会与它
        /// 各管一半，而两套锁的边界不重合时没有任何东西会报错（§13.1）。
        #[cfg(feature = "store")]
        #[arg(long)]
        write_store: bool,
        /// 总库路径（覆盖默认 `<data_local_dir>/svault/total_store.db`）。
        /// 写库时指定目标库，只读扫描时指定用于加载项目根注册表的已有库。
        #[cfg(feature = "store")]
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// 从不可变总库增量拉取 `--since` offset 之后的 `RawEvent`（NDJSON），供 TumeFlow
    /// 物化分库（P3-③ / §13.2）。**只读**总库（QuotaBar 是默认写者），游标由调用方持久化。
    /// 需 `store` feature（rusqlite）；未启用时本子命令不存在（clap 报未知子命令）。
    #[cfg(feature = "store")]
    Pull {
        /// 只拉 offset 严格大于此值的事件；首次全量同步传 `0`（默认）。
        #[arg(long, default_value_t = 0)]
        since: i64,
        /// 发哪一份投影。**默认 `all` 是刻意的**：给一个已发布 CLI 静默换掉返回内容，
        /// 按旧语义写的消费者不会报错，只会悄悄拿到不同的数据（ADR-044 决定 6 的
        /// 兼容性铁律）。想要「只发当前解析」必须显式选 `current`。
        #[arg(long, value_enum, default_value = "all")]
        projection: ProjectionArg,
        /// 本轮最多吐多少条事件（`0` = 不限，一次拉到追平总库尾）。用于把大回填切成有界批次。
        #[arg(long, default_value_t = 0)]
        limit: u64,
        /// 总库路径（覆盖默认 `<data_local_dir>/svault/total_store.db`，与 QuotaBar 写者同址）。
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// 最近活跃的 N 个会话（按**事件真实时间**降序，不是按写入顺序）。
    ///
    /// 消费者此前用 `[max_offset - N, max_offset]` 当「最近窗口」，而 `offset` 是写入
    /// 顺序 —— 一次全量重扫之后，那个窗口实测横跨九个多月、当天的会话被挤了出去。
    /// 这个子命令的存在就是让正确的做法比错误的做法更好用。
    #[cfg(feature = "store")]
    SessionsRecent {
        /// 最多返回多少个会话。
        #[arg(long, default_value_t = 20)]
        limit: usize,
        /// 只看这个 UTC 毫秒之后活跃过的会话。
        #[arg(long)]
        since_ms: Option<i64>,
        #[arg(long)]
        store: Option<PathBuf>,
        #[command(flatten)]
        stores: AllStoresArgs,
    },
    /// 指定规范项目、半开时间窗的匿名会话元数据统计（仅单库，不读正文）。
    #[cfg(feature = "store")]
    SessionRange {
        /// 匿名代号=canonical_id，可重复；两个字段均不得重复。
        #[arg(long = "project", required = true, value_name = "LABEL=ID")]
        projects: Vec<String>,
        /// UTC 毫秒，含起点。
        #[arg(long, allow_negative_numbers = true)]
        start_ms: i64,
        /// UTC 毫秒，不含终点。
        #[arg(long, allow_negative_numbers = true)]
        end_ms: i64,
        /// 统计活跃日所用的固定 UTC 偏移（分钟），默认 UTC。
        #[arg(long, default_value_t = 0, allow_negative_numbers = true)]
        day_offset_minutes: i32,
        /// 明确指定已有总库；不隐式打开默认库或副本。
        #[arg(long)]
        store: PathBuf,
    },
    /// 按会话身份读它们的**当前投影全部事件**。
    ///
    /// 与 `pull --limit N` 的差别不是效率是正确性：消费者先用 `sessions-recent` 选出
    /// 要处理的会话，再用这个命令拿它们的完整事件。用 offset 前缀去凑，选中的会话若
    /// 排在前缀之后就整个不在结果里，而且不报错 —— 只是那个会话静默消失。
    #[cfg(feature = "store")]
    SessionsRead {
        /// `<type>/<location>/<path>/<session_id>` 形式，可重复。
        #[arg(long = "session", value_name = "SPEC")]
        sessions: Vec<String>,
        /// 事件总数上界（防一个超大会话吃光内存 / LLM 上下文）。
        #[arg(long, default_value_t = 50000)]
        max_events: usize,
        /// **接着上次读**：只取 `seq` 严格大于此值的事件。
        ///
        /// 值来自上一轮该会话那条 `session_cursor` 的 `last_seq`，原样传回来即可。
        ///
        /// 🔴 **只在恰好一个 `--session` 时接受** —— `seq` 是**每个会话各自的**，
        /// 拿一个 seq 去过滤多个会话几乎总是调用方搞错了。与其在文档里叮嘱，
        /// 不如让那个组合**根本执行不了**（本仓judged：判据能进校验，就别留在注释里）。
        #[arg(long)]
        after_seq: Option<u64>,
        #[arg(long)]
        store: Option<PathBuf>,
        #[command(flatten)]
        stores: AllStoresArgs,
    },
    /// 列出删除记录（`erase` 留下的墓碑，不含正文）。消费方据它把自己索引里命中的内容删掉；
    /// 加 `--all-stores` 时合并本机库与所有副本的（删除跨库传播，ADR-027）。
    #[cfg(feature = "store")]
    Erasures {
        #[arg(long)]
        store: Option<PathBuf>,
        #[command(flatten)]
        stores: AllStoresArgs,
    },
    /// 把副本里（别的机器）的删除记录接收进本机库，并删掉本机库里命中的正文。
    /// 同步脚本每轮拉完副本后跑它：会话所属的机器经此删掉原文。可重复执行。
    #[cfg(feature = "store")]
    AdoptErasures {
        #[arg(long)]
        store: Option<PathBuf>,
        /// 副本目录（默认 `<data_local_dir>/svault/replicas`）。
        #[arg(long)]
        replicas: Option<PathBuf>,
    },
    /// 把当前投影里「同一个目录的旧写法」的 `project_root`（如 UNC 写法）改成注册表现在的写法。
    /// 受影响的来源各写一代新投影（不读源文件），消费方经 `changes` 收到替换。只改写法、不改归属。
    ///
    /// 默认只预览（只读打开，不迁移）；`--apply` 才写，写之前要确认没有别的进程开着库
    /// （先退出 QuotaBar / TumeFlow）。同一个目录的几种登记写法带着不同项目身份的不改，单列报出；
    /// 有这种写法或有来源没改成时退出码为 2，逐个列出。
    #[cfg(feature = "store")]
    Reattribute {
        /// 真的写；不加只预览。
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// 回收被当前代按内容完整覆盖的回退旧代（`docs/storage-growth.md` 第 5 项）。
    ///
    /// 回退（源文件变短、被原地改写）留下的旧源版本按设计不自动回收、`gc` 也不碰：它可能是已消失
    /// 内容的唯一副本。这里只回收**每一条**都能在当前代找到内容相同事件的那些，部分覆盖的整代留着。
    /// 每份一行（`reclaim_generation`），最后一行汇总；有份因统计之后库变了没删时退出码为 2。
    ///
    /// 默认只预览（只读打开，不迁移）；`--apply` 才删，删之前先备份、确认没有别的进程开着库
    /// （先退出 QuotaBar / TumeFlow）。删完库文件不会变小，要 `VACUUM` 才还给磁盘。
    #[cfg(feature = "store")]
    ReclaimRollbacks {
        /// 真的删；不加只预览。
        #[arg(long)]
        apply: bool,
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// 列出本机能读的总库：本机库与副本目录里的每一个（多机同步，见 `docs/linux-replica.md`
    /// 第四部分）。打不开的也列出来（`store_unavailable`），不当作不存在。
    #[cfg(feature = "store")]
    Stores {
        #[arg(long)]
        store: Option<PathBuf>,
        /// 副本目录（默认 `<data_local_dir>/svault/replicas`）。
        #[arg(long)]
        replicas: Option<PathBuf>,
    },
    /// 会话自己记下的仓库远端及其 `git:` 身份 —— 目录搬走之后仍拿得到。
    ///
    /// 回源读会话文件，不碰总库。id 与 `roots` 的 `canonical_id` 同一套规则，
    /// 但出处是会话记录、不是对 checkout 的探测。只有 codex 会话记远端。
    SessionOrigin {
        /// 与 `sessions-read` 同形：`<type>/<location>/<path>/<session_id>`，可重复。
        #[arg(long = "session", value_name = "SPEC", required = true)]
        sessions: Vec<String>,
    },
    /// 返回总库中每个 snapshot source 的最新版本，供 TumeFlow Class-B 主路径消费。
    #[cfg(feature = "store")]
    Snapshots {
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// 枚举本机的 Class-B 状态制品（CLAUDE.md / AGENTS.md / 项目 memory）并把它们
    /// 的快照同步进总库 —— **写入侧的对外出口**。
    ///
    /// 🔴 没有这个口的时候，同步只能经 `TotalStore::sync_snapshots` 这个 Rust 库
    /// API，于是**只有能直链 crate 的消费者做得到**（实际上只有 QuotaBar）。后果：
    /// 「记忆的证据层什么时候刷新」被绑在「那个宿主有没有在跑」上 —— 只装
    /// TumeChat 的用户永远刷不到，而界面上什么都不会说。
    ///
    /// ⚠️ 输出里的 `unreachable` **不是**「那里没有素材」。一个权限拒绝或停掉的
    /// WSL 发行版会让整个位置问不成，而 `sync_snapshots` 把「本轮没出现的来源」
    /// 当作已消失处理 —— 调用方必须据此决定要不要信任这一轮。
    #[cfg(feature = "store")]
    SyncSnapshots {
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// 总库记下的项目根（ADR-050 注册表）—— **项目身份的唯一对外出口**。
    ///
    /// 没有这个口的时候，只有能直链 Rust crate 的消费者拿得到注册表，走 CLI 的那些
    /// 只能自己再发现一遍。实测的后果：同一个项目在记忆库里存成两个身份，各自
    /// 持有一半的记忆且互相看不见。
    ///
    /// 🔴 **不做命名空间翻译。** 给出的是注册表里的原始形式（可能是 `C:\…`，也可能
    /// 是 `wsl:<distro>:/…`）。翻译成「消费方能打开的物理路径」是它自己的事 ——
    /// 在这里替它猜，等于把宿主视野的假设烧进一个跨进程接口。
    /// 把本机总库主密钥写进一个**新建**的受保护文件（已存在就拒绝），给同一个用户的另一台设备
    /// 导入（多机同步：同一个用户的设备共用一把主密钥）。密钥只落进这个文件，不上屏、不进日志；
    /// 导入完请删掉它。
    #[cfg(feature = "store")]
    KeyExport {
        #[arg(long)]
        to: PathBuf,
    },
    /// 把 `key-export` 导出的主密钥装进本机：OS 密钥链；设了 `SVAULT_KEY_FILE` 则新建那个文件。
    ///
    /// 本机已有**另一把**钥匙时拒绝：装上新的，旧钥匙加密的数据就再也打不开 —— 要换，加 `--rekey`。
    /// 本机总库（或 `--store` 指的库）存在时，先确认这把钥匙打得开它；输出里
    /// `verified_against_store` 说明这一步做没做。
    #[cfg(feature = "store")]
    KeyImport {
        #[arg(long)]
        from: PathBuf,
        #[arg(long)]
        store: Option<PathBuf>,
        /// 本机已有另一把钥匙时，把本机总库换到这把钥匙下（`TotalStore::rekey`）：旧钥匙先备份，
        /// 数据密钥在一个事务里改包，最后才换本机的钥匙。**先退出 QuotaBar / TumeFlow**；
        /// Windows 上库被别的进程开着会拒绝。断了重跑即可。
        #[arg(long)]
        rekey: bool,
    },
    /// 本库的标识（多机同步用，见 `docs/linux-replica.md` 第四部分）：
    /// `{"kind":"store_info","store_id":"<32 位十六进制>"}`。
    ///
    /// `store_id` 为 `null` = 这份库还没被认识标识的写入方打开过；只读打开不补写它。
    #[cfg(feature = "store")]
    StoreInfo {
        #[arg(long)]
        store: Option<PathBuf>,
    },
    #[cfg(feature = "store")]
    Roots {
        #[arg(long)]
        store: Option<PathBuf>,
        /// 额外报出**同一个物理目录被登记了几次**（ADR-050 决定 9 的度量）。
        ///
        /// 🔴 报**两个**数，别只看第一个：`duplicate_directories`（应降到 0）与
        /// `distinct_checkouts`（同一项目的不同 checkout，**合法，不该变**）。
        /// 只看前者的话，后者一旦被误读成「还没修干净」，下一个人就会去合并它。
        #[arg(long)]
        duplicates: bool,
    },
    /// 把路径反查成项目身份 —— **只读**，`roots` 的读侧配套。
    ///
    /// ## 为什么 `roots` 不够
    ///
    /// `roots` 给的是注册表里的**原始写法**，而消费方手上的路径来自别处：会话记的
    /// `cwd`、用户点的目录。两者指同一个目录却对不上是常态 —— 注册表存
    /// `wsl:<distro>:/home/…`（从 Windows 侧发现），而**在那个发行版里跑**的会话
    /// 记的是裸 `/home/…`。直接比较不匹配，**而且不报错**，只表现成「这条会话没有项目」。
    ///
    /// 🔴 实测（2026-09-01，一台开发机）：281 条 codex 会话里 **31 条**栽在这一条，
    /// 其中包括项目搬家**之后**新开的那几条 —— 不是历史债，是每个在发行版里跑的
    /// 会话都会中招的活缺陷。
    ///
    /// 消费方自己补这条归一化是能补的，代价是同一条规则出现 N 份 —— 本仓为
    /// 「同一条规则两处实现」付过多次代价。所以出口开在这里。
    ///
    /// ⚠️ **不做相似度猜测。** 叶子名相同不算证据（实测：`473` / `5670` 这类数字
    /// 会撞进完全无关的仓库）。认不出来就报 `unknown`，那是正确答案。
    #[cfg(feature = "store")]
    Attribute {
        /// 要反查的路径，可重复给。
        #[arg(long = "path", required = true)]
        paths: Vec<String>,
        /// 展开裸 Linux 路径用的候选发行版，可重复给。
        /// **不给则从注册表里已有的 `wsl:<distro>:` 根自动推**（那是本机实际见过的）。
        #[arg(long = "distro")]
        distros: Vec<String>,
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// 这台机器上有哪些**记忆根**（`~/.claude` + `~/.codex` 对），含每个 WSL 发行版。
    ///
    /// 与 `roots` 是两件事，别混：`roots` 回答「**事件被归因到**哪些项目根」（读总库）；
    /// 本命令回答「**agent 的记忆装在哪些 home 里**」（探这台机器）。前者是历史，
    /// 后者是现状，两者的集合可以完全不同。
    ///
    /// 存在的理由：这条规则此前只在 QuotaBar 里有一份，TumeFlow 够不到，于是它在
    /// 拿不到宿主传参时**回落到自己那一个 local 根** —— 「这台机器只有本机根」与
    /// 「宿主没告诉我」在调用点长得一模一样，WSL 里的记忆被静默漏掉。
    ///
    /// 🔴 **输出含 `unreachable` 行，消费方不得把它读作「那里没有根」。**
    /// 一个卡住的 WSL 与一台没装 WSL 的机器**必须**能被分开 —— 上游那份是
    /// `list_distros().unwrap_or_default()`，两者返回完全相同的东西。
    MemoryRoots {
        /// 覆盖 `%USERPROFILE%`（测试用；不传则读环境变量）。
        #[arg(long)]
        userprofile: Option<String>,
        /// 整轮预算上限（秒）。每次 `wsl.exe` 调用从中扣，耗尽即不再发起。
        #[arg(long, default_value = "60")]
        timeout_secs: u64,
    },
    /// 打印本机总库的默认路径 —— 就这一件事。
    ///
    /// 为什么需要它：消费方**不能自己推这个路径**。它是
    /// `dirs_next::data_local_dir()/svault/total_store.db`，而 Python 对
    /// 「data_local_dir」的理解与 Rust 的 `dirs_next` 不一致 —— 各推各的就是又一处
    /// 跨语言「必须推出同一个值」的接缝（ADR-045 那个 `<user>` 标签是它的判例）。
    ///
    /// 多数命令不需要它：不传 `--store` 时它们各自默认到同一个地方。需要它的是
    /// **必须显式指名**的那些 —— 比如不可逆的擦除，它的确认框应当告诉用户
    /// 「这还会从哪个库里删」。
    ///
    /// ⚠️ 只回答「默认在哪」，**不保证那儿有文件**。存不存在是另一个问题，
    /// 由调用方自己探 —— 在这里替它探，等于把两个答案压进一个出口。
    StorePath,
    /// 投影替换的变更流（ADR-044 决定 6）。
    ///
    /// 只读「当前投影」不足以让消费者收敛：一次重投影把 `{A,B}` 换成 `{A}` 之后，
    /// 增量流最多重发 A，**没有任何记录要求删除已物化的 B**。这条流补的就是那半边。
    ///
    /// `--since-seq` 是这条流自己的游标，与 `pull --since` 的 offset 无关。
    #[cfg(feature = "store")]
    Changes {
        #[arg(long, default_value_t = 0)]
        since_seq: i64,
        #[arg(long, default_value_t = 1000)]
        limit: usize,
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// 回收**已被取代且来源明确**的投影（ADR-044 决定 7）。
    ///
    /// 只碰台账里 `origin = 'reparse'`、与当前头同一个源版本、且不是当前头的那些。**不碰**
    /// 回退之前那些源版本里的任何投影、`rollback`（两者都是磁盘上已消失内容的唯一副本）
    /// 与 `unknown`（ADR-044 之前产生、无从判断当初是回退还是重解析的行）。2026-10-29
    /// 之前的版本缺「同一个源版本」这一条，会把回退留下的旧代当候选删掉。
    ///
    /// 决定 2 落地后不再产生新的被取代投影，所以这基本是一次性清扫。**不自动执行**
    /// —— 它删的是历史，该由人按一次按钮。
    #[cfg(feature = "store")]
    Gc {
        /// 只统计不删。
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// 用户主动彻底删除：同一事务写不含正文的墓碑并物理删除命中事件（ADR-027）。
    #[cfg(feature = "store")]
    Erase {
        #[arg(long, value_enum)]
        scope: EraseScopeArg,
        #[arg(long)]
        key: String,
        /// 防止误调用；编排方必须显式传入 `ERASE`。
        #[arg(long)]
        confirm: String,
        #[arg(long)]
        store: Option<PathBuf>,
    },
    /// 仅用于 ADR-027 隔离验收构建；正式发布不包含此命令。
    #[cfg(all(feature = "acceptance-fixtures", debug_assertions))]
    #[command(hide = true)]
    FixtureAppend {
        #[arg(long)]
        event_file: PathBuf,
        #[arg(long)]
        store: PathBuf,
    },
}

/// `sessions-read` / `sessions-recent` 的多库合读开关。
#[cfg(feature = "store")]
#[derive(clap::Args, Default)]
struct AllStoresArgs {
    /// 在本机库与副本目录里的每个库中找（多机同步，见 `docs/linux-replica.md` 第四部分）。
    /// 同一会话出现在几个库里时，取当前投影事件最多的那份，一样多取 `store_id` 小的 ——
    /// 只看内容与库标识，在哪台机器上读都挑出同一份。
    #[arg(long)]
    all_stores: bool,
    /// 副本目录（默认 `<data_local_dir>/svault/replicas`）。只在 `--all-stores` 时用。
    #[arg(long)]
    replicas: Option<PathBuf>,
}

/// `pull --projection` 的取值。
///
/// `all` = 历史上所有投影（旧语义，默认）；`current` = 只发每个源文件的当前投影。
/// 一次重投影之后两者差别巨大：`all` 会把同一批会话发两遍（旧解析 + 新解析），
/// 消费者若不自己按身份去重就会把同一段历史物化两次。
#[cfg(feature = "store")]
#[derive(Clone, Copy, clap::ValueEnum)]
enum ProjectionArg {
    All,
    Current,
}

#[cfg(feature = "store")]
#[derive(Clone, Copy, clap::ValueEnum)]
enum EraseScopeArg {
    Session,
    SourcePath,
    ProjectRoot,
}

#[cfg(feature = "store")]
impl From<EraseScopeArg> for session_vault::TombstoneScope {
    fn from(value: EraseScopeArg) -> Self {
        match value {
            EraseScopeArg::Session => Self::Session,
            EraseScopeArg::SourcePath => Self::SourcePath,
            EraseScopeArg::ProjectRoot => Self::ProjectRoot,
        }
    }
}

/// `--only` 的取值。与 [`SourceType`] 一一对应。
#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
enum SourceTypeArg {
    ClaudeCode,
    Codex,
    Cursor,
    Gemini,
    AntigravityCli,
    Jsonl,
}

impl From<SourceTypeArg> for SourceType {
    fn from(a: SourceTypeArg) -> Self {
        match a {
            SourceTypeArg::ClaudeCode => SourceType::ClaudeCode,
            SourceTypeArg::Codex => SourceType::Codex,
            SourceTypeArg::Cursor => SourceType::Cursor,
            SourceTypeArg::Gemini => SourceType::Gemini,
            SourceTypeArg::AntigravityCli => SourceType::AntigravityCli,
            SourceTypeArg::Jsonl => SourceType::Jsonl,
        }
    }
}

#[derive(Clone, Copy, clap::ValueEnum)]
enum ProfileArg {
    Metadata,
    Full,
}

impl From<ProfileArg> for Profile {
    fn from(p: ProfileArg) -> Self {
        match p {
            ProfileArg::Metadata => Profile::Metadata,
            ProfileArg::Full => Profile::Full,
        }
    }
}

/// 一行 NDJSON 输出包络。`kind` 区分记录类型，下游按 `kind` 分流。
#[derive(Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum Out<'a> {
    #[cfg(feature = "store")]
    SessionRange {
        report: &'a session_vault::store::SessionRangeReport,
    },
    DshPreflight {
        projects: &'a [session_vault::dsh_provider::DshProjectPreflight],
    },
    /// discover 产物。枚举直接 serde 序列化为稳定 snake_case（`claude_code` 等），
    /// 与 `RawEvent` 的序列化一致——不再用 `{:?}` Debug 输出 Rust 变体名。
    Source {
        source_type: SourceType,
        source_location: SourceLocation,
        source_mode: SourceMode,
        path: String,
        /// 🔴 **这份来源是什么类别** —— 让消费方在**发现阶段**就能决定
        /// 「要不要同步它」，而不必先把内容拉进来才知道类别。
        ///
        /// 判例（2026-09-02）：一个消费方需要排除 `tasks`（386 条待办清单，
        /// 人刚判过「状态清单不该进长期记忆」），但保留同一次 `discover` 里的
        /// `skills` / `plans` / `history`。**过去它做不到** —— 类别只出现在
        /// `snapshots` 的 `RawEvent.artifact_kind` 里，那已经是内容阶段了。
        ///
        /// ⚠️ 值一直存在于 `DiscoveredSource`，只是**没往外发**。
        /// `AppendLog` 没有类别（它是会话流，不是状态快照）⇒ `null`。
        #[serde(skip_serializing_if = "Option::is_none")]
        artifact_kind: Option<String>,
    },
    /// scan 产出的一条归一化事件（TumeFlow 依赖的事件流契约）。
    Event { event: &'a RawEvent },
    /// `store-path` 的唯一一行：本机总库的默认路径。
    StorePath { path: &'a str },
    /// `key-export` 的唯一一行：钥匙写到了哪个文件（不含钥匙本身）。
    #[cfg(feature = "store")]
    KeyExported { path: String },
    /// `key-import` 的唯一一行。`verified_against_store = false` = 没有库可验，不是验过了。
    #[cfg(feature = "store")]
    KeyImported {
        outcome: &'static str,
        verified_against_store: bool,
    },
    /// `key-import --rekey` 的唯一一行。`previous_key_backup` 是旧钥匙备份的位置（不含钥匙），
    /// 本机原本就是这把钥匙时为 `null`；`rewrapped > 0` 而 `outcome = "healed"` 表示补改了遗留。
    #[cfg(feature = "store")]
    KeyRekeyed {
        outcome: &'static str,
        rewrapped: usize,
        already: usize,
        previous_key_backup: Option<String>,
    },
    /// `store-info` 的唯一一行。`store_id` 缺失时输出 `null`，不省略这个键。
    #[cfg(feature = "store")]
    StoreInfo { store_id: Option<String> },
    /// `memory-roots` 的一行：一个 agent home 对 + 宿主到它的前缀。
    MemoryRoot {
        location: &'a str,
        claude_home: &'a str,
        codex_home: &'a str,
        fs_prefix: &'a str,
    },
    /// 🔴 某个位置**没问成** —— 消费方不得把它读作「那里没有根」。
    ///
    /// 与根走同一个流是有意的：分成两个流（或只往 stderr 记一句）等于赌消费方会去
    /// 看另一处，而它多半不会 —— 本仓已有判例（sidecar 的写盘失败挪进 `daemon.log`
    /// 之后，宿主再没读过那行，坏了三天没人知道）。
    MemoryRootUnreachable { location: &'a str, reason: &'a str },
    /// `memory-roots` 收尾摘要。**`unreachable > 0` 时 `roots` 是一份不完整的答案。**
    MemoryRootsSummary { roots: usize, unreachable: usize },
    /// 一次 Class-B 同步的结果。**`unreachable` 与「没有素材」是两件事**，
    /// 所以它是独立字段而不是「更短的 sources 列表」。
    ///
    /// 与它的唯一构造点 `run_sync_snapshots` 同门 —— 不门控则不带 `store` 的构建里
    /// 它是死变体（`dead_code` 告警）。
    #[cfg(feature = "store")]
    SyncSnapshotsSummary {
        /// 这一轮**枚举到**的来源数。
        sources: usize,
        /// 内容变了、写进新一版快照的来源数。
        changed: u64,
        /// 内容没变、跳过的。
        unchanged: u64,
        /// 🔴 **读失败的来源** —— 与 `unreachable` 不同：那个是「位置/项目根问不成」，
        /// 这个是「文件在，但读它炸了」。两者都不是「没有素材」。
        failed: u64,
        /// 写进总库的事件条数。
        appended: u64,
        unreachable: usize,
    },
    /// 没问成的那些，逐条报出来 —— 一个只给计数的摘要说不出「是哪个位置」。
    #[cfg(feature = "store")]
    SyncUnreachable { reason: &'a str },
    SourceReport {
        report: &'a session_vault::report::SourceReport,
        /// 新来源的流式消费者按此区分替换和追加；老来源保持原 NDJSON 形状。
        #[serde(skip_serializing_if = "Option::is_none")]
        replacement: Option<&'static str>,
    },
    Summary {
        sources: usize,
        events: u64,
        /// 游标状态是否成功落盘：`Some(true/false)`；`None` = stateless（未持久化）。
        /// `false` 时进程以非 0 退出——下游据此知道本轮增量游标**未推进**，需重试或预期重复。
        state_saved: Option<bool>,
        /// 这一轮**打不打算**写总库（`--write-store`）。
        ///
        /// 🔴 与「写了 0 条」是两件事，所以它是独立字段而不是「`written_events` 恰为 0」。
        /// 一个只报数字的摘要说不出「这轮压根没往库里写」—— 而那正是 Class-A 恒为 0
        /// 时最需要先分清的一件事。
        wrote_store: bool,
        /// 真正写进库的事件条数。`null` = 这轮不写库（不是「写了 0 条」）。
        written_events: Option<u64>,
        /// 有几个来源没写进去。`> 0` 时本轮**不完整**且进程以 3 退出。
        write_failures: Option<u64>,
        /// 计划说「这一轮别写」的来源数：没读成 / 主动拒绝坏行 / 降级到零好行。
        ///
        /// 🔴 **与 `write_failures` 分开**：那是我们想写而没写成（要重试），
        /// 这是我们**决定**不写（下轮自然重来）。压成一个数就没法判断该不该报警。
        held_sources: Option<u64>,
        /// 枚举到、但**不由这条路写**的快照来源数。
        ///
        /// Class-B 的写入口是 `sync-snapshots`（另一套枚举 + 另一套变更检测）。
        /// 报出来是因为「这轮写了 0 条快照」不该被读成「本机没有快照来源」。
        snapshot_sources: Option<u64>,
        /// 🔴 项目根注册表是空的 ⇒ 本轮每条事件的 `project_root` 都是 `Unattributed`。
        /// 它是个**说得出口但没用**的答案，与「这台机器上确实没有项目」长得一样，
        /// 所以进摘要而不只是一行日志。
        roots_empty: bool,
        #[serde(skip_serializing_if = "Option::is_none")]
        roots_unavailable: Option<&'a str>,
        #[serde(skip_serializing_if = "<[_]>::is_empty")]
        discovery_unreachable: &'a [String],
    },
    /// `scan-all --write-store`：一个来源的事件落库了。
    ///
    /// `mode` 与总库 `projections.origin` 记的理由是**同一个词**
    /// （复用 `Projection::origin_key`），所以线上的 `mode` 可以直接和库里的台账对上。
    #[cfg(feature = "store")]
    StoreWrite {
        source_path: &'a str,
        /// `append` / `rollback` / `reparse`。
        mode: &'static str,
        /// `clean` / `degraded` / `poison_line` / `unknown` —— 与 QuotaBar 写进
        /// `record_sync_outcome` 的**同一组串**（同一个 `QualityState::key`）。
        quality: &'static str,
        appended: u64,
        /// 库里已有、被 `INSERT OR IGNORE` 跳过的 —— 与宿主并行扫同一批文件时这个数很大，
        /// **那是正常的**（两个写者各自扫、去重收口），不是错误。
        skipped_dup: u64,
        /// 命中墓碑（用户删过）而被拒的 —— 与 `skipped_dup` 分开，两者处置完全不同。
        skipped_erased: u64,
        /// 头是否指向了新的 `(source_revision, projection_revision)`。
        /// `false` + `mode != append` = 这次被 token 幂等短路了（同一次操作的重放）。
        head_moved: bool,
        superseded_removed: u64,
        /// `[before, after]` = 新投影比被它取代的那份少了事件。此时旧投影**没删**。
        #[serde(skip_serializing_if = "Option::is_none")]
        loses_events: Option<[u64; 2]>,
    },
    /// 🔴 一个来源**没**写进库。它必须是独立的一行，而不是让 `store_write` 缺席 ——
    /// 「没出现」在 NDJSON 里读作什么，取决于消费方记不记得去数，而它多半不会。
    #[cfg(feature = "store")]
    StoreWriteFailed {
        source_path: &'a str,
        reason: &'a str,
    },
    /// 计划说**这一轮不动这个来源的投影**（`CommitPlan` 给出 `StoreAction::Preserve`）。
    ///
    /// 三种情形共用这一行，靠 `quality` 分辨 —— 它们的处置对用户完全不同：
    /// `unknown` = 没读成（等一等 / 查权限），`poison_line` = 读到了但我们主动拒绝
    /// 这一批（去看那一行），`degraded` = 有坏行且**一个好行都没剩**（整代替换会
    /// 用空的覆盖非空的，所以宁可不动）。
    ///
    /// 🔴 它**不是**失败，不进退出码：三种都会在下一轮从同一个偏移重来。
    /// 报成失败会让常态运行里全是红叉，而红叉多了就没人看了。
    #[cfg(feature = "store")]
    StoreHeld {
        source_path: &'a str,
        quality: &'static str,
        #[serde(skip_serializing_if = "Option::is_none")]
        detail: Option<&'a str>,
    },
    /// `pull` 产出的一条带 `offset` 的总库事件（P3-③）。`offset` 是消费者（TumeFlow）
    /// 持久化的**游标 token**：下次 `pull --since <offset>` 从此续拉。比 `Event` 多 `offset`，
    /// 因为增量同步靠 offset 定位，而 `scan` 的事件流靠各来源游标、无全局 offset。
    ///
    /// `store_id` 只在多库合读（`--all-stores`）时出现：`offset` 是那个库自己的。
    #[cfg(feature = "store")]
    Pulled {
        offset: i64,
        event: &'a RawEvent,
        #[serde(skip_serializing_if = "Option::is_none")]
        store_id: Option<&'a str>,
    },
    /// `pull` 收尾摘要。消费者据 `last_offset` 持久化游标、据 `caught_up` 判断是否已追平总库尾。
    /// `caught_up=false` 仅因 `--limit` 截断（可能还有），消费者据此决定是否再拉一轮。
    #[cfg(feature = "store")]
    PullSummary {
        /// 本轮请求的起点（回显入参）。
        since: i64,
        /// 本轮吐出的最大 offset（无事件时 = `since`）——消费者据此推进游标。
        last_offset: i64,
        /// 本轮吐出的事件条数。
        events: u64,
        /// 当前总库最大 offset（信息性：宿主可显示「落后多少」）。
        store_max_offset: i64,
        /// 是否已读尽 `since` 之后的可读事件（`false` = 被 `--limit` 截断，需再拉）。
        caught_up: bool,
        /// 读的是哪个库（多机时游标按它分开记）。`null` = 这个库还没被认识标识的写入方打开过。
        store_id: Option<String>,
    },
    /// `sessions-recent` 的一行。`last_occurred_at_unix_ms = null` = 这个会话的事件
    /// 全都没有可解析的时间 —— 它排在最后但**照常返回**，因为「不知道什么时候发生」
    /// 是需要被看见的事实，不是「很久以前」。
    #[cfg(feature = "store")]
    RecentSession {
        source_type: String,
        source_location: String,
        source_path: String,
        session_id: String,
        last_occurred_at_unix_ms: Option<i64>,
        first_occurred_at_unix_ms: Option<i64>,
        events: u64,
        /// 只在 `--all-stores` 时出现：这一行取自哪个库。
        #[serde(skip_serializing_if = "Option::is_none")]
        store_id: Option<String>,
    },
    /// `stores_searched` / `stores_unavailable` 只在 `--all-stores` 时出现。
    #[cfg(feature = "store")]
    RecentSessionsSummary {
        sessions: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        stores_searched: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stores_unavailable: Option<usize>,
    },
    /// `sessions-read` 的收尾摘要。`truncated = true` 说明撞到了 `--max-events`
    /// 上界，**还有事件没发** —— 消费者必须据此判断结果是否完整，而不是默认它完整。
    #[cfg(feature = "store")]
    SessionsReadSummary {
        sessions: usize,
        events: u64,
        /// ⚠️ **全局的**「有没有任何会话被截断」，保留原语义不动（既有消费方在读它）。
        /// 要知道**哪个**会话没读完、以及从哪接着读，看 `session_cursor` 行。
        truncated: bool,
        /// 只在 `--all-stores` 时出现：找了几个库、几个库打不开。`stores_unavailable > 0` 时，
        /// 某个会话 `found_in = 0` 说的是「这台机器这一轮核不了」，不是「没有这个会话」。
        #[serde(skip_serializing_if = "Option::is_none")]
        stores_searched: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stores_unavailable: Option<usize>,
    },
    /// `sessions-read` 里**每个会话各一行**：它这一轮读到哪、还有没有、怎么接着读。
    ///
    /// 🔴 它存在的理由是 `SessionsReadSummary.truncated` answers 不了的那个问题：
    /// **哪一个**会话没读完。N 个会话压成一个布尔，消费方只能重读全部。
    #[cfg(feature = "store")]
    SessionCursor {
        /// 原样回显入参 `--session` 的那一条 —— 批量调用时消费方靠它对号。
        session: String,
        /// 这一轮交付了几条事件。
        events: u64,
        /// 🔴 **三态**：`true` 还有、`false` 查过了没有、**`null` 没查**
        /// （预算在轮到它之前就用尽了）。`null` 与 `false` 混为一谈就会让消费方
        /// 把「没查」当成「读完了」，从此再不来取。
        has_more: Option<bool>,
        /// 续读游标：下一轮 `--after-seq` 原样传它。`null` = 这一轮一条都没取到。
        last_seq: Option<u64>,
        /// 本轮最后一个**成功解码**事件的 `occurred_at` —— 按时刻记进度的消费方
        /// 用它零翻译，不必把 offset 反查成时间。
        last_occurred_at: Option<String>,
        /// 🔴 取到了但**解不开**的行数。与「没有这些行」是两件事 ——
        /// 不报的话，一段密钥异常会被读成一段空历史。
        decode_failed: usize,
        /// 只在 `--all-stores` 时出现：读的是哪个库（`null` = 哪个库里都没有它）。
        #[serde(skip_serializing_if = "Option::is_none")]
        store_id: Option<Option<String>>,
        /// 只在 `--all-stores` 时出现：几个库里有这个会话。
        #[serde(skip_serializing_if = "Option::is_none")]
        found_in: Option<usize>,
        /// 只在 `--all-stores` 时出现：某个库里有删除记录盖住了它（按会话或文件路径）——
        /// 这时不发它的事件。与「找不到」「原文变了」都是不同的事。
        #[serde(skip_serializing_if = "Option::is_none")]
        erased: Option<bool>,
    },
    /// `stores` 的一行：一个打开了的库（本机库或副本）。
    #[cfg(feature = "store")]
    Store {
        role: &'static str,
        path: String,
        store_id: Option<String>,
        max_offset: i64,
        events: u64,
    },
    /// `stores` 的一行：一个打不开的库。**不是「没有这个库」**：它在那儿，这一轮读不了。
    #[cfg(feature = "store")]
    StoreUnavailable {
        role: &'static str,
        path: String,
        reason: String,
    },
    #[cfg(feature = "store")]
    StoresSummary { stores: usize, unavailable: usize },
    /// `erasures` 的一行：一条删除记录。`--all-stores` 时同一 `(scope, key)` 只发一行，
    /// 取最早删的那条，`store_id` 是它所在的库。
    #[cfg(feature = "store")]
    Erasure {
        scope: &'static str,
        key: String,
        tombstoned_at: i64,
        store_id: Option<String>,
    },
    #[cfg(feature = "store")]
    ErasuresSummary {
        erasures: usize,
        #[serde(skip_serializing_if = "Option::is_none")]
        stores_searched: Option<usize>,
        #[serde(skip_serializing_if = "Option::is_none")]
        stores_unavailable: Option<usize>,
    },
    /// `adopt-erasures` 的唯一一行。`replicas_unavailable > 0` 时这一轮没收全，下一轮再收。
    #[cfg(feature = "store")]
    AdoptErasuresSummary {
        adopted: u64,
        already: u64,
        deleted_events: u64,
        replicas_searched: usize,
        replicas_unavailable: usize,
    },
    /// `reattribute` 每种要改的写法一行：改写前用它的当前事件数与来源数。
    #[cfg(feature = "store")]
    Respelling {
        from: String,
        to: String,
        events: u64,
        sources: u64,
    },
    /// `reattribute` 没改的写法，每种一行：注册表里这个目录的几种写法（`spellings`）带着不同的项目身份，不猜。
    #[cfg(feature = "store")]
    ReattributeAmbiguous {
        from: String,
        spellings: Vec<String>,
        events: u64,
        sources: u64,
    },
    /// `reattribute` 没改成的来源，每个一行；它的当前投影原样保留。
    #[cfg(feature = "store")]
    ReattributeSkip {
        source_type: String,
        source_location: String,
        source_path: String,
        reason: String,
    },
    /// `reattribute` 的最后一行。`dry_run` 时后两个数是「将会」。
    #[cfg(feature = "store")]
    ReattributeSummary {
        respellings: usize,
        ambiguous: usize,
        sources_rewritten: u64,
        events_written: u64,
        skipped: usize,
        dry_run: bool,
    },
    /// `reclaim-rollbacks` 回收（预览时：将会回收）的每份旧代一行。
    #[cfg(feature = "store")]
    ReclaimGeneration {
        source_type: String,
        source_location: String,
        source_path: String,
        source_revision: i64,
        projection_revision: i64,
        events: u64,
        bytes: u64,
    },
    /// `reclaim-rollbacks` 的最后一行。`dry_run` 时前三个数是「将会」；`kept` 是没被完整覆盖、留着的份数。
    #[cfg(feature = "store")]
    ReclaimSummary {
        generations: usize,
        events: u64,
        bytes: u64,
        kept: u64,
        changed_meanwhile: u64,
        dry_run: bool,
    },
    /// `session-origin` 每个会话一行。
    SessionOrigin {
        /// 原样回显入参 `--session`。
        session: &'a str,
        /// `recorded` / `not_recorded` / `source_missing` / `unreadable`。
        verdict: &'static str,
        repository_url: Option<String>,
        canonical_id: Option<String>,
        error: Option<String>,
    },
    SessionOriginSummary {
        sessions: usize,
        recorded: usize,
        not_recorded: usize,
        source_missing: usize,
        unreadable: usize,
    },
    #[cfg(feature = "store")]
    Snapshot { offset: i64, event: &'a RawEvent },
    /// 最新快照里被排除的一条。`reason`：`source_gone`（源文件确认不在或已不是
    /// 普通文件）/ `decode_failed`（行在、解不开 —— **不是**删了）。
    #[cfg(feature = "store")]
    SnapshotExcluded {
        offset: i64,
        source_type: &'a str,
        source_location: &'a str,
        source_path: &'a str,
        reason: &'static str,
        error: Option<&'a str>,
    },
    /// `snapshots + source_gone + decode_failed` = 参与判定的最新快照行数。
    #[cfg(feature = "store")]
    SnapshotSummary {
        snapshots: u64,
        source_gone: usize,
        decode_failed: usize,
        /// `snapshots` 里存在性**没问成**、保守留下的条数。
        kept_unverified: usize,
    },
    /// `roots` 的一行。
    #[cfg(feature = "store")]
    ProjectRoot {
        root_key: String,
        root_path: String,
        root_source: String,
        first_seen_ms: i64,
        last_seen_ms: i64,
        /// 同一个根的其它等价写法 —— 消费方手上的路径未必是注册表存的那种形式。
        /// 见 `store::ProjectRootRow::aliases`（含「为什么 `/mnt/…` 不在里面」）。
        aliases: Vec<String>,
        /// 跨系统身份（git origin 归一化）。**与 `aliases` 收敛的是两件不同的事**：
        /// 别名管「同一条路径的不同写法」，这个管「不同路径上的同一个 repo」
        /// （Windows 一份 checkout + WSL 一份）。见 `store::ProjectRootRow::canonical_id`。
        canonical_id: Option<String>,
        /// 这个根在 Claude 侧**可能**的 `projects/<enc>` 目录名（每种写法各一个）。
        ///
        /// 🔴 **给出来，消费方就不必解码。** 解码要探盘消歧（`-` 既可能是分隔符
        /// 也可能是名字的一部分），而编码是纯字符串变换 —— 把问题倒过来之后，
        /// 「哪个目录属于哪个项目」变成一次**存在性检查**。TumeFlow 曾自己实现
        /// 解码，与 Rust 那份漂开过（2026-08-14 实测）。
        claude_project_dirs: Vec<String>,
        /// 宿主**能打开**的那个写法；`null` = 给不出。
        ///
        /// 🔴 规范形 `wsl:<d>:/…` 是标识符不是路径；裸 Linux 路径在 Windows 上会被
        /// 当成当前盘的相对路径（**打开错的东西**，比报错更坏）。所以这里宁可给
        /// `null` 也不拿它们冒充。
        host_path: Option<String>,
        /// 身份探测的结论 —— 回答 `canonical_id` 为 `null` 时**为什么**没有。
        ///
        /// `not_probed`（还没扫到，**等**）／`resolved`（问到了）／
        /// `no_identity`（**确认**不属于任何仓，**接受**）／
        /// `unresolved`（**没问成**，**重试**，且**绝不据此做删除类决定**）。
        ///
        /// 🔴 上面那三个 `null` 从前长得一模一样（本机 20 个根：1 个是「确认没有」、
        /// 3 个是「没问成」）—— 见 `store::IdentityVerdict`。
        identity_verdict: &'a str,
        /// 判决的理由；`resolved` / `not_probed` 没有。
        identity_detail: Option<String>,
    },
    /// `roots --duplicates` 的一行 —— 一组指向同一个物理目录的根。
    #[cfg(feature = "store")]
    #[serde(rename = "directory_group_out")] // 线上 kind 已发布，不随变体名改
    DirectoryGroup {
        canonical_id: String,
        /// 注册表里的原始写法。**长度 > 1 就是决定 9 要消除的重复。**
        roots: Vec<String>,
        /// 凭什么判为同一个目录：`observed`（登记的写法 / aliases / 挂载表换算 ——
        /// 都是事实）或 `guess`（只有把裸路径展开成某个发行版的规范形才相交 ——
        /// **推测**）。🔴 **写入侧只该合 `observed`**：注册表故意不记「这条根从哪
        /// 发现」，所以裸路径属于哪个发行版是问不出来的。
        basis: &'a str,
    },
    /// `roots --duplicates` 报出的一处**歧义**：相交但身份不同 —— 只报不合。
    #[cfg(feature = "store")]
    DirectoryAmbiguity {
        left: String,
        right: String,
        left_id: String,
        right_id: String,
    },
    /// `attribute` 的一行 —— 一条路径的身份判决。
    ///
    /// 🔴 **五态各有自己的名字**，不压成「有身份 / 没身份」：
    /// `resolved`（认出来了）／`no_identity`（**确认**那个仓没有 remote，**接受**）／
    /// `identity_unavailable`（找到根了，身份这一轮**没问成**，**等或重试**）／
    /// `ambiguous`（同样具体的两个根身份不同，**不猜**）／
    /// `unknown`（没有任何已知根盖住它）。
    /// 压成两态就又造一个「没问成长得像没有」，而这五种的下一步完全不同。
    ///
    /// ⚠️ `no_identity` 与 `identity_unavailable` 曾经是同一个判决 —— 那让消费方
    /// 按「确认没有，接受」处理一个其实该重试的根，一次权限错误从此成为永久结论。
    #[cfg(feature = "store")]
    PathAttribution {
        /// 问的那条路径，原样回显 —— 批量调用时消费方靠它对号。
        path: String,
        verdict: &'a str,
        /// 命中的根（`resolved` / `no_identity` 有）。
        root: Option<String>,
        canonical_id: Option<String>,
        /// **用哪种写法**撞上的。裸 Linux 路径要靠展开成 `wsl:<distro>:/…` 才撞得上，
        /// 而排查「为什么这条认出来了那条没有」第一个要问的就是这个。
        matched_form: Option<String>,
        /// `ambiguous`：同样具体的候选 `(根, 身份)`。
        candidates: Vec<(String, String)>,
        /// `unknown`：试过哪些写法 —— 让「没试到」与「试了没有」分得开。
        tried: Vec<String>,
        /// `identity_unavailable` 时那个根的身份判决拼写（`not_probed` / `unresolved`）——
        /// **等**还是**重试**由它决定。
        identity_verdict: Option<String>,
        /// 这条 `unknown` **可能**是挂载表缺席造成的（试过的写法里真含
        /// `/mnt/<drive>/…` 而本轮没拿到挂载表）。⚠️ 不是无条件标志 ——
        /// 恒常出现的告警会被划过去，那时它与没有这个字段是同一个东西。
        mounts_needed: bool,
    },
    /// `attribute` 的收尾摘要。
    #[cfg(feature = "store")]
    AttributeSummary {
        paths: usize,
        resolved: usize,
        no_identity: usize,
        identity_unavailable: usize,
        ambiguous: usize,
        unknown: usize,
        /// 展开裸 Linux 路径用的候选发行版。**空 = 一条都没展开** ——
        /// 那时 `unknown` 里很可能全是「本可以认出来」的，见该字段的用途。
        distros: Vec<String>,
        /// 其中**可能由挂载表缺席造成**的有几条 —— `drive_mounts_available` 说的是
        /// 「有没有拿到」，这个说的是「它这一轮**咬到了**几条」。两者都要：
        /// 拿不到但一条 `/mnt/…` 查询都没有时，前者为 false 而后者为 0，那不是问题。
        mounts_blocked: usize,
        /// 这一轮**拿到挂载表了吗** —— 与 `RootsSummary` 同一个字段、同一个理由。
        ///
        /// 🔴 拿不到时 `/mnt/<drive>/…` 与它对应的 Windows 根**收敛不了**，
        /// 那些查询会落进 `unknown`。没有这个标志，消费方分不出
        /// 「库里没有这个根」与「本轮没拿到换算事实」—— 又一处「没问成长得像没有」。
        drive_mounts_available: bool,
    },
    /// `roots` 的收尾摘要。
    ///
    /// 🔴 `attribution_revision` 是消费方的**缓存失效锚**，与上面那些行来自同一次
    /// 持锁读（见 `TotalStore::project_roots_report`）。没有它，消费方要么每次全量
    /// 重算，要么用一份自己也说不清有没有过期的缓存。
    #[cfg(feature = "store")]
    RootsSummary {
        roots: usize,
        attribution_revision: i64,
        /// 目录已不在磁盘上的根数 —— 摘要此前只报「重复」不报「消失」。
        checkout_missing: usize,
        /// 🔴 **同一个物理目录被登记成多行**的组数 —— 决定 9 落地后应为 0。
        /// 只在 `--duplicates` 时计算；否则 `null`（**没算**与**算出来是 0** 是两件事）。
        duplicate_directories: Option<usize>,
        /// 其中**凭观测事实**就能确定的 —— 写入侧只该合这些。
        mergeable_duplicates: Option<usize>,
        /// 同一项目的**不同 checkout** 数 —— 合法，**不该随决定 9 变化**。
        distinct_checkouts: Option<usize>,
        /// 相交但身份不同的对数 —— 只报不合。
        ambiguous_overlaps: Option<usize>,
        /// 这一轮**拿到挂载表了吗** —— 决定 `/mnt/<drive>/…` 的根能不能与它的
        /// 宿主形式收敛成一行。
        ///
        /// 🔴 **必须说出口，不能只留一行 debug 日志。** 拿不到时同一个项目会以
        /// 两条根发出去（`/mnt/c/users/…/<repo>` 与 `c:/users/…/<repo>`），而消费方
        /// 看到的是「两个项目」—— 与「这台机器上真有两个项目」**长得一模一样**。
        /// 本仓那条「『没问成』不能长得像『这里是空的』」在这里的形态。
        ///
        /// `false` ⇒ 消费方该把多出来的那些理解成「还没能收敛」，而不是新项目。
        drive_mounts_available: bool,
    },
    /// 一条投影替换记录。消费者读到它就按 `source_*` **原子替换**自己那份物化。
    #[cfg(feature = "store")]
    ProjectionReplaced {
        seq: i64,
        at: i64,
        source_type: String,
        source_location: String,
        source_path: String,
        old_source_revision: Option<i64>,
        old_projection_revision: Option<i64>,
        new_source_revision: i64,
        new_projection_revision: i64,
        reason: String,
    },
    #[cfg(feature = "store")]
    ChangesSummary {
        since_seq: i64,
        last_seq: i64,
        changes: u64,
        /// `false` = 被 `--limit` 截断，还有记录没发 —— 消费者必须再拉一轮。
        caught_up: bool,
        /// 读的是哪个库（多机时 `--since-seq` 按它分开记）。`null` 见 `PullSummary.store_id`。
        store_id: Option<String>,
    },
    #[cfg(feature = "store")]
    GcSummary {
        projections: u64,
        events: u64,
        dry_run: bool,
    },
    #[cfg(feature = "store")]
    EraseSummary {
        deleted_events: u64,
        keys_destroyed: u64,
        tombstone_written: bool,
    },
    #[cfg(all(feature = "acceptance-fixtures", debug_assertions))]
    FixtureSummary {
        appended: u64,
        skipped_dup: u64,
        skipped_erased: u64,
    },
}

fn main() {
    init_logging();
    let cli = Cli::parse();
    let code = match cli.command {
        Command::Discover => run_discover(),
        Command::DshPreflight { project_roots } => run_dsh_preflight(&project_roots),
        #[cfg(feature = "store")]
        Command::ScanAll {
            profile,
            state,
            stateless,
            only,
            root,
            write_store,
            store,
        } => run_scan_all(profile, state, stateless, only, write_store, store, root),
        #[cfg(not(feature = "store"))]
        Command::ScanAll {
            profile,
            state,
            stateless,
            only,
        } => run_scan_all(profile, state, stateless, only, false, None),
        #[cfg(feature = "store")]
        Command::Pull {
            since,
            projection,
            limit,
            store,
        } => run_pull(since, projection, limit, store),
        #[cfg(feature = "store")]
        Command::SessionsRecent {
            limit,
            since_ms,
            store,
            stores,
        } => run_sessions_recent(limit, since_ms, store, stores),
        #[cfg(feature = "store")]
        Command::SessionRange {
            projects,
            start_ms,
            end_ms,
            day_offset_minutes,
            store,
        } => run_session_range(projects, start_ms, end_ms, day_offset_minutes, store),
        #[cfg(feature = "store")]
        Command::SessionsRead {
            sessions,
            max_events,
            after_seq,
            store,
            stores,
        } => run_sessions_read(sessions, max_events, after_seq, store, stores),
        #[cfg(feature = "store")]
        Command::Stores { store, replicas } => run_stores(store, replicas),
        #[cfg(feature = "store")]
        Command::Erasures { store, stores } => run_erasures(store, stores),
        #[cfg(feature = "store")]
        Command::AdoptErasures { store, replicas } => run_adopt_erasures(store, replicas),
        #[cfg(feature = "store")]
        Command::Reattribute { apply, store } => run_reattribute(apply, store),
        #[cfg(feature = "store")]
        Command::ReclaimRollbacks { apply, store } => run_reclaim_rollbacks(apply, store),
        Command::SessionOrigin { sessions } => run_session_origin(sessions),
        #[cfg(feature = "store")]
        Command::Snapshots { store } => run_snapshots(store),
        #[cfg(feature = "store")]
        Command::SyncSnapshots { store } => run_sync_snapshots(store),
        #[cfg(feature = "store")]
        Command::StoreInfo { store } => run_store_info(store),
        #[cfg(feature = "store")]
        Command::KeyExport { to } => run_key_export(to),
        #[cfg(feature = "store")]
        Command::KeyImport { from, store, rekey } => run_key_import(from, store, rekey),
        #[cfg(feature = "store")]
        Command::Roots { store, duplicates } => run_roots(store, duplicates),
        #[cfg(feature = "store")]
        Command::Attribute {
            paths,
            distros,
            store,
        } => run_attribute(paths, distros, store),
        Command::StorePath => run_store_path(),
        Command::MemoryRoots {
            userprofile,
            timeout_secs,
        } => run_memory_roots(userprofile, timeout_secs),
        #[cfg(feature = "store")]
        Command::Changes {
            since_seq,
            limit,
            store,
        } => run_changes(since_seq, limit, store),
        #[cfg(feature = "store")]
        Command::Gc { dry_run, store } => run_gc(dry_run, store),
        #[cfg(feature = "store")]
        Command::Erase {
            scope,
            key,
            confirm,
            store,
        } => run_erase(scope, key, confirm, store),
        #[cfg(all(feature = "acceptance-fixtures", debug_assertions))]
        Command::FixtureAppend { event_file, store } => run_fixture_append(event_file, store),
    };
    std::process::exit(code);
}

/// 枚举 Class-B 来源并同步进总库。
///
/// 判据与 `run_snapshots`（读侧）一致：**先把「没问成」说出来，再报数字**。
/// 一份漂亮的 `inserted` 配着三个没问成的位置，与一份同样漂亮的、什么都没漏的，
/// 在只看数字时长得一模一样。
#[cfg(feature = "store")]
fn run_sync_snapshots(store_arg: Option<PathBuf>) -> i32 {
    let Some(store_path) = resolve_store_path(store_arg) else {
        log::error!(target: tag::CLI, "no data_local_dir; pass --store");
        return 1;
    };
    let found = session_vault::class_b::enumerate(&session_vault::host_drive_mounts());
    for reason in &found.unreachable {
        emit(&Out::SyncUnreachable { reason });
    }
    // ⚠️ 库那侧建库是幂等的，这里**不**要求库已存在：第一次同步就该能把库建起来，
    // 否则「装完还没扫过」会变成一个需要另一个程序先跑一遍的死结。
    let store = match open_total_store(&store_path) {
        Ok(store) => store,
        Err(e) => {
            log::error!(target: tag::CLI, "snapshot store open failed: {e}");
            return 2;
        }
    };
    let stats = match store.sync_snapshots(&found.sources) {
        Ok(stats) => stats,
        Err(e) => {
            log::error!(target: tag::CLI, "snapshot sync failed: {e}");
            return 2;
        }
    };
    emit(&Out::SyncSnapshotsSummary {
        sources: found.sources.len(),
        changed: stats.changed,
        unchanged: stats.unchanged,
        failed: stats.failed,
        appended: stats.appended,
        unreachable: found.unreachable.len(),
    });
    0
}

#[cfg(feature = "store")]
fn run_snapshots(store_arg: Option<PathBuf>) -> i32 {
    let Some(store_path) = resolve_store_path(store_arg) else {
        log::error!(target: tag::CLI, "no data_local_dir; pass --store");
        return 1;
    };
    if let Some(code) = bail_unless_store_present(&store_path, 1) {
        return code;
    }
    let store = match open_total_store_read_only(&store_path) {
        Ok(store) => store,
        Err(e) => {
            log::error!(target: tag::CLI, "snapshot store open failed: {e}");
            return 2;
        }
    };
    let view = match store.snapshot_view() {
        Ok(view) => view,
        Err(e) => {
            log::error!(target: tag::CLI, "snapshot read failed: {e}");
            return 2;
        }
    };
    for (offset, event) in &view.active {
        emit(&Out::Snapshot {
            offset: *offset,
            event,
        });
    }
    let (mut source_gone, mut decode_failed) = (0, 0);
    for x in &view.excluded {
        let (reason, error) = match &x.reason {
            ExclusionReason::SourceGone => {
                source_gone += 1;
                ("source_gone", None)
            }
            ExclusionReason::DecodeFailed(e) => {
                decode_failed += 1;
                ("decode_failed", Some(e.as_str()))
            }
        };
        emit(&Out::SnapshotExcluded {
            offset: x.offset,
            source_type: &x.source_type,
            source_location: &x.source_location,
            source_path: &x.source_path,
            reason,
            error,
        });
    }
    emit(&Out::SnapshotSummary {
        snapshots: view.active.len() as u64,
        source_gone,
        decode_failed,
        kept_unverified: view.kept_unverified,
    });
    0
}

/// env_logger sink 到 **stderr**，stdout 留给 NDJSON。
fn init_logging() {
    let filter = std::env::var("SVAULT_LOG")
        .or_else(|_| std::env::var("RUST_LOG"))
        .unwrap_or_else(|_| "info".to_string());
    env_logger::Builder::new()
        .parse_filters(&filter)
        .format(|buf, record| writeln!(buf, "[{}] {}", record.target(), record.args()))
        .target(env_logger::Target::Stderr)
        .init();
}

fn emit(out: &Out) {
    match serde_json::to_string(out) {
        Ok(s) => println!("{s}"),
        Err(e) => log::error!(target: tag::CLI, "serialize failed: {e}"),
    }
}

fn parse_dsh_project_root(
    value: &str,
) -> Result<session_vault::dsh_provider::DshProjectRoot, String> {
    let (project, root) = value
        .split_once('=')
        .filter(|(project, root)| !project.is_empty() && !root.is_empty())
        .ok_or_else(|| "expected PROJECT=ABSOLUTE_PATH".to_string())?;
    Ok(session_vault::dsh_provider::DshProjectRoot {
        project: project.to_string(),
        sessions_root: PathBuf::from(root),
    })
}

fn run_dsh_preflight(roots: &[session_vault::dsh_provider::DshProjectRoot]) -> i32 {
    use session_vault::dsh_provider::preflight_project_roots;

    let projects =
        match preflight_project_roots(roots, session_vault::deadline::Deadline::unbounded()) {
            Ok(projects) => projects,
            Err(error) => {
                eprintln!("DSH preflight blocked: {error}");
                return 1;
            }
        };
    match serde_json::to_string(&Out::DshPreflight {
        projects: &projects,
    }) {
        Ok(record) => {
            println!("{record}");
            0
        }
        Err(error) => {
            eprintln!("DSH preflight serialization failed: {error}");
            1
        }
    }
}

fn run_discover() -> i32 {
    match session_vault::discover::discover_all_reported(
        session_vault::deadline::Deadline::unbounded(),
    ) {
        Ok(outcome) => {
            for s in &outcome.sources {
                emit(&Out::Source {
                    source_type: s.source_type,
                    source_location: s.source_location.clone(),
                    source_mode: s.source_mode,
                    path: s.path.display().to_string(),
                    artifact_kind: s.artifact_kind.clone(),
                });
            }
            emit(&Out::Summary {
                sources: outcome.sources.len(),
                events: 0,
                state_saved: None,
                // `discover` 只枚举来源、不读内容、不写库，写库那几格都是「不适用」。
                wrote_store: false,
                written_events: None,
                write_failures: None,
                held_sources: None,
                snapshot_sources: None,
                roots_empty: false,
                roots_unavailable: None,
                discovery_unreachable: &outcome.unreachable,
            });
            0
        }
        Err(e) => {
            log::error!(target: tag::CLI, "discover failed: {e}");
            1
        }
    }
}

/// `scan-all` 的 profile 决议：默认随 `--write-store` 变，而**显式的 `metadata`
/// 与写库互斥**——那是一次拒绝，不是一次降级。
///
/// 🔴 互斥的理由是去重键。总库的唯一键是
/// `(source_type, source_location, source_path, source_session_id, seq)`
/// ——**不含正文**（§13 / `SYSTEM_DESIGN` §9.4）。`Profile::Metadata` 产出的事件
/// `content` 恒为 `None`，而 seq 与 `Full` 逐一相同。于是先写进去一轮 metadata，
/// 之后同一批 `Full` 事件会被 `INSERT OR IGNORE` **全部当成重复丢弃**，且不报错：
/// 症状是「会话在库里、条数也对、就是永远没有正文」。
///
/// 而总库是 **append-only、永不删**（§13.1），所以这一步**不可逆** ——
/// 唯一的补救是给那些文件开一代新投影，而调用方根本不会知道要去补。
/// 「写下去看起来成功」正是要防的那种失败，因此宁可在参数这一层就拒绝。
fn resolve_scan_profile(profile: Option<ProfileArg>, write_store: bool) -> Result<Profile, String> {
    match (profile, write_store) {
        (Some(ProfileArg::Metadata), true) => Err(
            "--write-store 要求 --profile full：总库的去重键不含正文，metadata 事件的 seq \
             与 full 逐一相同 ⇒ 先写进去就会把之后的正文永久挡在 INSERT OR IGNORE 外面。\
             去掉 --profile 即可（写库时默认就是 full）"
                .to_string(),
        ),
        (Some(p), _) => Ok(p.into()),
        // 写库按 §13.1「总库以 full 物化（含正文）」；只吐流时保持原默认 metadata。
        (None, true) => Ok(Profile::Full),
        (None, false) => Ok(Profile::Metadata),
    }
}

/// 一个来源扫完之后手上的东西。
///
/// 🔴 **append-log 保留完整观察，不先降级成 `ScanResult`。** `ScanStatus` 三个变体
/// 压掉了四种含义，而写库要用的恰好是被压掉的那些：「文件消失」要整个跳过、
/// 「主动拒绝坏行」要冻游标、「降级到一个好行都没有」不能整代替换。
/// `scan.rs` 自己的注释写着「**新消费方走 `scan_append_log_observed`**」——
/// `--write-store` 就是新消费方，而且是写库的那一种。
///
/// ⚠️ 其余形态**没有「观察」这个概念**，不能硬凑：快照的失败态是「无效 UTF-8」，
/// 塞进 `Unavailable` 会让「内容无效」伪装成「读不到」。
///
/// ⚠️ 事件只存一份（观察是 move 进来的）。`AppendLogObservation` 的注释立过这条：
/// events 存两份会让「改了一份忘了另一份」成为可能。
enum Scanned {
    Observed(session_vault::observation::AppendLogObservation),
    #[cfg(feature = "store")]
    Dsh(Box<session_vault::dsh_snapshot::DshPlannedStep>),
    Projected {
        events: Vec<RawEvent>,
        cursor_out: Cursor,
    },
}

impl Scanned {
    fn events(&self) -> &[RawEvent] {
        match self {
            Self::Observed(o) => &o.events,
            #[cfg(feature = "store")]
            Self::Dsh(planned) => &planned.observation.events,
            Self::Projected { events, .. } => events,
        }
    }

    /// 本轮**全读**时算出的源指纹。
    ///
    /// `None` = 这一轮是增量、没读全文，**算不出** —— 不是「内容没变」。
    /// 下一轮把它传回去（`prior_fingerprint`）才认得出「同尺寸原地重写」：
    /// 那种改动 `size` 与 `mtime` 都可能一字不变。
    fn fingerprint(&self) -> Option<&session_vault::observation::SourceFingerprint> {
        match self {
            Self::Observed(o) => o.source_fingerprint.as_ref(),
            #[cfg(feature = "store")]
            Self::Dsh(planned) => planned.observation.source_fingerprint.as_ref(),
            Self::Projected { .. } => None,
        }
    }
}

/// 这个来源欠不欠一次重投影（解析器版本变了 ⇒ 同一份字节现在能读出别的东西）。
///
/// 🔴 判据是「**记下过**一个不同的版本」。`recorded == None` 必须是 `false`：
/// 没有记录 = 这条路还没写过库（旧格式状态文件，或第一次带 `--write-store` 跑）。
/// 那时不该声称欠账 —— `CommitPlan` 会因 `has_prior` 落到 `Append`，靠 seq 把库里
/// 已有的（宿主写的那份）原样跳过。谎称欠账则会开一个新投影版本并**把宿主写的那份
/// 删掉**（`Reparse` 的旧投影按定义可回收），而调用方只会看到一份漂亮的统计。
///
/// ⚠️ 只有写库那条路谈得上重投影：不写库时我们不动总库，没有「哪一代」这回事。
fn owes_reprojection(write_store: bool, recorded: Option<u32>, current: u32) -> bool {
    write_store && recorded.is_some_and(|rev| rev != current)
}

/// 本轮**为什么**扫这个来源 —— 它同时决定「读多少」与「怎么写」，所以只算一次。
///
/// CLI 这侧只可能有两条理由。`FORCE` / `ATTRIBUTION_STALE` / `SYNC_DEBT` 是宿主才有的
/// 概念（用户点刷新、注册表长新根、两个物化层的欠账），这里表达不出来也不该假装有。
///
/// 🔴 **`INITIAL` 的判据是「库里没有前代」，不是「本地没有游标」。** 这一位的含义是
/// 「这个来源要整代重建」，而那是**库**的事：
///
/// | 手上有游标 | 库里有前代 | 判 | 为什么 |
/// | --- | --- | --- | --- |
/// | 否 | 是 | 不是首次 | 宿主已经写过了，我们只是第一次跑 —— 续读即可，靠 seq 去重 |
/// | 是 | 否 | **是首次** | 两层不一致（此前只吐流地跑过，或库被重建过）⇒ **必须从 0 读**，否则游标之前的事件永远漏在库外，而摘要只显示「本轮 0 条新增」 |
///
/// `prior` 的三态由 [`PriorProjection`] 携带：`Absent` = 问过库、确实没有 ⇒ 首次回填；
/// `NoStore` = 这一轮不写库，谈不上「哪一代」⇒ 没有任何理由。
///
/// [`PriorProjection`]: session_vault::scan_plan::PriorProjection
#[cfg(feature = "store")]
fn scan_reasons(
    parser_stale: bool,
    prior: session_vault::scan_plan::PriorProjection,
) -> session_vault::scan_plan::ScanReasons {
    use session_vault::scan_plan::{PriorState, ScanReasons};
    let mut r = ScanReasons::NONE;
    if prior.state() == PriorState::Absent {
        r |= ScanReasons::INITIAL;
    }
    if parser_stale {
        r |= ScanReasons::PARSER_STALE;
    }
    r
}

/// 本轮扫完之后，这个来源的状态该记成什么。
///
/// 三个字段各带一条判据，**每一条错了都不会报错，只会在很久以后变成坏数据**：
///
/// - `cursor`：照记（即便本轮无新增也写回，刷新 size/mtime）。
/// - `parser_revision`：🔴 **只有真的写过库才记。** 它的含义是「这个来源**在库里的
///   投影**是哪个解析器产出的」。不写库的运行记上它，日后第一次 `--write-store`
///   会误判成「不欠重投影」，于是新解析器的结果永远进不去（同 seq 被去重丢弃）。
/// - `fingerprint`：🔴 **增量轮次要保留上一版，不能覆盖成 `None`。** 指纹只在全读时
///   算得出（`scan.rs`：「全读才算得出整份内容的指纹」），覆盖成 `None` 等于每做一次
///   增量就把「上一版内容是什么」忘掉一次 —— 而下一次全读正需要它来认出
///   「同尺寸原地重写」，那种改动 size 与 mtime 都可能一字不变。
fn next_state(scanned: Scanned, prev: Option<&SourceState>, write_store: bool) -> SourceState {
    let fingerprint = scanned
        .fingerprint()
        .map(|f| StoredFingerprint {
            hash: f.as_str().to_string(),
            covered_len: f.covered_len(),
        })
        .or_else(|| prev.and_then(|p| p.fingerprint.clone()));
    SourceState {
        parser_revision: write_store.then_some(session_vault::PARSER_REVISION),
        fingerprint,
        cursor: match scanned {
            Scanned::Observed(o) => o.cursor,
            #[cfg(feature = "store")]
            Scanned::Dsh(planned) => planned.observation.cursor,
            Scanned::Projected { cursor_out, .. } => cursor_out,
        },
    }
}

/// 一轮开头按发行版批量问到的 WSL 事实：会话日志的 stat、快照的全文。
#[derive(Default)]
struct Prefetched {
    stats: session_vault::scan::StatPrefetch,
    snapshots: session_vault::scan::SnapshotPrefetch,
}

#[cfg(feature = "store")]
struct DshScanContext {
    reasons: session_vault::scan_plan::ScanReasons,
    prior: session_vault::scan_plan::PriorProjection,
    attribution_revision: i64,
}

/// 扫一个来源。全读的起点与旧来源基线分开；其余走既有的 `scan_source`。
#[allow(clippy::too_many_arguments)]
fn scan_one(
    s: &SourceRef,
    cursor_in: Option<Cursor>,
    prior_fingerprint: Option<session_vault::observation::SourceFingerprint>,
    prior_cursor: Option<&Cursor>,
    profile: Profile,
    roots: std::sync::Arc<session_vault::attribution::RootRegistry>,
    prefetch: &Prefetched,
    bindings: &session_vault::SessionBindingRegistry,
    #[cfg(feature = "store")] explicit_root: bool,
    #[cfg(feature = "store")] dsh_context: Option<DshScanContext>,
) -> (Scanned, session_vault::report::SourceReport) {
    #[cfg(feature = "store")]
    if explicit_root {
        let (observation, report) =
            session_vault::scan::scan_explicit_jsonl(s, profile, roots, bindings);
        return (Scanned::Observed(observation), report);
    }
    #[cfg(feature = "store")]
    if session_vault::dsh_provider::is_source(s) {
        let context = dsh_context.unwrap_or(DshScanContext {
            reasons: session_vault::scan_plan::ScanReasons::NONE,
            prior: session_vault::scan_plan::PriorProjection::no_store(),
            attribution_revision: 0,
        });
        let prior = prior_cursor.cloned().or(cursor_in);
        let (planned, report) = session_vault::dsh_provider::scan_source(
            s,
            prior,
            profile,
            roots,
            bindings,
            context.reasons,
            context.prior,
            context.attribution_revision,
            session_vault::deadline::Deadline::unbounded(),
        );
        return (Scanned::Dsh(Box::new(planned)), report);
    }
    match s.source_mode {
        SourceMode::AppendLog => {
            let (mut obs, mut report) = session_vault::scan::scan_append_log_with_bindings(
                s,
                cursor_in,
                prior_fingerprint,
                profile,
                roots,
                session_vault::deadline::Deadline::unbounded(),
                &prefetch.stats,
                bindings,
            );
            // 全读丢掉的是起点，不是旧来源基线。短于旧指纹时无法比较内容，
            // 扫描器的 stat 又只见到新游标；这里恢复旧已消费范围的对照。
            // 只删未消费尾巴不算回退，读取失败也不能用重置后的游标判变化。
            if let Some(previous) = prior_cursor.filter(|_| obs.events_are_usable()) {
                if obs.cursor.size < previous.safe_offset
                    || matches!((obs.cursor.mtime, previous.mtime), (Some(now), Some(old)) if now < old)
                {
                    obs.source_change = session_vault::observation::SourceChange::RollbackOrRewrite;
                    report.rollback_detected = true;
                }
            }
            (Scanned::Observed(obs), report)
        }
        SourceMode::SnapshotFile => {
            let res = session_vault::scan::scan_snapshot_prefetched(
                s,
                cursor_in,
                profile,
                &prefetch.snapshots,
            );
            (
                Scanned::Projected {
                    events: res.events,
                    cursor_out: res.cursor_out,
                },
                res.report,
            )
        }
        _ => {
            let res = session_vault::scan(s, cursor_in, profile, roots);
            (
                Scanned::Projected {
                    events: res.events,
                    cursor_out: res.cursor_out,
                },
                res.report,
            )
        }
    }
}

/// 写总库时的句柄：库 + 归属修订号。
///
/// `attribution_revision` 一轮只读一次：它是 [`ProjectionToken`] 的一个分量，
/// 而同一轮扫描里的所有来源本就该用同一份注册表算归属。逐来源重读会让同一轮里
/// 前后两个来源拿到不同的修订号 —— 两次内容相同的操作因此算出不同的 token。
///
/// [`ProjectionToken`]: session_vault::token::ProjectionToken
#[cfg(feature = "store")]
struct ScanWriter {
    store: session_vault::TotalStore,
    attribution_revision: i64,
}

/// 一个来源这一轮在总库上发生了什么。
#[cfg(feature = "store")]
#[derive(Debug)]
enum Committed {
    /// 计划说**这一轮什么都别写**（读失败 / 主动拒绝坏行 / 降级到零好行）。
    /// 游标一并冻住 —— 这三种都要下轮从同一个偏移重来。
    Preserved,
    Wrote {
        mode: Projection,
        stats: session_vault::store::ProjectionStats,
    },
}

/// 来源在总库里的身份键。
#[cfg(feature = "store")]
fn source_key_of(source: &SourceRef) -> session_vault::store::SourceKey {
    session_vault::store::SourceKey {
        source_type: source.source_type,
        source_location: source.source_location.clone(),
        source_path: source.path.display().to_string(),
    }
}

#[cfg(feature = "store")]
impl ScanWriter {
    /// 总库里**已经有这个来源的投影了吗**。
    ///
    /// 🔴 **在扫之前问，因为它决定这一轮读多少。** 状态文件里有游标、而库里没有投影
    /// ⇒ 两层不一致（此前只吐流地跑过、或库被重建过）。那时从游标处续读，
    /// **游标之前的那些事件永远不会再被扫到**，而摘要只会显示「本轮 0 条新增」——
    /// 与「确实没有新会话」逐字相同。这正是 #44 要治的病本身，不能在修它的路上重造一个。
    ///
    /// 🔴 **不拿本地游标当代理**：两者是两套状态，一个在调用方手里、一个在库里。
    /// 第一次带 `--write-store` 跑时手上一个游标都没有，而库里可能早已被常驻宿主写满。
    ///
    /// 这条判据现在由**类型**守着（[`PriorProjection`] 的字段私有、只有两个构造
    /// 入口），而不是由这段注释守着 —— 注释拦不住调用方，实测已经证明过一次。
    ///
    /// [`PriorProjection`]: session_vault::scan_plan::PriorProjection
    fn prior(
        &self,
        source: &SourceRef,
    ) -> Result<session_vault::scan_plan::PriorProjection, String> {
        session_vault::scan_plan::PriorProjection::ask(&self.store, &source_key_of(source))
            .map_err(|e| format!("has_projection failed: {e}"))
    }

    /// 按 [`CommitPlan`] 把一个来源本轮的观察落进总库。
    ///
    /// 🔴 **四个决定不在这里重算，一律问 `CommitPlan`。** 它在 QuotaBar 那边被 780 条
    /// 测试逼出过两格（`degraded_and_empty` 那格是「用空的替换非空的」，`has_prior`
    /// 那格是「开一个没有前代可取代的空代」），照抄一份必然漂 —— 而漂开之后
    /// **两个写者对同一份字节做出不同的投影决定，且没有任何东西会报错**。
    /// 2026-08-21 它已从 QuotaBar 移进本仓，正是为了这件事。
    ///
    /// [`CommitPlan`]: session_vault::scan_plan::CommitPlan
    fn commit(
        &self,
        source: &SourceRef,
        obs: &session_vault::observation::AppendLogObservation,
        reasons: session_vault::scan_plan::ScanReasons,
        prior: session_vault::scan_plan::PriorProjection,
    ) -> Result<(Committed, session_vault::scan_plan::CommitPlan), String> {
        let plan = session_vault::scan_plan::CommitPlan::plan(obs, reasons, prior);
        self.commit_plan(source, obs, plan)
    }

    fn commit_dsh(
        &self,
        source: &SourceRef,
        planned: &session_vault::dsh_snapshot::DshPlannedStep,
    ) -> Result<(Committed, session_vault::scan_plan::CommitPlan), String> {
        let plan = planned.plan.clone();
        let key = source_key_of(source);
        let before = self
            .store
            .current_head("jsonl", &key.source_location.as_key(), &key.source_path)
            .map_err(|e| e.to_string())?;
        let stats =
            session_vault::dsh_snapshot::apply_dsh_planned_projection(&self.store, key, planned)
                .map_err(|e| e.to_string())?;
        let Some(stats) = stats else {
            return Ok((Committed::Preserved, plan));
        };
        let session_vault::scan_plan::StoreAction::Project(mut mode) = plan.store() else {
            unreachable!("preserved plans do not write")
        };
        if stats.head_moved && stats.source_revision > before.0 {
            mode = Projection::Rollback;
        }
        Ok((Committed::Wrote { mode, stats }, plan))
    }

    fn commit_plan(
        &self,
        source: &SourceRef,
        obs: &session_vault::observation::AppendLogObservation,
        plan: session_vault::scan_plan::CommitPlan,
    ) -> Result<(Committed, session_vault::scan_plan::CommitPlan), String> {
        use session_vault::scan_plan::StoreAction;
        let source_key = source_key_of(source);
        let mode = match plan.store() {
            StoreAction::Preserve => return Ok((Committed::Preserved, plan)),
            StoreAction::Project(mode) => mode,
        };

        // 🔴 `Reparse` / `Rollback` 要取代**一整代**，所以它们必须配一次全读。
        //
        // 拿增量的尾巴去「取代」，会把这个文件的当前投影换成只剩尾巴的那一份 ——
        // 前面的事件当场从库里消失，而统计看起来完全正常（appended 有数、
        // head_moved 为真）。`source_fingerprint.is_some()` **等价于**本轮 start==0
        // （`scan.rs`：「全读才算得出整份内容的指纹」），所以它是这件事的正向判据，
        // 不是又一个需要人去维护的 bool。
        if mode != Projection::Append && obs.source_fingerprint.is_none() {
            return Err(format!(
                "refusing to {} on an incremental read (no full-file fingerprint) — \
                 replacing a generation with only the tail would drop everything before it",
                mode.origin_key()
            ));
        }

        // 🔴 `Append` 不传 token（靠 seq 去重，重放天然幂等）；**开新代的两种一律要传**，
        // 否则一次崩溃重放就多留一代，而 `Rollback` 那代按设计永不自动回收（ADR-051 I7）。
        let token = if let Some(state) = obs.cursor.dsh_state.as_ref() {
            Some(state.projection_token(&source_key))
        } else {
            match mode {
                Projection::Append => None,
                Projection::Rollback | Projection::Reparse => {
                    Some(session_vault::token::ProjectionToken::new(
                        &source_key,
                        obs.source_fingerprint.as_ref().map(|f| f.as_str()),
                        session_vault::PARSER_REVISION,
                        self.attribution_revision,
                        // 全读 ⇒ 字节范围从 0 起。上面刚断言过这一点。
                        (0, obs.cursor.safe_offset),
                    ))
                }
            }
        };
        self.store
            .apply_projection(session_vault::store::FileProjectionBatch {
                source: source_key,
                parser_revision: Some(session_vault::PARSER_REVISION),
                mode,
                token,
                events: obs.events.clone(),
            })
            .map(|stats| (Committed::Wrote { mode, stats }, plan))
            .map_err(|e| e.to_string())
    }
}

/// 对全部发现结果应用来源过滤，覆盖宿主本机、WSL 与描述符各条发现路径。
fn select_scan_sources(mut sources: Vec<SourceRef>, only: &[SourceTypeArg]) -> Vec<SourceRef> {
    if !only.is_empty() {
        let want: Vec<SourceType> = only.iter().copied().map(SourceType::from).collect();
        let before = sources.len();
        sources.retain(|source| want.contains(&source.source_type));
        log::info!(target: tag::CLI, "--only {only:?} kept {} of {before} sources", sources.len());
    }
    sources
}

fn run_scan_all(
    profile_arg: Option<ProfileArg>,
    state_arg: Option<PathBuf>,
    stateless: bool,
    only: Vec<SourceTypeArg>,
    write_store: bool,
    store_arg: Option<PathBuf>,
    #[cfg(feature = "store")] root: Option<PathBuf>,
) -> i32 {
    let spawns_before = session_vault::wsl::spawn_count();
    #[cfg(feature = "store")]
    if root.is_some() && only.iter().any(|kind| *kind != SourceTypeArg::Jsonl) {
        log::error!(target: tag::CLI, "--root only supports --only jsonl");
        return 1;
    }
    if write_store && only.contains(&SourceTypeArg::AntigravityCli) {
        log::error!(target: tag::CLI, "antigravity-cli is a read-only source; omit --write-store");
        return 1;
    }
    let profile = match resolve_scan_profile(profile_arg, write_store) {
        Ok(p) => p,
        Err(why) => {
            log::error!(target: tag::CLI, "{why}");
            return 1;
        }
    };

    #[cfg(feature = "store")]
    let explicit_sources = if let Some(root) = &root {
        match session_vault::discover::discover_local_jsonl_root(root) {
            Ok(sources) => Some(sources),
            Err(error) => {
                log::error!(target: tag::CLI, "cannot scan explicit root {}: {error}", root.display());
                return 1;
            }
        }
    } else {
        None
    };
    #[cfg(not(feature = "store"))]
    let explicit_sources = None;
    let explicit_root = explicit_sources.is_some();
    let selects_antigravity = only.contains(&SourceTypeArg::AntigravityCli);
    let antigravity_only = selects_antigravity
        && only
            .iter()
            .all(|source_type| *source_type == SourceTypeArg::AntigravityCli);
    let discover_antigravity =
        !explicit_root && !write_store && (only.is_empty() || selects_antigravity);

    // 在打开写库、读游标或发事件前拒绝与源数据树相交的状态输出。
    let state_path = if stateless || explicit_root {
        None
    } else {
        resolve_state_path(state_arg)
    };
    let dedicated_state_path = state_path
        .as_deref()
        .filter(|_| discover_antigravity)
        .map(antigravity_state_path);
    for path in state_path.iter().chain(dedicated_state_path.iter()) {
        if let Err(error) = session_vault::discover::check_antigravity_state_path(path) {
            log::error!(target: tag::CLI, "unsafe scan state path {}: {error}", path.display());
            return 1;
        }
    }

    // 先核验显式根，再开写库。两种模式都在读取转录正文之前开库，避免读完整轮才发现库打不开。
    #[cfg(feature = "store")]
    let writer = if write_store {
        match open_scan_writer(store_arg.clone()) {
            Ok(w) => Some(w),
            Err(code) => return code,
        }
    } else {
        None
    };

    let deadline = session_vault::deadline::Deadline::unbounded();
    let discovered = if let Some(sources) = explicit_sources {
        Ok(session_vault::discover::DiscoveryOutcome {
            sources,
            ..Default::default()
        })
    } else if antigravity_only {
        session_vault::discover::discover_antigravity_cli_reported(deadline)
    } else if discover_antigravity {
        session_vault::discover::discover_all_reported(deadline)
    } else {
        session_vault::discover::discover_store_sources_reported(deadline)
    };
    let (sources, discovery_unreachable) = match discovered {
        Ok(outcome) => (
            select_scan_sources(outcome.sources, &only),
            outcome.unreachable,
        ),
        Err(e) => {
            log::error!(target: tag::CLI, "discover failed: {e}");
            return 1;
        }
    };

    let include_antigravity = sources
        .iter()
        .any(|source| source.source_type == SourceType::AntigravityCli);
    let shared_state_path = state_path.as_deref().filter(|_| !antigravity_only);
    let dedicated_state_path = dedicated_state_path
        .as_deref()
        .filter(|_| include_antigravity || antigravity_only);
    let (mut shared_cursors, mut dedicated_cursors) = load_scan_cursors(
        state_path.as_deref(),
        shared_state_path,
        dedicated_state_path,
    );

    let session_bindings =
        session_vault::SessionBindingRegistry::load_for_context(None, store_arg.as_deref());
    #[cfg(feature = "store")]
    let session_bindings = match writer.as_ref() {
        Some(writer) => writer.store.load_session_bindings(),
        None => session_bindings,
    };
    let ScanReadSettings {
        roots,
        roots_error,
        antigravity_bindings,
    } = scan_read_settings(
        store_arg,
        include_antigravity,
        !antigravity_only && !explicit_root,
    );
    let antigravity_bindings = (include_antigravity && roots_error.is_none()).then(|| {
        antigravity_bindings
            .as_ref()
            .unwrap_or(&session_bindings)
            .for_antigravity_scan()
    });
    if let Some(error) = roots_error.as_deref() {
        log::warn!(target: tag::CLI, "{error}");
    }
    // 旧消费者只看 roots_empty。读得零条根时保留告警位，另用 roots_unavailable 区分失败。
    let roots_empty = roots.is_empty();
    let roots = std::sync::Arc::new(roots);
    if roots_empty && roots_error.is_none() {
        log::warn!(
            target: tag::CLI,
            "project root registry is empty — every path will be Unattributed"
        );
        // 🔴 写库时这句更重：**归属会跟着事件一起落库**，不再只是流里的一个字段。
        //
        // 它可恢复（注册表补齐后开一代 `Reparse` 重算），但没人会知道要去补 ——
        // 所以它进摘要（`roots_empty`），而不只是一行日志。
        //
        // ⚠️ 本机之所以不空，是因为**注册表只有 QuotaBar 在写**
        // （`session_index.rs::discover_project_roots`）。只装 TumeFlow 的机器上它恒空。
        // 那是 #44 的另一半，本轮不做，见 TumeFlow `docs/BACKLOG.md`。
        if write_store {
            log::warn!(
                target: tag::CLI,
                "…and these events are being written to the total store — \
                 attribution will need a Reparse once the registry is populated"
            );
        }
    }

    let mut total_events = 0u64;
    // 不带 `store` feature 编译时 `--write-store` 这个参数根本不存在，计数器恒为 0。
    // 用 `cfg_attr` 精确关掉那一个组合的 lint，而不是无条件 `allow` —— 后者会连
    // store 构建里真正的「写了但没人读」也一起盖住。
    #[cfg_attr(not(feature = "store"), allow(unused_mut))]
    let mut written_events = 0u64;
    #[cfg_attr(not(feature = "store"), allow(unused_mut))]
    let mut write_failures = 0u64;
    #[cfg_attr(not(feature = "store"), allow(unused_mut))]
    let mut held_sources = 0u64;
    #[cfg_attr(not(feature = "store"), allow(unused_mut))]
    let mut snapshot_sources = 0u64;

    // WSL 上没变化的会话日志只需要 stat、快照每轮要整份读：都按发行版一次 `wsl.exe` 问完。
    let prefetch = Prefetched {
        stats: session_vault::scan::StatPrefetch::for_sources(
            &sources,
            session_vault::deadline::Deadline::unbounded(),
        ),
        snapshots: session_vault::scan::SnapshotPrefetch::for_sources(
            &sources,
            session_vault::deadline::Deadline::unbounded(),
        ),
    };

    for s in &sources {
        if let Some(error) = roots_error
            .as_deref()
            .filter(|_| s.source_type == SourceType::AntigravityCli)
        {
            let report = session_vault::report::SourceReport {
                source_path: s.path.display().to_string(),
                source_mode: Some(s.source_mode),
                warnings: vec![error.to_string()],
                ..Default::default()
            };
            emit(&Out::SourceReport {
                report: &report,
                replacement: None,
            });
            continue;
        }
        let cursors = if s.source_type == SourceType::AntigravityCli {
            &mut dedicated_cursors
        } else {
            &mut shared_cursors
        };
        let key = source_key(s);
        let prev = cursors.get(&key).cloned();

        // 🔴 **写库时先问库：这个来源有没有前代 —— 在扫之前问，因为它决定读多少。**
        //
        // 问不出来就**整个跳过这个来源**（游标不推，下轮重来），不猜。猜 `false`
        // 会让下面走全读 + `Append`，看起来无害，但那是拿一次探测失败换一轮全量重读；
        // 猜 `true` 更糟：库里其实没有前代时，续读会把游标之前的事件永久漏在库外。
        #[cfg(feature = "store")]
        let prior = match writer.as_ref() {
            // 🔴 **不写库这一轮说的是「没库可问」，不是「没有前代」。**
            // 两者在投影那一维上处置相同，但含义不同 —— 而结论相同、含义不同
            // 正是最容易漂的那种（`PriorProjection` 的注释记着理由）。
            None => session_vault::scan_plan::PriorProjection::no_store(),
            Some(w) => match w.prior(s) {
                Ok(v) => v,
                Err(why) => {
                    write_failures += 1;
                    log::error!(target: tag::CLI, "cannot tell whether {key} has a prior projection: {why}");
                    let path = s.path.display().to_string();
                    // 这个来源**连扫都没扫**，所以没有 `source_report` 与它配对。
                    // 报出来的理由要说清是哪一步失败的 —— 只贴一条 sqlite 错误，
                    // 读的人会以为是写库时炸的，去查错的地方。
                    let reason = format!("cannot tell whether it has a prior projection: {why}");
                    emit(&Out::StoreWriteFailed {
                        source_path: &path,
                        reason: &reason,
                    });
                    continue;
                }
            },
        };
        let parser_stale = owes_reprojection(
            write_store,
            prev.as_ref().and_then(|p| p.parser_revision),
            session_vault::PARSER_REVISION,
        );

        if parser_stale {
            log::info!(
                target: tag::CLI,
                "reprojecting {key}: state was parser rev {:?}, now {}",
                prev.as_ref().and_then(|p| p.parser_revision),
                session_vault::PARSER_REVISION
            );
        }
        #[cfg(feature = "store")]
        if prior.state() == session_vault::scan_plan::PriorState::Absent && prev.is_some() {
            log::info!(
                target: tag::CLI,
                "backfilling {key}: state has a cursor but the store has no projection — reading from 0"
            );
        }
        #[cfg(feature = "store")]
        let reasons = scan_reasons(parser_stale, prior);

        // 🔴 **「读多少」与「怎么写」用同一个 `reasons`。**
        //
        // `Reparse` 要取代**一整代**：拿增量的尾巴去取代，会把这个文件的当前投影换成
        // 只剩尾巴的那一份。所以扫之前就得决定全读，而那个判断必须与 planner 用的是
        // **同一个谓词** —— 各算一遍就是「两个真相源，一个加了条件另一个没有」，
        // 正是 `ScanReasons::SYNC_DEBT` 的注释记下的那个缺陷。
        // （`ScanWriter::commit` 里还有一道正向断言兜底：没有全文指纹就拒绝开新代。）
        #[cfg(feature = "store")]
        let full_read = reasons.wants_full_read() || reasons.wants_reparse();
        #[cfg(not(feature = "store"))]
        let full_read = false;

        let cursor_in = if full_read {
            None
        } else {
            prev.as_ref().map(|p| p.cursor.clone())
        };

        // 上一版全文指纹 —— 认「同尺寸原地重写」的唯一线索（`size`/`mtime` 都检不出）。
        // 🔴 **不用 `cursor.content_hash` 代替**：它没有 `covered_len`，而少了覆盖长度，
        // 一次纯追加就会被判成原地重写（`SourceFingerprint` 的注释记着那个缺陷）。
        let prior_fingerprint = prev.as_ref().and_then(|p| p.fingerprint.as_ref()).map(|f| {
            session_vault::observation::SourceFingerprint::from_stored(
                f.hash.clone(),
                f.covered_len,
            )
        });

        let prior_cursor = if full_read {
            prev.as_ref().map(|p| &p.cursor)
        } else {
            None
        };
        let (scanned, report) = scan_one(
            s,
            cursor_in,
            prior_fingerprint,
            prior_cursor,
            profile,
            roots.clone(),
            &prefetch,
            if s.source_type == SourceType::AntigravityCli {
                antigravity_bindings.as_ref().unwrap_or(&session_bindings)
            } else {
                &session_bindings
            },
            #[cfg(feature = "store")]
            explicit_root,
            #[cfg(feature = "store")]
            Some(DshScanContext {
                reasons,
                prior,
                attribution_revision: writer
                    .as_ref()
                    .map_or(0, |writer| writer.attribution_revision),
            }),
        );
        total_events += report.events_emitted;

        // 不写库时逐条吐事件（TumeFlow 依赖的既有事件流契约）。
        // 写库时**不吐** —— 一次全量是几个 GB 的 stdout，而写库的调用方要从库里读。
        #[cfg(feature = "store")]
        let streaming = writer.is_none();
        #[cfg(not(feature = "store"))]
        let streaming = true;
        if streaming {
            for ev in scanned.events() {
                emit(&Out::Event { event: ev });
            }
        }
        let replacement = match &scanned {
            Scanned::Observed(obs)
                if s.source_type == SourceType::AntigravityCli && obs.events_are_usable() =>
            {
                use session_vault::observation::SourceChange;
                match obs.source_change {
                    SourceChange::Appended => None,
                    SourceChange::RollbackOrRewrite => Some("rollback_or_rewrite"),
                    SourceChange::ReparseRequired => Some("reparse_required"),
                }
            }
            _ => None,
        };
        emit(&Out::SourceReport {
            report: &report,
            replacement,
        });

        // 写库。**只有计划说该写、且真的写成功了，才推进这个来源的游标** ——
        // 反过来会把没落库的那段字节永久跳过：下一轮从新游标续读，那批事件再也
        // 不会被扫到，而且没有任何报错。
        #[cfg(feature = "store")]
        let advance = match (writer.as_ref(), &scanned) {
            (None, Scanned::Dsh(planned)) => {
                planned.plan.cursor() == session_vault::scan_plan::CursorAction::Advance
                    && planned.candidate_state.is_some()
            }
            (None, Scanned::Observed(obs)) if s.source_type == SourceType::AntigravityCli => {
                obs.events_are_usable()
            }
            (None, _) => true,
            // 🔴 **快照来源不由这条路写。** Class-B 的写入口是 `sync-snapshots`
            // （走 `class_b::enumerate()` + `TotalStore::sync_snapshots`，有自己的
            // 变更检测）。在这里再写一遍就是第二条 Class-B 写路径，两条的枚举范围
            // 与变更判据都不同 —— 正是「同一件事两份实现」那个形状。
            // 它进摘要（`snapshot_sources`），因为「这轮写了 0 条快照」不该被读成
            // 「本机没有快照来源」。
            (Some(_), Scanned::Projected { .. }) => {
                snapshot_sources += 1;
                true
            }
            // `prior` 在扫之前就问过了（它决定了这一轮读多少），这里**复用同一个
            // 答案**而不是再查一次：中间那次扫描可能长达几分钟，重查会让「决定读多少」
            // 与「决定怎么写」用上两个不同代的库状态。
            (Some(w), scanned) => {
                let (obs, dsh_plan) = match scanned {
                    Scanned::Observed(obs) => (obs, None),
                    Scanned::Dsh(planned) => (&planned.observation, Some(planned.as_ref())),
                    Scanned::Projected { .. } => unreachable!("snapshots handled above"),
                };
                if report.admission_status.as_deref() == Some("temporary_excluded")
                    && obs.events.is_empty()
                {
                    // H.2：临时会话（或其子会话）在入库前统一排除，不向总库写空代、不记游标。
                    false
                } else {
                    let committed = match dsh_plan {
                        Some(planned) => w.commit_dsh(s, planned),
                        None => w.commit(s, obs, reasons, prior),
                    };
                    match committed {
                        Ok((committed, plan)) => {
                            let quality = plan.quality();
                            match committed {
                                Committed::Preserved => {
                                    held_sources += 1;
                                    // 🔴 「这一轮没写」必须有自己的一行，而不是让 `store_write`
                                    // 缺席 —— 缺席在 NDJSON 里读作什么，取决于消费方记不记得
                                    // 去数，而它多半不会。
                                    emit(&Out::StoreHeld {
                                        source_path: &report.source_path,
                                        quality: quality.key(),
                                        detail: quality
                                            .detail()
                                            .or(report.admission_detail.as_deref()),
                                    });
                                    // 三种 Preserve（没读成 / 主动拒绝坏行 / 降级到零好行）
                                    // 都要下轮从同一个偏移重来 —— 游标冻住。
                                    false
                                }
                                Committed::Wrote { mode, stats } => {
                                    written_events += stats.appended;
                                    if let Some((before, after)) = stats.loses_events {
                                        // 头照切（当前答案必须是最新那份解析），但旧投影不删 ——
                                        // 「新解析器合法地少产出」与「一次退化」在这个观测上一样。
                                        log::warn!(
                                            target: tag::CLI,
                                            "{key}: new projection has fewer events ({before} → {after}); \
                                             the superseded one was kept"
                                        );
                                    }
                                    emit(&Out::StoreWrite {
                                        source_path: &report.source_path,
                                        mode: mode.origin_key(),
                                        quality: quality.key(),
                                        appended: stats.appended,
                                        skipped_dup: stats.skipped_dup,
                                        skipped_erased: stats.skipped_erased,
                                        head_moved: stats.head_moved,
                                        superseded_removed: stats.superseded_removed,
                                        loses_events: stats.loses_events.map(|(b, a)| [b, a]),
                                    });
                                    plan.cursor() == session_vault::scan_plan::CursorAction::Advance
                                }
                            }
                        }
                        Err(why) => {
                            write_failures += 1;
                            log::error!(target: tag::CLI, "store write failed for {key}: {why}");
                            emit(&Out::StoreWriteFailed {
                                source_path: &report.source_path,
                                reason: &why,
                            });
                            false
                        }
                    }
                }
            }
        };
        #[cfg(not(feature = "store"))]
        let advance = true;

        if advance {
            // 更新游标（即便本轮无新增也写回，刷新 size/mtime）。
            cursors.insert(key, next_state(scanned, prev.as_ref(), write_store));
        }
    }

    // 混选时两份状态各自落盘，任一失败仍按原有的状态保存失败报告。
    let state_saved = [
        (shared_state_path, &shared_cursors),
        (dedicated_state_path, &dedicated_cursors),
    ]
    .into_iter()
    .filter_map(|(path, cursors)| path.map(|p| save_scan_state(p, cursors)))
    .reduce(|first, second| first && second);

    log::info!(
        target: tag::CLI,
        "wsl.exe spawn attempts during scan-all: {} ({} sources)",
        session_vault::wsl::spawn_count() - spawns_before,
        sources.len()
    );
    emit(&Out::Summary {
        sources: sources.len(),
        events: total_events,
        state_saved,
        // 🔴 `wrote_store=false` 与「写了 0 条」是两件事，所以它是独立字段而不是
        // 「`written_events` 恰好为 0」。一个只报数字的摘要说不出「这一轮压根没打算
        // 写库」—— 而那正是 Class-A 恒为 0 时最需要先分清的一件事。
        wrote_store: write_store,
        written_events: write_store.then_some(written_events),
        write_failures: write_store.then_some(write_failures),
        // 计划说「这轮别写」的来源数（没读成 / 主动拒绝坏行 / 降级到零好行）。
        // **与写失败分开**：那是我们想写而没写成，这是我们决定不写。
        held_sources: write_store.then_some(held_sources),
        // 枚举到但不由这条路写的快照来源数（Class-B 归 `sync-snapshots`）。
        snapshot_sources: write_store.then_some(snapshot_sources),
        roots_empty,
        roots_unavailable: roots_error.as_deref(),
        discovery_unreachable: &discovery_unreachable,
    });

    // 退出码：0 正常；1 起步就没跑成（参数/发现/开库）；2 游标没落盘（下轮会重复）；
    // 3 有来源没写进库（本轮**不完整**）。
    //
    // 🔴 3 必须与 0 分开：调用方据退出码决定要不要重试，而「扫完了但有几个没写进去」
    // 与「扫完了」在数字上都可能是一份漂亮的摘要。
    // ⚠️ `held_sources` **不进退出码**：那不是失败，是计划里的一格（坏行/读不到都会
    // 下轮重来）。报成失败会让常态运行里全是红叉，而红叉多了就没人看了。
    if state_saved == Some(false) {
        2
    } else if write_failures > 0 {
        3
    } else {
        0
    }
}

/// 开写库句柄。**库不存在就建**——与 `sync-snapshots` 同一条判据：
/// 「装完还没扫过」不该变成一个需要另一个程序先跑一遍的死结。
///
/// 失败返回该用的退出码（1 = 起步就没跑成）。
#[cfg(feature = "store")]
fn open_scan_writer(store_arg: Option<PathBuf>) -> Result<ScanWriter, i32> {
    let Some(store_path) = resolve_store_path(store_arg) else {
        log::error!(target: tag::CLI, "no data_local_dir; pass --store to locate the total store");
        return Err(1);
    };
    let store = match open_total_store(&store_path) {
        Ok(s) => s,
        Err(e) => {
            log::error!(target: tag::CLI, "open total store for write failed: path={} err={e}", store_path.display());
            return Err(1);
        }
    };
    let attribution_revision = store.attribution_revision();
    log::info!(
        target: tag::CLI,
        "writing scan results to total store: path={} attribution_revision={attribution_revision}",
        store_path.display()
    );
    Ok(ScanWriter {
        store,
        attribution_revision,
    })
}

/// `pull`：从总库增量拉 `since` 之后的事件，流式吐 NDJSON，收尾报摘要。
///
/// 退出码：`0` 正常（含「无新事件」）；`1` 定位/打开/读取失败。游标推进是**调用方**的事
/// （持久化 `last_offset` 作下次 `--since`）——本命令无状态、只读，符合 §8「内核不落盘游标」。
#[cfg(feature = "store")]
fn run_pull(since: i64, projection: ProjectionArg, limit: u64, store_arg: Option<PathBuf>) -> i32 {
    let store_path = match resolve_store_path(store_arg) {
        Some(p) => p,
        None => {
            log::error!(
                target: tag::CLI,
                "no data_local_dir; pass --store to locate the total store"
            );
            return 1;
        }
    };
    // 库不存在 = 宿主还没扫过一轮（写者尚未建库）。明确报错而非静默吐空，便于排查。
    // 而**探不动**是第三种情况，不能说成「还没扫过」—— 两者的处置完全不同。
    match total_store_present(&store_path) {
        Ok(true) => {}
        Ok(false) => {
            log::error!(
                target: tag::CLI,
                "total store not found: path={} (host writes it on first scan)",
                store_path.display()
            );
            return 1;
        }
        Err(why) => {
            log::error!(target: tag::CLI, "{why}");
            return 1;
        }
    }
    let store = match open_total_store_read_only(&store_path) {
        Ok(s) => s,
        Err(e) => {
            log::error!(target: tag::CLI, "open total store failed: path={} err={e}", store_path.display());
            return 1;
        }
    };
    let (store_max_offset, store_id) = match store
        .max_offset()
        .and_then(|max_offset| Ok((max_offset, store.store_id()?)))
    {
        Ok(result) => result,
        Err(e) => {
            log::error!(target: tag::CLI, "store status failed: {e}");
            return 1;
        }
    };

    let mut events = 0u64;
    let mut last_offset = since;
    let pulled = pull_stream(
        |cursor, want| match projection {
            // 默认路径原样不动 —— 见 `ProjectionArg` 的文档。
            ProjectionArg::All => store.read_since_page(cursor, want),
            ProjectionArg::Current => store.read_current_since_page(cursor, want),
        },
        since,
        limit,
        |offset, ev| {
            emit(&Out::Pulled {
                offset,
                event: ev,
                store_id: None,
            });
            last_offset = offset;
            events += 1;
        },
    );
    let caught_up = match pulled {
        Ok(hit_limit) => !hit_limit,
        Err(e) => {
            log::error!(target: tag::CLI, "pull read failed: {e}");
            return 1;
        }
    };

    emit(&Out::PullSummary {
        since,
        last_offset,
        events,
        store_max_offset,
        caught_up,
        store_id,
    });
    log::info!(
        target: tag::CLI,
        "pull done: since={since} last_offset={last_offset} events={events} caught_up={caught_up}"
    );
    0
}

#[cfg(feature = "store")]
fn run_erase(
    scope: EraseScopeArg,
    key: String,
    confirm: String,
    store_arg: Option<PathBuf>,
) -> i32 {
    if confirm != "ERASE" {
        log::error!(target: tag::CLI, "erase rejected: explicit --confirm ERASE is required");
        return 2;
    }
    if key.trim().is_empty() {
        log::error!(target: tag::CLI, "erase rejected: --key must not be empty");
        return 2;
    }
    let store_path = match resolve_store_path(store_arg) {
        // 🔴 erase 是**不可逆**操作。「探不动」绝不能长得像「没有可删的库」——
        // 后者会让用户以为已经删干净了。
        Some(path) if matches!(total_store_present(&path), Ok(true)) => path,
        Some(path) => {
            match total_store_present(&path) {
                Ok(_) => log::error!(target: tag::CLI, "total store not found for erase"),
                Err(why) => log::error!(target: tag::CLI, "erase aborted: {why}"),
            }
            return 1;
        }
        None => {
            log::error!(target: tag::CLI, "no data_local_dir; pass --store to locate the total store");
            return 1;
        }
    };
    let store = match open_total_store(&store_path) {
        Ok(store) => store,
        Err(e) => {
            log::error!(target: tag::CLI, "open total store for erase failed: {e}");
            return 1;
        }
    };
    // 按项目根删时带上本机挂载表：`<盘>:\…` 与 `/mnt/<盘>/…` 也认成同一目录、一起删。
    let scope: session_vault::TombstoneScope = scope.into();
    let mounts = if scope == session_vault::TombstoneScope::ProjectRoot {
        session_vault::host_drive_mounts()
    } else {
        Vec::new()
    };
    match store.tombstone_covering(scope, &key, &mounts) {
        Ok(stats) => {
            emit(&Out::EraseSummary {
                deleted_events: stats.deleted_events,
                keys_destroyed: stats.keys_destroyed,
                tombstone_written: stats.tombstone_written,
            });
            0
        }
        Err(e) => {
            log::error!(target: tag::CLI, "erase failed: {e}");
            1
        }
    }
}

#[cfg(feature = "store")]
fn open_total_store(
    path: &std::path::Path,
) -> session_vault::store::StoreResult<session_vault::TotalStore> {
    #[cfg(all(feature = "acceptance-fixtures", debug_assertions))]
    if let Ok(encoded) = std::env::var("SVAULT_ACCEPTANCE_KEY") {
        let key = session_vault::StoreKey::from_encoded(&encoded)?;
        return session_vault::TotalStore::open_with_key(path, key);
    }
    session_vault::TotalStore::open(path)
}

/// 只读子命令用它：不建库、不建密钥、不迁移（见 `TotalStore::open_read_only`）。
/// 本程序可能比写入方新，打开那一刻跑 `migrate()` 会改掉别人正在写的库。
#[cfg(feature = "store")]
fn open_total_store_read_only(
    path: &std::path::Path,
) -> session_vault::store::StoreResult<session_vault::TotalStore> {
    #[cfg(all(feature = "acceptance-fixtures", debug_assertions))]
    if let Ok(encoded) = std::env::var("SVAULT_ACCEPTANCE_KEY") {
        let key = session_vault::StoreKey::from_encoded(&encoded)?;
        return session_vault::TotalStore::open_read_only_with_key(path, key);
    }
    session_vault::TotalStore::open_read_only(path)
}

/// 多库合读时的一个库：打开了的，或打不开的 —— 后者带原因报出去，不当作没有这个库。
#[cfg(feature = "store")]
enum StoreSlot {
    Open {
        role: &'static str,
        path: PathBuf,
        store_id: Option<String>,
        store: Box<session_vault::TotalStore>,
    },
    Unavailable {
        role: &'static str,
        path: PathBuf,
        reason: String,
    },
}

#[cfg(feature = "store")]
fn open_slot(role: &'static str, path: PathBuf) -> StoreSlot {
    let opened = match total_store_present(&path) {
        Ok(true) => open_total_store_read_only(&path)
            .and_then(|store| Ok((store.store_id()?, store)))
            .map_err(|e| e.to_string()),
        Ok(false) => Err("not found".to_string()),
        Err(why) => Err(why),
    };
    match opened {
        Ok((store_id, store)) => StoreSlot::Open {
            role,
            path,
            store_id,
            store: Box::new(store),
        },
        Err(reason) => StoreSlot::Unavailable { role, path, reason },
    }
}

/// 本机库，加上副本目录里的每个 `*.db`（按路径排序）。副本目录不存在 = 没有副本；
/// **列不出来**是另一回事 —— 报错，不当作没有副本。
#[cfg(feature = "store")]
fn open_all_stores(
    store_arg: Option<PathBuf>,
    replicas_arg: Option<PathBuf>,
) -> Result<Vec<StoreSlot>, String> {
    use session_vault::probe::{FileKind, Probed};
    let local = resolve_store_path(store_arg).ok_or("no data_local_dir; pass --store")?;
    let replicas = match replicas_arg {
        Some(dir) => dir,
        None => local
            .parent()
            .map(|dir| dir.join("replicas"))
            .ok_or("cannot derive the replicas directory; pass --replicas")?,
    };
    let mut paths = match session_vault::probe::read_dir_entries(&replicas, None) {
        Probed::Absent => Vec::new(),
        Probed::Unknown(e) => return Err(format!("cannot list replicas: {e}")),
        Probed::Found(entries) => {
            let mut paths = Vec::new();
            for entry in entries {
                let entry = entry.map_err(|e| format!("cannot list replicas: {e}"))?;
                let is_db = entry.file_name.to_string_lossy().ends_with(".db");
                if is_db && matches!(entry.kind, Probed::Found(FileKind::File)) {
                    paths.push(entry.path);
                }
            }
            paths
        }
    };
    paths.sort();
    let mut slots = vec![open_slot("local", local)];
    slots.extend(paths.into_iter().map(|p| open_slot("replica", p)));
    Ok(slots)
}

/// 同一会话在几个库里都有时挑哪一份：`(事件数, store_id)` 里事件数最多的，一样多取 `store_id`
/// 小的；事件数为 0 的不算有。只看内容与库标识、不看哪个是本机库 —— 每台机器看到的是同一组库，
/// 于是挑出同一份（TumeChat 2026-10-10 的判据）。
#[cfg(feature = "store")]
fn pick_store(candidates: &[(u64, &str)]) -> Option<usize> {
    candidates
        .iter()
        .enumerate()
        .filter(|(_, (events, _))| *events > 0)
        .max_by(|(_, (ea, ia)), (_, (eb, ib))| ea.cmp(eb).then_with(|| ib.cmp(ia)))
        .map(|(i, _)| i)
}

#[cfg(feature = "store")]
fn run_stores(store_arg: Option<PathBuf>, replicas_arg: Option<PathBuf>) -> i32 {
    let slots = match open_all_stores(store_arg, replicas_arg) {
        Ok(slots) => slots,
        Err(why) => {
            log::error!(target: tag::CLI, "{why}");
            return 1;
        }
    };
    let (mut stores, mut unavailable) = (0, 0);
    for slot in &slots {
        match slot {
            StoreSlot::Open {
                role,
                path,
                store_id,
                store,
            } => {
                let status = match store.event_summary() {
                    Ok(s) => s,
                    Err(e) => {
                        log::error!(target: tag::CLI, "store status failed: {e}");
                        return 1;
                    }
                };
                stores += 1;
                emit(&Out::Store {
                    role,
                    path: path.to_string_lossy().into_owned(),
                    store_id: store_id.clone(),
                    max_offset: status.max_offset,
                    events: status.count,
                });
            }
            StoreSlot::Unavailable { role, path, reason } => {
                unavailable += 1;
                emit(&Out::StoreUnavailable {
                    role,
                    path: path.to_string_lossy().into_owned(),
                    reason: reason.clone(),
                });
            }
        }
    }
    emit(&Out::StoresSummary {
        stores,
        unavailable,
    });
    0
}

/// 几个库的删除记录合在一起（删除跨库传播，ADR-027）：任何一个库里删了，合读时就不发。
#[cfg(feature = "store")]
#[derive(Default)]
struct Erased {
    /// `(scope, key)` → 最早删的那条与它所在的库。
    all: std::collections::BTreeMap<(session_vault::TombstoneScope, String), (i64, Option<String>)>,
    /// 按项目根删的那些，换成注册表比较键：副本里同一目录的别的写法（UNC / 规范形）也认得出，
    /// 不必等它所属的机器收下删除记录。不带挂载表 —— 合读不为此起 wsl.exe。
    root_keys: std::collections::HashSet<String>,
}

#[cfg(feature = "store")]
impl Erased {
    fn gather<'a>(
        stores: impl IntoIterator<Item = (Option<&'a str>, &'a session_vault::TotalStore)>,
    ) -> session_vault::store::StoreResult<Self> {
        let mut erased = Self::default();
        for (store_id, store) in stores {
            for t in store.tombstones()? {
                if t.scope == session_vault::TombstoneScope::ProjectRoot {
                    erased
                        .root_keys
                        .insert(session_vault::attribution::registry_key(
                            &t.key,
                            &Vec::new(),
                        ));
                }
                let seen = erased
                    .all
                    .entry((t.scope, t.key))
                    .or_insert((t.tombstoned_at, store_id.map(str::to_string)));
                if t.tombstoned_at < seen.0 {
                    *seen = (t.tombstoned_at, store_id.map(str::to_string));
                }
            }
        }
        Ok(erased)
    }

    fn has(&self, scope: session_vault::TombstoneScope, key: &str) -> bool {
        self.all.contains_key(&(scope, key.to_string()))
    }

    /// 整个会话被盖住（按会话或按文件路径）。
    fn covers_session(&self, (_, _, path, session_id): &(String, String, String, String)) -> bool {
        self.has(session_vault::TombstoneScope::Session, session_id)
            || self.has(session_vault::TombstoneScope::SourcePath, path)
    }

    /// 一条事件被盖住（它所在的项目根被删了）。
    fn covers_root(&self, project_root: Option<&str>) -> bool {
        project_root.is_some_and(|root| {
            self.root_keys
                .contains(&session_vault::attribution::registry_key(root, &Vec::new()))
        })
    }

    fn tombstones(&self) -> Vec<session_vault::Tombstone> {
        self.all
            .iter()
            .map(|((scope, key), (at, _))| session_vault::Tombstone {
                scope: *scope,
                key: key.clone(),
                tombstoned_at: *at,
            })
            .collect()
    }
}

#[cfg(feature = "store")]
fn run_erasures(store_arg: Option<PathBuf>, stores: AllStoresArgs) -> i32 {
    let (erased, searched, unavailable) = if stores.all_stores {
        let slots = match open_all_stores(store_arg, stores.replicas) {
            Ok(slots) => slots,
            Err(why) => {
                log::error!(target: tag::CLI, "{why}");
                return 1;
            }
        };
        let (readable, unavailable) = readable_stores(&slots);
        match Erased::gather(readable.iter().map(|(id, s)| (Some(*id), *s))) {
            Ok(e) => (e, Some(readable.len()), Some(unavailable)),
            Err(e) => {
                log::error!(target: tag::CLI, "read tombstones failed: {e}");
                return 1;
            }
        }
    } else {
        let Some(store_path) = resolve_store_path(store_arg) else {
            log::error!(target: tag::CLI, "no data_local_dir; pass --store");
            return 1;
        };
        if let Some(code) = bail_unless_store_present(&store_path, 1) {
            return code;
        }
        let gathered = open_total_store_read_only(&store_path).and_then(|store| {
            let id = store.store_id()?;
            Erased::gather([(id.as_deref(), &store)])
        });
        match gathered {
            Ok(e) => (e, None, None),
            Err(e) => {
                log::error!(target: tag::CLI, "read tombstones failed: {e}");
                return 1;
            }
        }
    };
    for ((scope, key), (at, store_id)) in &erased.all {
        emit(&Out::Erasure {
            scope: scope.as_str(),
            key: key.clone(),
            tombstoned_at: *at,
            store_id: store_id.clone(),
        });
    }
    emit(&Out::ErasuresSummary {
        erasures: erased.all.len(),
        stores_searched: searched,
        stores_unavailable: unavailable,
    });
    0
}

/// 写之前确认没有别的进程开着库（同 `key-import --rekey`）；开着就给出退出码。
#[cfg(feature = "store")]
fn bail_if_held_open_elsewhere(store_path: &std::path::Path) -> Option<i32> {
    use session_vault::probe::Probed;
    match session_vault::probe::held_open_elsewhere(store_path) {
        Probed::Found(false) => None,
        Probed::Found(true) => {
            log::error!(
                target: tag::CLI,
                "the store is open in another process (QuotaBar / TumeFlow?); quit it first"
            );
            Some(1)
        }
        Probed::Absent => {
            log::error!(target: tag::CLI, "{} not found", store_path.display());
            Some(1)
        }
        Probed::Unknown(e) => {
            log::warn!(
                target: tag::CLI,
                "cannot tell whether another process has the store open ({e}); \
                 make sure QuotaBar / TumeFlow are not running"
            );
            None
        }
    }
}

/// `reattribute`：见 [`session_vault::TotalStore::reattribute`]。注册表与 `scan-all` 用同一份
/// （本机挂载表下的 `project_root_registry`），改出来的写法与重扫给的一致。
#[cfg(feature = "store")]
fn run_reattribute(apply: bool, store_arg: Option<PathBuf>) -> i32 {
    let Some(store_path) = resolve_store_path(store_arg) else {
        log::error!(target: tag::CLI, "no data_local_dir; pass --store");
        return 1;
    };
    if let Some(code) = bail_unless_store_present(&store_path, 1) {
        return code;
    }
    // 写之前确认没有别的写入方：读与写之间它追加的事件不在新的一代里。
    if apply {
        if let Some(code) = bail_if_held_open_elsewhere(&store_path) {
            return code;
        }
    }
    let opened = if apply {
        open_total_store(&store_path)
    } else {
        open_total_store_read_only(&store_path)
    };
    let store = match opened {
        Ok(s) => s,
        Err(e) => {
            log::error!(target: tag::CLI, "open total store failed: {e}");
            return 1;
        }
    };
    let registry =
        session_vault::project_root_registry(&store, &session_vault::host_drive_mounts());
    let stats = match store.reattribute(&registry, !apply) {
        Ok(stats) => stats,
        Err(e) => {
            log::error!(target: tag::CLI, "reattribute failed: {e}");
            return 1;
        }
    };
    for r in &stats.respellings {
        emit(&Out::Respelling {
            from: r.from.clone(),
            to: r.to.clone(),
            events: r.events,
            sources: r.sources,
        });
    }
    for a in &stats.ambiguous {
        emit(&Out::ReattributeAmbiguous {
            from: a.from.clone(),
            spellings: a.spellings.clone(),
            events: a.events,
            sources: a.sources,
        });
    }
    for s in &stats.skipped {
        emit(&Out::ReattributeSkip {
            source_type: s.source_type.clone(),
            source_location: s.source_location.clone(),
            source_path: s.source_path.clone(),
            reason: s.reason.clone(),
        });
    }
    emit(&Out::ReattributeSummary {
        respellings: stats.respellings.len(),
        ambiguous: stats.ambiguous.len(),
        sources_rewritten: stats.sources_rewritten,
        events_written: stats.events_written,
        skipped: stats.skipped.len(),
        dry_run: stats.dry_run,
    });
    if stats.skipped.is_empty() && stats.ambiguous.is_empty() {
        0
    } else {
        2
    }
}

/// `reclaim-rollbacks`：见 [`session_vault::TotalStore::reclaim_covered_rollbacks`]。
#[cfg(feature = "store")]
fn run_reclaim_rollbacks(apply: bool, store_arg: Option<PathBuf>) -> i32 {
    let Some(store_path) = resolve_store_path(store_arg) else {
        log::error!(target: tag::CLI, "no data_local_dir; pass --store");
        return 1;
    };
    if let Some(code) = bail_unless_store_present(&store_path, 1) {
        return code;
    }
    // 删的是历史、不可逆：不和别的写入方同时开着库。
    if apply {
        if let Some(code) = bail_if_held_open_elsewhere(&store_path) {
            return code;
        }
    }
    let opened = if apply {
        open_total_store(&store_path)
    } else {
        open_total_store_read_only(&store_path)
    };
    let store = match opened {
        Ok(s) => s,
        Err(e) => {
            log::error!(target: tag::CLI, "open total store failed: {e}");
            return 1;
        }
    };
    let stats = match store.reclaim_covered_rollbacks(!apply) {
        Ok(stats) => stats,
        Err(e) => {
            log::error!(target: tag::CLI, "reclaim-rollbacks failed: {e}");
            return 1;
        }
    };
    for g in &stats.reclaimed {
        emit(&Out::ReclaimGeneration {
            source_type: g.source_type.clone(),
            source_location: g.source_location.clone(),
            source_path: g.source_path.clone(),
            source_revision: g.source_revision,
            projection_revision: g.projection_revision,
            events: g.events,
            bytes: g.bytes,
        });
    }
    emit(&Out::ReclaimSummary {
        generations: stats.reclaimed.len(),
        events: stats.reclaimed.iter().map(|g| g.events).sum(),
        bytes: stats.reclaimed.iter().map(|g| g.bytes).sum(),
        kept: stats.kept,
        changed_meanwhile: stats.changed_meanwhile,
        dry_run: stats.dry_run,
    });
    if stats.changed_meanwhile == 0 {
        0
    } else {
        2
    }
}

#[cfg(feature = "store")]
fn run_adopt_erasures(store_arg: Option<PathBuf>, replicas: Option<PathBuf>) -> i32 {
    let slots = match open_all_stores(store_arg.clone(), replicas) {
        Ok(slots) => slots,
        Err(why) => {
            log::error!(target: tag::CLI, "{why}");
            return 1;
        }
    };
    // `open_all_stores` 的第一个是本机库，其余是副本；只收副本的。
    let (readable, unavailable) = readable_stores(&slots[1..]);
    let searched = readable.len();
    let foreign = match Erased::gather(readable.iter().map(|(id, s)| (Some(*id), *s))) {
        Ok(e) => e.tombstones(),
        Err(e) => {
            log::error!(target: tag::CLI, "read tombstones failed: {e}");
            return 1;
        }
    };
    drop(readable);
    drop(slots);
    let Some(store_path) = resolve_store_path(store_arg) else {
        log::error!(target: tag::CLI, "no data_local_dir; pass --store");
        return 1;
    };
    if let Some(code) = bail_unless_store_present(&store_path, 1) {
        return code;
    }
    // 有本机还没有的按项目根删除记录时才取挂载表 —— 取一次要起 wsl.exe，而这条命令每轮同步都跑。
    let adopted = open_total_store(&store_path).and_then(|store| {
        let local: std::collections::HashSet<_> = store
            .tombstones()?
            .into_iter()
            .map(|t| (t.scope, t.key))
            .collect();
        let new_root = foreign.iter().any(|t| {
            t.scope == session_vault::TombstoneScope::ProjectRoot
                && !local.contains(&(t.scope, t.key.clone()))
        });
        let mounts = if new_root {
            session_vault::host_drive_mounts()
        } else {
            Vec::new()
        };
        store.adopt_tombstones_covering(&foreign, &mounts)
    });
    let stats = match adopted {
        Ok(stats) => stats,
        Err(e) => {
            log::error!(target: tag::CLI, "adopt tombstones failed: {e}");
            return 1;
        }
    };
    emit(&Out::AdoptErasuresSummary {
        adopted: stats.adopted,
        already: stats.already,
        deleted_events: stats.deleted_events,
        replicas_searched: searched,
        replicas_unavailable: unavailable,
    });
    0
}

#[cfg(all(feature = "acceptance-fixtures", debug_assertions))]
fn run_fixture_append(event_file: PathBuf, store_path: PathBuf) -> i32 {
    let bytes = match session_vault::probe::read_bytes(&event_file, None) {
        session_vault::probe::Probed::Found(bytes) => bytes,
        session_vault::probe::Probed::Absent => {
            log::error!(target: tag::CLI, "synthetic fixture not found: {}", event_file.display());
            return 1;
        }
        session_vault::probe::Probed::Unknown(e) => {
            log::error!(target: tag::CLI, "read synthetic fixture failed: {e}");
            return 1;
        }
    };
    let event: RawEvent = match serde_json::from_slice(&bytes) {
        Ok(event) => event,
        Err(e) => {
            log::error!(target: tag::CLI, "parse synthetic fixture failed: {e}");
            return 1;
        }
    };
    let store = match open_total_store(&store_path) {
        Ok(store) => store,
        Err(e) => {
            log::error!(target: tag::CLI, "open isolated fixture store failed: {e}");
            return 1;
        }
    };
    // 固件只发一条事件、走增量语义。
    //
    // 🔴 这个调用点（连同下方两个测试里的）在 `acceptance-fixtures` feature 后面，
    // 默认构建与 `cargo check --bins` 都不编译它 —— 所以把签名从 `bool` 换成
    // `Projection` 时，它静默失配了一整个提交，`cargo test --lib` 全绿。
    // feature 门后的代码不在默认闸的覆盖里，改公共签名时要单独编一遍。
    match store.append_events(&[event], Projection::Append) {
        Ok(stats) => {
            emit(&Out::FixtureSummary {
                appended: stats.appended,
                skipped_dup: stats.skipped_dup,
                skipped_erased: stats.skipped_erased,
            });
            0
        }
        Err(e) => {
            log::error!(target: tag::CLI, "append isolated fixture failed: {e}");
            1
        }
    }
}

/// `pull` 的可测核心：循环翻页（`read_page(cursor, want)` 注入，便于脱库单测），逐条回调
/// `on_event(offset, event)`。
///
/// 返回 `Ok(true)` = 被 `limit` 截断（可能还有，调用方应再拉）；`Ok(false)` = 读尽
/// `since` 之后的可读事件（已追平）。
///
/// **追平判定只认 `max_scanned_offset==None`（SQL 零行），不认 `events` 空**（评审 [P1]）：
/// `read_since` 在 SQL `LIMIT` **之后**才 skip 反序列化失败的行，故一窗全是坏行（schema drift）
/// 时 `events=[]` 但 `max_scanned_offset=Some(...)`——若把它当追平，坏行之后的有效事件将
/// **永久不可达**。因此每轮把游标推进到 `max_scanned_offset`（越过坏行）而非最后一条**好**事件的
/// offset。`read_since` 只返 `offset>cursor` 的行 → `max_scanned>cursor` → 游标严格增 → 必然终止。
#[cfg(feature = "store")]
fn pull_stream<F>(
    mut read_page: F,
    since: i64,
    limit: u64,
    mut on_event: impl FnMut(i64, &RawEvent),
) -> Result<bool, session_vault::store::StoreError>
where
    F: FnMut(i64, usize) -> Result<session_vault::ReadPage, session_vault::store::StoreError>,
{
    const BATCH: usize = 1000;
    let mut cursor = since;
    let mut emitted = 0u64;
    loop {
        if limit != 0 && emitted >= limit {
            return Ok(true); // 已吐满 limit，可能还有 → 调用方据 caught_up=false 再拉
        }
        let want = if limit == 0 {
            BATCH
        } else {
            ((limit - emitted) as usize).min(BATCH)
        };
        let page = read_page(cursor, want)?;
        match page.max_scanned_offset {
            None => return Ok(false), // SQL 零行 → 真追平
            Some(max) => {
                for (offset, ev) in &page.events {
                    on_event(*offset, ev);
                    emitted += 1;
                }
                cursor = max; // 推进到扫描到的最大 offset（越过整窗坏行）
            }
        }
    }
}

#[derive(Default)]
struct ScanReadSettings {
    roots: session_vault::attribution::RootRegistry,
    roots_error: Option<String>,
    antigravity_bindings: Option<session_vault::SessionBindingRegistry>,
}

/// 只读加载本轮所用总库的项目根和 Antigravity 绑定。读取失败时仍保留已读出的项目根，
/// 原有来源继续使用它们，Antigravity 暂停发布可能更改归属的事件。
#[cfg(feature = "store")]
fn scan_read_settings(
    store_arg: Option<PathBuf>,
    include_antigravity: bool,
    probe_wsl_mounts: bool,
) -> ScanReadSettings {
    let open = || -> Result<Option<session_vault::TotalStore>, String> {
        let path = resolve_store_path(store_arg).ok_or("no data_local_dir; pass --store")?;
        if !total_store_present(&path)? {
            return Ok(None);
        }
        open_total_store_read_only(&path)
            .map(Some)
            .map_err(|error| error.to_string())
    };
    match open() {
        Ok(Some(store)) => {
            let mounts = if probe_wsl_mounts {
                session_vault::host_drive_mounts()
            } else {
                Vec::new()
            };
            let (roots, status) = store.project_root_registry_reported(&mounts);
            ScanReadSettings {
                roots,
                roots_error: status
                    .err()
                    .map(|error| format!("project roots unavailable: {error}")),
                antigravity_bindings: include_antigravity.then(|| store.load_session_bindings()),
            }
        }
        Ok(None) => ScanReadSettings::default(),
        Err(error) => ScanReadSettings {
            roots_error: Some(format!("project roots unavailable: {error}")),
            ..Default::default()
        },
    }
}

#[cfg(not(feature = "store"))]
fn scan_read_settings(
    _store_arg: Option<PathBuf>,
    _include_antigravity: bool,
    _probe_wsl_mounts: bool,
) -> ScanReadSettings {
    ScanReadSettings::default()
}

/// 解析总库路径：`--store` 优先，否则 `<data_local_dir>/svault/total_store.db`
/// 总库在不在 —— **三态收口**（task #43）。
///
/// 🔴 这里从前是九处 `if !store_path.exists()`。一次探测失败（权限、盘没挂上、
/// UNC 不通）会让 CLI 打印「total store not found」并退出 —— 一个**说得出口但错误**
/// 的诊断，而 QuotaBar / TumeFlow 那侧的调用点是 `catch SvaultError` 后静默降级
/// （beta.31 那次装机 svault 落后一个月、界面全程正常，正是这个接缝）。
///
/// `Ok(true)` 在；`Ok(false)` **确认**不在；`Err(msg)` 没问成，消息可直接打印。
#[cfg(feature = "store")]
fn total_store_present(path: &std::path::Path) -> Result<bool, String> {
    use session_vault::probe::{LocalBackend, ProbeBackend, Probed};
    match LocalBackend::unanchored().probe(path, session_vault::deadline::Deadline::unbounded()) {
        Probed::Found(_) => Ok(true),
        Probed::Absent => Ok(false),
        Probed::Unknown(e) => Err(format!("cannot tell whether the total store exists: {e}")),
    }
}

/// 九个「库不在就报错退出」的调用点共用的那段。返回 `Some(exit_code)` 表示该退出。
#[cfg(feature = "store")]
fn bail_unless_store_present(path: &std::path::Path, missing_code: i32) -> Option<i32> {
    match total_store_present(path) {
        Ok(true) => None,
        Ok(false) => {
            log::error!(target: tag::CLI, "total store not found: {}", path.display());
            Some(missing_code)
        }
        Err(why) => {
            log::error!(target: tag::CLI, "{why}");
            Some(missing_code)
        }
    }
}

/// （与 QuotaBar 写者 `main.rs` 同址）。无法确定数据目录时返回 `None`。
///
/// 🔴 **不门控 `store`**：它是纯路径运算（`dirs_next`），一行 rusqlite 都不碰，
/// 而 `store-path` 子命令**在所有构建里都存在**（它的整个用途就是「不打开库、
/// 只说出库该在哪」）。门控它会让不带 feature 的构建直接编不过 —— 实测如此。
fn resolve_store_path(arg: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(p) = arg {
        return Some(p);
    }
    dirs_next::data_local_dir().map(|d| d.join("svault").join("total_store.db"))
}

/// 状态文件里的一条：游标 + **产出它的解析器版本**。
///
/// 🔴 `parser_revision` 放在这里而不是放进 `Cursor`，有一个硬约束：`Cursor` 是库的
/// 公开类型，QuotaBar 用**结构体字面量**构造它（`svault_bridge.rs::row_to_cursor`），
/// 给它加字段会直接让宿主编不过。而这个字段只有「写总库」这一条路用得上。
///
/// `#[serde(flatten)]` 让盘上形状与旧格式**逐字兼容**（旧文件就是一张
/// `source_key → Cursor` 的表）：旧文件缺这个键 ⇒ `None` ⇒ 按「这条路还没写过库」
/// 处理，见 `run_scan_all` 里的 `owes_reparse`。**换个不兼容的格式会让整机全量重扫
/// 一遍**，而那次重扫看起来只是「今天特别慢」。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct SourceState {
    #[serde(flatten)]
    cursor: Cursor,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    parser_revision: Option<u32>,
    /// 上一次**全读**时算出的源指纹。认「同尺寸原地重写」的唯一线索。
    ///
    /// 🔴 **不能拿 `cursor.content_hash` 代替。** 「从哪里开始读」与「上一版内容是
    /// 什么」是两件事，而 `cursor_in: None`（强制全读）同时抹掉了它们 ——
    /// `scan.rs` 的注释逐字记着后果：「QuotaBar 的生产路径**永远**传不进上一版指纹，
    /// 同尺寸原地重写从来没有被识别过」。存在游标之外，那条路才通。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    fingerprint: Option<StoredFingerprint>,
}

/// 持久化形态的源指纹。**`(哈希, 覆盖长度)` 缺一不可** ——
/// 只存哈希就退回「全读 N 字节 → 追加到 M → 再全读」时把一次纯追加判成原地重写，
/// 于是总库开一代**按设计永不自动回收**的旧版本（见 `SourceFingerprint::covered_len`）。
#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredFingerprint {
    hash: String,
    covered_len: u64,
}

/// 来源的稳定身份键（跨运行定位游标）：`<type>|<location>|<path>`。
fn source_key(s: &SourceRef) -> String {
    let st = s.source_type.as_key();
    format!("{st}|{}|{}", s.source_location.as_key(), s.path.display())
}

/// 解析状态文件路径：`--state` 优先，否则 `<data_local_dir>/svault/cursors.json`。
/// 无法确定数据目录时返回 None（退化为无状态，发警告）。
fn resolve_state_path(arg: Option<PathBuf>) -> Option<PathBuf> {
    if let Some(p) = arg {
        return Some(p);
    }
    match dirs_next::data_local_dir() {
        Some(d) => Some(d.join("svault").join("cursors.json")),
        None => {
            log::warn!(
                target: tag::CLI,
                "no data_local_dir; running stateless (pass --state to persist cursors)"
            );
            None
        }
    }
}

fn antigravity_state_path(base: &std::path::Path) -> PathBuf {
    let mut path = base.as_os_str().to_os_string();
    path.push(".antigravity.json");
    PathBuf::from(path)
}

fn load_scan_cursors(
    base: Option<&std::path::Path>,
    shared: Option<&std::path::Path>,
    dedicated: Option<&std::path::Path>,
) -> (HashMap<String, SourceState>, HashMap<String, SourceState>) {
    let mut shared_cursors = shared.and_then(load_cursors).unwrap_or_default();
    let dedicated_cursors = dedicated.map_or_else(HashMap::new, |path| {
        load_cursors(path).unwrap_or_else(|| {
            // 首次切到专属文件时承接开发版已有游标。单选只读旧文件，混选复用已载入的表。
            if shared.is_none() {
                shared_cursors = base.and_then(load_cursors).unwrap_or_default();
            }
            let prefix = format!("{}|", SourceType::AntigravityCli.as_key());
            shared_cursors
                .iter()
                .filter(|(key, _)| key.starts_with(&prefix))
                .map(|(key, cursor)| (key.clone(), cursor.clone()))
                .collect()
        })
    });
    (shared_cursors, dedicated_cursors)
}

/// 确认缺席时返回 None。损坏或读失败时警告并从空表开始。
fn load_cursors(path: &std::path::Path) -> Option<HashMap<String, SourceState>> {
    let bytes = match session_vault::probe::read_bytes(path, None) {
        session_vault::probe::Probed::Found(b) => b,
        // 没有状态文件 = 第一次跑，是事实。
        session_vault::probe::Probed::Absent => return None,
        session_vault::probe::Probed::Unknown(e) => {
            log::warn!(target: tag::CLI, "read state failed (starting empty): {e}");
            return Some(HashMap::new());
        }
    };
    Some(match serde_json::from_slice(&bytes) {
        Ok(m) => m,
        Err(e) => {
            log::warn!(target: tag::CLI, "parse state failed (starting empty): path={} err={e}", path.display());
            HashMap::new()
        }
    })
}

fn save_scan_state(path: &std::path::Path, cursors: &HashMap<String, SourceState>) -> bool {
    match save_cursors(path, cursors) {
        Ok(()) => {
            log::info!(target: tag::CLI, "state saved: path={} entries={}", path.display(), cursors.len());
            true
        }
        Err(e) => {
            log::error!(target: tag::CLI, "save state failed: path={} err={e}", path.display());
            false
        }
    }
}

/// 原子写状态文件：独占创建同目录的暂存文件，避免覆盖别名或写出半份状态。
fn save_cursors(
    path: &std::path::Path,
    cursors: &HashMap<String, SourceState>,
) -> std::io::Result<()> {
    session_vault::discover::check_antigravity_state_path(path)?;
    if let Some(parent) = path.parent() {
        session_vault::probe::create_dir_all(parent)?;
    }
    let json = serde_json::to_vec_pretty(cursors)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    session_vault::probe::replace_file_atomically(path, &json)
}

#[cfg(all(test, feature = "store"))]
mod tests {
    use super::*;
    use session_vault::rawevent::{Actor, EventType, TimeConfidence, TokenUsage, SCHEMA_VERSION};
    use session_vault::TotalStore;

    /// 线上 `kind` 是契约：变体名可以改，输出的串不行。
    #[test]
    fn directory_group_keeps_its_published_kind() {
        let out = Out::DirectoryGroup {
            canonical_id: "git:example.com/o/r".into(),
            roots: Vec::new(),
            basis: "observed",
        };
        let v = serde_json::to_value(&out).unwrap();
        assert_eq!(v["kind"], "directory_group_out");
    }

    fn mk_event(seq: u64, session: &str) -> RawEvent {
        RawEvent {
            schema_version: SCHEMA_VERSION,
            source_type: SourceType::ClaudeCode,
            source_location: SourceLocation::Local,
            source_path: "/p/file.jsonl".to_string(),
            source_session_id: session.to_string(),
            seq,
            event_key: None,
            source_mode: SourceMode::AppendLog,
            cwd: Some("/work".to_string()),
            project_root: Some("/work".to_string()),
            project_root_source: Some("cwd".to_string()),
            workspace_location: Some("local".to_string()),
            event_type: EventType::Message,
            actor: Some(Actor::User),
            occurred_at: Some("2026-06-01T10:00:00Z".to_string()),
            time_confidence: TimeConfidence::High,
            model: None,
            effort: None,
            usage: Some(TokenUsage::default()),
            content: Some(format!("c{seq}")),
            parent_ref: None,
            content_hash: None,
            artifact_kind: None,
            observed_at: None,
            modified_at: None,
            message_id: None,
            request_id: None,
            input_origin: None,
            usage_evidence: None,
        }
    }

    /// 收集 `pull_stream` 的回调到 `(offset, RawEvent)` 列表，便于断言。
    fn collect(store: &TotalStore, since: i64, limit: u64) -> (Vec<(i64, RawEvent)>, bool) {
        let mut out = Vec::new();
        // 这个 helper 测的是 `pull_stream` 的翻页/追平语义，与选哪份投影无关，
        // 所以固定走默认（`all`）那一路。
        let hit_limit = pull_stream(
            |cursor, want| store.read_since_page(cursor, want),
            since,
            limit,
            |offset, ev| out.push((offset, ev.clone())),
        )
        .unwrap();
        (out, hit_limit)
    }

    #[test]
    fn pull_advances_past_all_bad_row_window() {
        // 评审 [P1]：一窗全是坏行时 read_since 返回 events=[] 但 max_scanned_offset=Some(_)。
        // pull_stream 必须据 max_scanned 推进游标越过坏行，最终拉到坏行之后的好事件——
        // 不能把空 events 误判成追平。用注入式 pager 精确复现该场景（不依赖真库注坏行）。
        use session_vault::ReadPage;
        let pages = vec![
            // 窗口1：两条好事件（offset 1、2）。
            ReadPage {
                events: vec![(1, mk_event(0, "s")), (2, mk_event(1, "s"))],
                max_scanned_offset: Some(2),
            },
            // 窗口2：整窗坏行 → events 空，但扫描到了 offset 4。
            ReadPage {
                events: vec![],
                max_scanned_offset: Some(4),
            },
            // 窗口3：坏行之后的好事件（offset 5）。
            ReadPage {
                events: vec![(5, mk_event(2, "s"))],
                max_scanned_offset: Some(5),
            },
            // 窗口4：SQL 零行 → 真追平。
            ReadPage {
                events: vec![],
                max_scanned_offset: None,
            },
        ];
        let mut it = pages.into_iter();
        let mut got: Vec<i64> = Vec::new();
        let hit_limit = pull_stream(
            |_cursor, _want| Ok(it.next().expect("pager called more than expected")),
            0,
            0,
            |offset, _ev| got.push(offset),
        )
        .unwrap();
        assert_eq!(got, vec![1, 2, 5], "必须越过坏行窗口拉到 offset 5");
        assert!(!hit_limit, "最终 SQL 零行 → 追平（caught_up=true）");
    }

    #[test]
    fn pull_since_filters_and_offsets_are_monotonic() {
        let store = TotalStore::open_in_memory().unwrap();
        store
            .append_events(
                &[mk_event(0, "s"), mk_event(1, "s"), mk_event(2, "s")],
                Projection::Append,
            )
            .unwrap();

        // since=0：拉全部 3 条，offset 严格递增。
        let (all, caught) = collect(&store, 0, 0);
        assert_eq!(all.len(), 3, "since=0 拉全部");
        assert!(!caught, "limit=0 读尽 → hit_limit=false（已追平）");
        assert!(
            all[0].0 < all[1].0 && all[1].0 < all[2].0,
            "offset 单调递增"
        );
        assert_eq!(all[0].1.content.as_deref(), Some("c0"));

        // since=第 1 条的 offset：只拉其后的 2 条（严格大于，不含等于）。
        let after_first = all[0].0;
        let (rest, _) = collect(&store, after_first, 0);
        assert_eq!(rest.len(), 2, "since=offset0 → 只剩 c1/c2");
        assert_eq!(rest[0].1.content.as_deref(), Some("c1"));
    }

    #[test]
    fn pull_limit_caps_batch_and_reports_hit_limit() {
        let store = TotalStore::open_in_memory().unwrap();
        store
            .append_events(
                &[
                    mk_event(0, "s"),
                    mk_event(1, "s"),
                    mk_event(2, "s"),
                    mk_event(3, "s"),
                ],
                Projection::Append,
            )
            .unwrap();

        // limit=2：只吐前 2 条，hit_limit=true（可能还有，调用方据此再拉）。
        let (first, caught) = collect(&store, 0, 2);
        assert_eq!(first.len(), 2);
        assert!(caught, "被 limit 截断 → caught_up=false");

        // 从上一轮 last_offset 续拉，把剩下的拉完。
        let next_since = first.last().unwrap().0;
        let (second, caught2) = collect(&store, next_since, 2);
        assert_eq!(second.len(), 2, "续拉剩余 2 条");
        assert!(
            caught2,
            "恰好 limit=2 取完 4 条中后 2 条 → 仍报截断（下一轮空确认追平）"
        );

        // 再拉一轮 → 空，确认追平。
        let (third, caught3) = collect(&store, second.last().unwrap().0, 2);
        assert!(third.is_empty());
        assert!(!caught3, "空批 → 已追平");
    }

    #[test]
    fn pull_empty_store_is_caught_up_immediately() {
        let store = TotalStore::open_in_memory().unwrap();
        let (out, caught) = collect(&store, 0, 0);
        assert!(out.is_empty());
        assert!(!caught, "空库即追平");
    }

    /// 锁定 NDJSON 线契约：TumeFlow（P3-③ 消费侧）按 `kind` 分流并读这些字段名，
    /// 改名 = 破坏跨语言契约，故用断言钉死 `pulled` / `pull_summary` 的外形。
    /// 🔴 **`discover` 的每一行必须带上类别** —— 消费方靠它在**发现阶段**
    /// 决定「要不要同步这个来源」。
    ///
    /// ⚠️ 实测栽过（2026-09-02）：`DiscoveredSource.artifact_kind` 一直有值，
    /// 但 `Out::Source` **没把它发出去**。于是消费方只能在拿到内容之后
    /// （`snapshots` 的 `RawEvent.artifact_kind`）才知道类别 —— 而它要的正是
    /// 「**别同步这一类**」，那时已经晚了。
    ///
    /// 🔴 这一族叫「值存在、没发出去」：库内是对的，线上少一格，而两者
    /// 在消费方眼里长得像「本仓不区分这个」。
    /// 🔴 **`--after-seq` 配多个 `--session` 必须被拒**，而不是「照做但结果没人看得懂」。
    ///
    /// `seq` 是**每个会话各自的**：拿一个 seq 去过滤 N 个会话，每个都被按别人的
    /// 进度裁一刀，结果看起来只是「少了些事件」—— **没有任何东西会报错**。
    /// ⇒ 让这个组合执行不了，比在文档里叮嘱可靠（判据能进校验，就别留在注释里）。
    #[cfg(feature = "store")]
    #[test]
    fn after_seq_with_many_sessions_is_refused_not_silently_applied() {
        let two = vec![
            "claude_code/local/p/a".to_string(),
            "claude_code/local/p/b".to_string(),
        ];
        assert_eq!(
            run_sessions_read(two.clone(), 100, Some(5), None, AllStoresArgs::default()),
            2,
            "多会话 + --after-seq 必须退 2"
        );
        // ⚠️ 反面：不给 --after-seq 时多会话是合法的，这道闸不该顺手把它也拦掉。
        // 只写正面的话，「一律退 2」也能让上面那条绿。
        // 路径中的 NUL 保证后续打开失败，不会探测一个机器上可能真实存在的库。
        assert_eq!(
            run_sessions_read(
                two,
                100,
                None,
                Some(PathBuf::from("fixture\u{0}.db")),
                AllStoresArgs::default()
            ),
            1,
            "合法的多会话参数应走到打开库失败，而不是被参数校验拦下"
        );
    }

    #[test]
    fn discover_rows_carry_the_artifact_kind() {
        let row = serde_json::to_value(Out::Source {
            source_type: SourceType::ClaudeCode,
            source_location: SourceLocation::Local,
            source_mode: SourceMode::SnapshotFile,
            path: "C:/u/.claude/tasks/a/1.json".to_string(),
            artifact_kind: Some("task".to_string()),
        })
        .unwrap();
        assert_eq!(row["kind"], "source");
        assert_eq!(
            row["artifact_kind"], "task",
            "类别没发出去 —— 消费方无法在同步前按类别排除"
        );

        // ⚠️ 反面同样要钉：`AppendLog` 没有类别（会话流不是状态快照），
        // 那一行**不该**出现这个键 —— 只写正面的话，「一律发 null」也能让上面那条绿。
        let stream = serde_json::to_value(Out::Source {
            source_type: SourceType::ClaudeCode,
            source_location: SourceLocation::Local,
            source_mode: SourceMode::AppendLog,
            path: "C:/u/.claude/projects/p/s.jsonl".to_string(),
            artifact_kind: None,
        })
        .unwrap();
        assert!(
            stream.get("artifact_kind").is_none(),
            "AppendLog 不该带类别键，得到 {stream:?}"
        );
    }

    /// 挑库：事件最多的胜；一样多时 `store_id` 小的胜；都没有就是没有；与候选的先后无关。
    #[test]
    #[cfg(feature = "store")]
    fn pick_store_depends_on_content_and_id_only() {
        assert_eq!(pick_store(&[]), None);
        assert_eq!(pick_store(&[(0, "a"), (0, "b")]), None);
        assert_eq!(pick_store(&[(2, "a"), (4, "b")]), Some(1));
        assert_eq!(pick_store(&[(3, "b"), (3, "a"), (0, "c")]), Some(1));
        let candidates = [(3, "c"), (5, "b"), (5, "a"), (1, "d")];
        let winner = candidates[pick_store(&candidates).unwrap()].1;
        let mut reversed = candidates;
        reversed.reverse();
        assert_eq!(reversed[pick_store(&reversed).unwrap()].1, winner);
        assert_eq!(winner, "a");
    }

    #[test]
    fn pull_ndjson_wire_shape_is_stable() {
        let ev = mk_event(0, "s");
        let pulled = serde_json::to_value(Out::Pulled {
            offset: 42,
            event: &ev,
            store_id: None,
        })
        .unwrap();
        assert_eq!(pulled["kind"], "pulled");
        assert_eq!(pulled["offset"], 42);
        assert_eq!(pulled["event"]["source_session_id"], "s");
        assert!(
            pulled.get("store_id").is_none(),
            "单库时 pulled 行多了一个键"
        );

        let summary = serde_json::to_value(Out::PullSummary {
            since: 10,
            last_offset: 42,
            events: 5,
            store_max_offset: 42,
            caught_up: true,
            store_id: Some("abc".into()),
        })
        .unwrap();
        assert_eq!(summary["store_id"], "abc");
        assert_eq!(summary["kind"], "pull_summary");
        assert_eq!(summary["since"], 10);
        assert_eq!(summary["last_offset"], 42);
        assert_eq!(summary["events"], 5);
        assert_eq!(summary["store_max_offset"], 42);
        assert_eq!(summary["caught_up"], true);

        let snapshot = serde_json::to_value(Out::Snapshot {
            offset: 43,
            event: &ev,
        })
        .unwrap();
        assert_eq!(snapshot["kind"], "snapshot");
        assert_eq!(snapshot["offset"], 43);
        let snapshot_summary = serde_json::to_value(Out::SnapshotSummary {
            snapshots: 1,
            source_gone: 2,
            decode_failed: 3,
            kept_unverified: 4,
        })
        .unwrap();
        assert_eq!(snapshot_summary["kind"], "snapshot_summary");
        assert_eq!(snapshot_summary["snapshots"], 1);
        assert_eq!(snapshot_summary["source_gone"], 2);
        assert_eq!(snapshot_summary["decode_failed"], 3);
        assert_eq!(snapshot_summary["kept_unverified"], 4);

        let erased = serde_json::to_value(Out::EraseSummary {
            deleted_events: 3,
            keys_destroyed: 2,
            tombstone_written: true,
        })
        .unwrap();
        assert_eq!(erased["kind"], "erase_summary");
        assert_eq!(erased["deleted_events"], 3);
        assert_eq!(erased["keys_destroyed"], 2);
        assert_eq!(erased["tombstone_written"], true);
    }

    // ── task #44：`scan-all --write-store` ──────────────────────────────────

    const SRC_PATH: &str = "/p/file.jsonl";

    fn mk_source() -> SourceRef {
        SourceRef {
            source_type: SourceType::ClaudeCode,
            source_location: SourceLocation::Local,
            source_mode: SourceMode::AppendLog,
            path: PathBuf::from(SRC_PATH),
            project_root: None,
            artifact_kind: None,
        }
    }

    /// 造一次 append-log 观察。`fingerprint` 为 `Some` ⟺ 这一轮是**全读**
    /// （`scan.rs`：「全读才算得出整份内容的指纹」）。
    fn mk_obs(
        change: session_vault::observation::SourceChange,
        quality: session_vault::observation::ParseQuality,
        events: Vec<RawEvent>,
        full_read: bool,
    ) -> session_vault::observation::AppendLogObservation {
        session_vault::observation::AppendLogObservation {
            source_change: change,
            quality,
            events,
            cursor: Cursor::new_byte_offset(),
            source_fingerprint: full_read
                .then(|| session_vault::observation::SourceFingerprint::of(b"whole file")),
        }
    }

    fn clean() -> session_vault::observation::ParseQuality {
        session_vault::observation::ParseQuality::Clean {
            deferred_tail_bytes: 0,
        }
    }

    fn writer_over(store: session_vault::TotalStore) -> ScanWriter {
        let attribution_revision = store.attribution_revision();
        ScanWriter {
            store,
            attribution_revision,
        }
    }

    #[test]
    fn writing_the_store_defaults_to_full_but_an_explicit_metadata_is_refused() {
        // 不写库：默认不变（既有调用方依赖它）。
        assert_eq!(
            resolve_scan_profile(None, false).unwrap(),
            Profile::Metadata
        );
        // 写库：默认升到 full（§13.1「总库以 full 物化」），不必让调用方记住加参数。
        assert_eq!(resolve_scan_profile(None, true).unwrap(), Profile::Full);
        assert_eq!(
            resolve_scan_profile(Some(ProfileArg::Full), true).unwrap(),
            Profile::Full
        );
        // 🔴 显式的 metadata + 写库 = **拒绝**，不是降级成 full。
        // 悄悄改掉调用方显式写下的参数，比报错更坏。
        let err = resolve_scan_profile(Some(ProfileArg::Metadata), true).unwrap_err();
        assert!(
            err.contains("--profile full"),
            "报错要说出该怎么改，实际：{err}"
        );
        // 不写库时 metadata 仍然合法。
        assert_eq!(
            resolve_scan_profile(Some(ProfileArg::Metadata), false).unwrap(),
            Profile::Metadata
        );
    }

    /// 🔴 **先证明上面那个守卫挡的是一件真事。**
    ///
    /// `resolve_scan_profile` 拒绝 `--write-store --profile metadata`，理由是
    /// 「总库的去重键不含正文」。这条测试把那个理由**跑出来**：同一个 `seq` 先以
    /// `content=None` 落库，再以带正文的形态落库 —— 正文进不去，`appended` 为 0，
    /// **而且一个错都不报**。
    ///
    /// 没有它，守卫只是注释里的一句声明；有了它，那句声明是可执行的。
    /// 而总库 append-only、永不删 ⇒ 这一步**不可逆**，所以只能在参数层拦。
    #[test]
    fn a_metadata_event_permanently_shadows_the_full_one_that_follows() {
        let store = TotalStore::open_in_memory().unwrap();

        let mut metadata_only = mk_event(0, "s1");
        metadata_only.content = None;
        store
            .append_events(&[metadata_only], Projection::Append)
            .unwrap();

        // 同一个 (source, session, seq)，这次带正文 —— 唯一键完全相同。
        let with_body = mk_event(0, "s1");
        assert!(with_body.content.is_some());
        let stats = store
            .append_events(&[with_body], Projection::Append)
            .unwrap();

        assert_eq!(stats.appended, 0, "同 seq ⇒ INSERT OR IGNORE 全丢");
        assert_eq!(stats.skipped_dup, 1);

        let back = store.read_since(0, 10).unwrap();
        assert_eq!(back.len(), 1);
        assert_eq!(
            back[0].1.content, None,
            "🔴 正文永远进不去了，而调用方只看到一份没有错误的统计"
        );
    }

    /// 旧格式状态文件（一张 `source_key → Cursor` 的表）必须原样读得出来。
    ///
    /// 变异判据：去掉 `SourceState` 的 `#[serde(flatten)]`，这条必红 ——
    /// 而它红的方式恰好是生产里最贵的那种：解析失败 ⇒ 空表 ⇒ **整机全量重扫一遍**，
    /// 而那次重扫看起来只是「今天特别慢」。
    #[test]
    fn an_old_format_state_file_loads_and_claims_no_parser_revision() {
        let key = "claude_code|local|/p/a.jsonl".to_string();
        let mut cursor = Cursor::new_byte_offset();
        cursor.safe_offset = 42;
        cursor.size = 42;
        cursor.next_seq = 7;
        // 用**旧类型本身**序列化，而不是手写一段 JSON —— 手写的那份会跟着
        // `Cursor` 改字段一起过期，然后这条测试就开始测一个不存在的旧格式。
        let old: HashMap<String, Cursor> = [(key.clone(), cursor)].into_iter().collect();
        let on_disk = serde_json::to_string(&old).unwrap();

        let loaded: HashMap<String, SourceState> = serde_json::from_str(&on_disk).unwrap();
        let st = &loaded[&key];
        assert_eq!(st.cursor.safe_offset, 42);
        assert_eq!(st.cursor.next_seq, 7);
        // 🔴 旧文件说不出「库里那份是哪个解析器写的」⇒ `None`，**不是**「当前版本」。
        // 记成当前版本，第一次 `--write-store` 就会误判成「不欠重投影」。
        assert_eq!(st.parser_revision, None);
        assert!(st.fingerprint.is_none());
    }

    #[test]
    fn a_new_state_file_round_trips_cursor_revision_and_fingerprint() {
        let key = "claude_code|local|/p/a.jsonl".to_string();
        let mut cursor = Cursor::new_byte_offset();
        cursor.safe_offset = 99;
        let st = SourceState {
            cursor,
            parser_revision: Some(session_vault::PARSER_REVISION),
            fingerprint: Some(StoredFingerprint {
                hash: "sha256:abc".to_string(),
                covered_len: 99,
            }),
        };
        let round: HashMap<String, SourceState> = serde_json::from_str(
            &serde_json::to_string(&[(key.clone(), st)].into_iter().collect::<HashMap<_, _>>())
                .unwrap(),
        )
        .unwrap();
        let back = &round[&key];
        assert_eq!(back.cursor.safe_offset, 99);
        assert_eq!(back.parser_revision, Some(session_vault::PARSER_REVISION));
        // 🔴 覆盖长度必须一起活下来：只留哈希会让一次纯追加被判成原地重写。
        let fp = back.fingerprint.as_ref().unwrap();
        assert_eq!(fp.hash, "sha256:abc");
        assert_eq!(fp.covered_len, 99);
    }

    /// 🔴 开新代（`Rollback` / `Reparse`）**必须配一次全读**。
    ///
    /// 拿增量的尾巴去「取代一整代」，会把这个文件的当前投影换成只剩尾巴的那一份 ——
    /// 前面的事件当场从库里消失，而统计看起来完全正常。所以在写之前正向断言
    /// 「手上有全文指纹」（⟺ 本轮 start==0），断不住就**拒绝**而不是照写。
    #[test]
    fn opening_a_new_generation_from_an_incremental_read_is_refused() {
        use session_vault::observation::SourceChange;
        let store = TotalStore::open_in_memory().unwrap();
        // 先有一代，`has_prior` 才为真（否则 planner 会落到 Append，测不到这条）。
        store
            .append_events(&[mk_event(0, "s1")], Projection::Append)
            .unwrap();
        let w = writer_over(store);

        let obs = mk_obs(
            SourceChange::RollbackOrRewrite,
            clean(),
            vec![mk_event(1, "s1")],
            false, // 增量：没有全文指纹
        );
        let err = w
            .commit(
                &mk_source(),
                &obs,
                session_vault::scan_plan::ScanReasons::NONE,
                w.prior(&mk_source()).unwrap(),
            )
            .unwrap_err();
        assert!(err.contains("rollback"), "要说出是哪种开新代，实际：{err}");
        assert!(
            err.contains("incremental"),
            "要说出为什么不能写，实际：{err}"
        );
    }

    /// 同样的观察，这一轮是全读 ⇒ 放行，并且**真的开了新的源版本**。
    ///
    /// 它是上一条的对照：没有它，上一条也可能只是「commit 恒失败」。
    #[test]
    fn the_same_rewrite_on_a_full_read_opens_a_new_source_revision() {
        use session_vault::observation::SourceChange;
        let store = TotalStore::open_in_memory().unwrap();
        store
            .append_events(&[mk_event(0, "s1")], Projection::Append)
            .unwrap();
        let before = store
            .current_head("claude_code", "local", SRC_PATH)
            .unwrap();
        let w = writer_over(store);

        let obs = mk_obs(
            SourceChange::RollbackOrRewrite,
            clean(),
            vec![mk_event(0, "s2")],
            true, // 全读
        );
        let (committed, plan) = w
            .commit(
                &mk_source(),
                &obs,
                session_vault::scan_plan::ScanReasons::NONE,
                w.prior(&mk_source()).unwrap(),
            )
            .unwrap();
        match committed {
            Committed::Wrote { mode, stats } => {
                assert_eq!(mode, Projection::Rollback);
                assert!(stats.head_moved);
                // 源版本 +1、投影版本归零 —— 磁盘上那段字节已经不在了。
                assert_eq!(
                    (stats.source_revision, stats.projection_revision),
                    (before.0 + 1, 0)
                );
                // `Rollback` 的旧代是那段内容的唯一副本，永不回收。
                assert_eq!(stats.superseded_removed, 0);
            }
            Committed::Preserved => panic!("全读的重写该写进去"),
        }
        assert_eq!(
            plan.cursor(),
            session_vault::scan_plan::CursorAction::Advance
        );
    }

    /// 🔴 第一次见到一个文件时，即使观察报了源变化也**没有旧代可回退** ——
    /// 那时是 `Append`，不是 `Rollback`（`has_prior` 那一格）。
    ///
    /// `has_prior` 由**调用方在扫之前问总库**得出（`ScanWriter::has_prior`），
    /// 因为它同时决定这一轮读多少 —— 见 `scan_reasons` 与
    /// `has_projection_separates_no_rows_from_generation_zero`。
    #[test]
    fn a_rewrite_with_nothing_in_the_store_yet_is_just_an_append() {
        use session_vault::observation::SourceChange;
        let w = writer_over(TotalStore::open_in_memory().unwrap());
        let obs = mk_obs(
            SourceChange::RollbackOrRewrite,
            clean(),
            vec![mk_event(0, "s1")],
            true,
        );
        let (committed, _) = w
            .commit(
                &mk_source(),
                &obs,
                session_vault::scan_plan::ScanReasons::INITIAL,
                w.prior(&mk_source()).unwrap(),
            )
            .unwrap();
        match committed {
            Committed::Wrote { mode, stats } => {
                assert_eq!(mode, Projection::Append, "没有前代可取代 ⇒ 追加");
                assert_eq!(stats.appended, 1);
                // 🔴 没开新代：`Rollback` 那一代按设计永不自动回收，凭空开一个
                // 「没有前代可取代的空代」就是往总库里塞一件永远清不掉的垃圾。
                assert_eq!((stats.source_revision, stats.projection_revision), (0, 0));
            }
            Committed::Preserved => panic!("首次写入该落库"),
        }
    }

    /// 「没读成」不写、不推游标，而且**说得出是哪一种**。
    ///
    /// 三种 `Preserve` 共用一行输出，靠 `quality` 区分 —— 用户能做的事完全不同：
    /// `unknown` 是等一等/查权限，`poison_line` 是去看那一行。
    #[test]
    fn an_unreadable_source_is_held_not_written_and_says_which_kind() {
        use session_vault::observation::{ParseQuality, ScanFailure, SourceChange};
        let store = TotalStore::open_in_memory().unwrap();
        store
            .append_events(&[mk_event(0, "s1")], Projection::Append)
            .unwrap();
        let w = writer_over(store);

        for (quality, want) in [
            (
                ParseQuality::Unavailable(ScanFailure::Stat("gone".into())),
                "unknown",
            ),
            (
                ParseQuality::Unavailable(ScanFailure::Read("io".into())),
                "unknown",
            ),
            (
                ParseQuality::RejectedPoisonLine(session_vault::observation::ParseDiagnostics {
                    skipped_lines: 1,
                    first_warning: Some("bad line 3".into()),
                }),
                "poison_line",
            ),
        ] {
            let obs = mk_obs(SourceChange::Appended, quality, vec![], false);
            let (committed, plan) = w
                .commit(
                    &mk_source(),
                    &obs,
                    session_vault::scan_plan::ScanReasons::NONE,
                    w.prior(&mk_source()).unwrap(),
                )
                .unwrap();
            assert!(
                matches!(committed, Committed::Preserved),
                "{want}: 读不成/主动拒绝都不该写库"
            );
            assert_eq!(plan.quality().key(), want, "要说得出是哪一种");
            // 🔴 游标冻住 —— 推进会把这段字节永久跳过，而且不报错。
            assert_eq!(
                plan.cursor(),
                session_vault::scan_plan::CursorAction::Freeze
            );
        }
    }

    /// 🔴 **「首次回填」的判据是「库里没有前代」，不是「本地没有游标」。**
    ///
    /// 漏掉这一条会重造 #44 本身：状态文件里有游标、库里却没有投影（此前只吐流地
    /// 跑过，或库被删过/重建过）⇒ 从游标处续读 ⇒ **游标之前的事件永远不会再被扫到**，
    /// 而摘要只显示「本轮 0 条新增」，与「确实没有新会话」逐字相同。
    ///
    /// 反向那一格同样要钉住：手上没游标但库里有前代（宿主写的）**不是**首次 ——
    /// 判成首次就会对全机每个文件做一次没必要的全读。
    #[test]
    fn a_cursor_without_a_projection_counts_as_a_first_backfill() {
        use session_vault::scan_plan::{PriorProjection, ScanReasons};
        let full_read = |r: ScanReasons| r.wants_full_read() || r.wants_reparse();
        // 🔴 `Present` / `Absent` **只能问库拿**（`PriorProjection` 字段私有），
        // 所以这里也老老实实开内存库 —— 测试走的就是生产那条路。
        let asked = |present: bool| {
            let store = TotalStore::open_in_memory().unwrap();
            if present {
                store
                    .append_events(&[mk_event(0, "s1")], Projection::Append)
                    .unwrap();
            }
            let w = writer_over(store);
            w.prior(&mk_source()).unwrap()
        };

        // 游标在、库里空 ⇒ 首次回填 ⇒ 全读。
        let r = scan_reasons(false, asked(false));
        assert!(r.contains(ScanReasons::INITIAL));
        assert!(full_read(r), "🔴 不全读就会把游标之前的事件永久漏在库外");

        // 库里有前代 ⇒ 不是首次 ⇒ 增量（靠 seq 去重，重放幂等）。
        let r = scan_reasons(false, asked(true));
        assert!(r.is_empty());
        assert!(!full_read(r), "库里有就别全读 —— 那是一次没必要的全机重读");

        // 欠重投影 ⇒ 必须全读（`Reparse` 取代一整代，尾巴取代不了）。
        let r = scan_reasons(true, asked(true));
        assert!(r.contains(ScanReasons::PARSER_STALE));
        assert!(full_read(r));

        // 🔴 **不写库那一轮说的是「没库可问」，不是「没有前代」** —— 后者会被判成
        // 首次回填而触发一次全机全读，而这一轮本来就不打算写任何东西。
        let r = scan_reasons(false, PriorProjection::no_store());
        assert!(r.is_empty(), "没库可问 ≠ 首次回填");
        assert!(!full_read(r));
    }

    /// 🔴 **「没记过」不是「欠账」。**
    ///
    /// 第一次带 `--write-store` 跑时状态里没有解析器版本。把它当成欠账，就会开一个
    /// 新投影版本并**删掉宿主已经写在库里的那一份**（`Reparse` 的旧投影按定义可回收），
    /// 而调用方只会看到一份漂亮的统计。
    #[test]
    fn never_recorded_is_not_stale() {
        assert!(
            !owes_reprojection(true, None, 4),
            "🔴 没记过 ⇒ 这条路还没写过库 ⇒ 该 Append，不该 Reparse"
        );
        assert!(
            owes_reprojection(true, Some(3), 4),
            "记过且不同 ⇒ 欠一次重投影"
        );
        assert!(!owes_reprojection(true, Some(4), 4), "记过且相同 ⇒ 不欠");
        // 不写库就不动总库，没有「哪一代」这回事。
        assert!(!owes_reprojection(false, Some(3), 4));
    }

    /// 🔴 增量轮次算不出指纹，那时必须**保留上一版**，不能覆盖成 `None`。
    ///
    /// 覆盖掉的后果不会当场报错：下一次全读时手上没有上一版内容，于是
    /// 「同尺寸原地重写」认不出来 ⇒ 走 `Append` ⇒ 新内容按旧 seq 续写、
    /// 撞上的被 `INSERT OR IGNORE` 丢掉。而 `size`/`mtime` 那一层对这种改动全盲。
    #[test]
    fn an_incremental_round_keeps_the_previous_fingerprint() {
        let prev = SourceState {
            cursor: Cursor::new_byte_offset(),
            parser_revision: Some(session_vault::PARSER_REVISION),
            fingerprint: Some(StoredFingerprint {
                hash: "sha256:old".to_string(),
                covered_len: 10,
            }),
        };
        // 增量轮：`Projected` 与「没读全文的 Observed」都给不出指纹。
        let incremental = Scanned::Projected {
            events: vec![],
            cursor_out: Cursor::new_byte_offset(),
        };
        let next = next_state(incremental, Some(&prev), true);
        let fp = next
            .fingerprint
            .as_ref()
            .expect("增量轮不该把上一版指纹忘掉");
        assert_eq!(fp.hash, "sha256:old");
        assert_eq!(fp.covered_len, 10);

        // 全读轮：用本轮算出的那一版**覆盖**上一版（它才是最新的）。
        let full = Scanned::Observed(mk_obs(
            session_vault::observation::SourceChange::Appended,
            clean(),
            vec![],
            true,
        ));
        let next = next_state(full, Some(&prev), true);
        assert_ne!(next.fingerprint.as_ref().unwrap().hash, "sha256:old");
    }

    /// 🔴 **不写库的运行不记解析器版本。**
    ///
    /// 那个字段的含义是「这个来源**在库里的投影**是哪个解析器产出的」。只吐流的
    /// 运行根本没动库，记上它就是一句假话 —— 而它会让日后第一次 `--write-store`
    /// 误判成「不欠重投影」，于是新解析器的结果永远进不去（同 seq 被去重丢弃）。
    #[test]
    fn a_streaming_only_round_claims_no_parser_revision() {
        let scanned = || Scanned::Projected {
            events: vec![],
            cursor_out: Cursor::new_byte_offset(),
        };
        assert_eq!(next_state(scanned(), None, false).parser_revision, None);
        assert_eq!(
            next_state(scanned(), None, true).parser_revision,
            Some(session_vault::PARSER_REVISION)
        );
    }

    /// 🔴 **写库这条路必须拿到完整观察。**
    ///
    /// `scan_one` 对 append-log 走 `scan_append_log_observed`（权威），对其余形态走
    /// `scan_source`（有损投影）。这条分流写错的症状极难认：所有来源都会变成
    /// `Projected`，于是 `--write-store` 全部落进「快照不由这条路写」那一格 ——
    /// **一条都不写、一个错都不报**，摘要里只是 `written_events: 0`，
    /// 而那与「本机确实没有新会话」长得一模一样。
    ///
    /// 用 `probe::` 而不是 `std::fs::` 造 fixture：本仓的 `clippy.toml` 禁的是整个
    /// `std::fs` 模块面，测试虽可 `#[allow]`，但既然有现成的透传封装就不必开例外。
    #[test]
    fn scan_one_keeps_the_full_observation_for_append_log() {
        let dir = std::env::temp_dir().join("svault-scan-one-dispatch");
        session_vault::probe::create_dir_all(&dir).unwrap();
        let path = dir.join("t.jsonl");
        session_vault::probe::write_bytes(&path, b"{\"type\":\"user\"}\n").unwrap();
        let roots = || std::sync::Arc::new(session_vault::attribution::RootRegistry::new());

        let src = SourceRef {
            path: path.clone(),
            ..mk_source()
        };
        let (scanned, _) = scan_one(
            &src,
            None,
            None,
            None,
            Profile::Full,
            roots(),
            &Default::default(),
            &Default::default(),
            false,
            None,
        );
        assert!(
            matches!(scanned, Scanned::Observed(_)),
            "append-log 必须走观察入口 —— ScanStatus 压掉的四种含义正是写库要用的"
        );
        // 全读（`cursor_in = None`）⇒ 算得出全文指纹。下一轮把它传回去，
        // 才认得出「同尺寸原地重写」——那种改动 size 与 mtime 都可能一字不变。
        assert!(scanned.fingerprint().is_some(), "全读该算出指纹");

        // 同一个文件、声明成快照形态 ⇒ 走有损投影那条（它没有「观察」这个概念：
        // 快照的失败态是「无效 UTF-8」，塞进 `Unavailable` 会让「内容无效」
        // 伪装成「读不到」）。
        let snap = SourceRef {
            source_mode: SourceMode::SnapshotFile,
            ..src
        };
        let (scanned, _) = scan_one(
            &snap,
            None,
            None,
            None,
            Profile::Full,
            roots(),
            &Default::default(),
            &Default::default(),
            false,
            None,
        );
        assert!(matches!(scanned, Scanned::Projected { .. }));
        assert!(scanned.fingerprint().is_none(), "投影那条给不出指纹");
    }

    /// 「库里已经有这个来源的投影了吗」必须问库，而 `current_head` 答不了 ——
    /// 它对「一条记录都没有」和「第一代 `(0,0)`」返回**同一个值**。
    #[test]
    fn has_projection_separates_no_rows_from_generation_zero() {
        let store = TotalStore::open_in_memory().unwrap();
        let key = session_vault::store::SourceKey {
            source_type: SourceType::ClaudeCode,
            source_location: SourceLocation::Local,
            source_path: SRC_PATH.to_string(),
        };
        assert!(!store.has_projection(&key).unwrap());
        assert_eq!(
            store
                .current_head("claude_code", "local", SRC_PATH)
                .unwrap(),
            (0, 0)
        );

        store
            .append_events(&[mk_event(0, "s1")], Projection::Append)
            .unwrap();

        assert!(store.has_projection(&key).unwrap(), "现在有了");
        // 🔴 而头**还是** (0,0) —— 这正是它当不了 `has_prior` 判据的原因。
        assert_eq!(
            store
                .current_head("claude_code", "local", SRC_PATH)
                .unwrap(),
            (0, 0)
        );
    }
}

/// `session-range`：只输出显式范围内的匿名汇总。
#[cfg(feature = "store")]
fn run_session_range(
    projects: Vec<String>,
    start_ms: i64,
    end_ms: i64,
    day_offset_minutes: i32,
    store: PathBuf,
) -> i32 {
    let Some(projects) = projects
        .iter()
        .map(|s| {
            s.split_once('=')
                .map(|(label, id)| (label.to_owned(), id.to_owned()))
        })
        .collect::<Option<Vec<_>>>()
    else {
        eprintln!("session-range requires LABEL=ID for each project");
        return 1;
    };
    let query = match session_vault::store::SessionRangeQuery::new(
        projects,
        start_ms,
        end_ms,
        day_offset_minutes,
    ) {
        Ok(query) => query,
        Err(reason) => {
            eprintln!("session-range: {reason}");
            return 1;
        }
    };
    let mounts = session_vault::host_drive_mounts();
    match session_vault::store::session_range_report(&store, &query, &mounts) {
        Ok(report) => match serde_json::to_string(&Out::SessionRange { report: &report }) {
            Ok(line) => {
                println!("{line}");
                0
            }
            Err(_) => {
                eprintln!("session-range failed to serialize scoped metadata");
                1
            }
        },
        // The command receipt is independent of logging filters and contains no store details.
        Err(_) => {
            eprintln!("session-range failed to read complete scoped metadata");
            1
        }
    }
}

/// `sessions-recent`：按事件真实时间列出最近活跃的会话。
#[cfg(feature = "store")]
fn run_sessions_recent(
    limit: usize,
    since_ms: Option<i64>,
    store_arg: Option<PathBuf>,
    stores: AllStoresArgs,
) -> i32 {
    if stores.all_stores {
        return run_sessions_recent_all(limit, since_ms, store_arg, stores.replicas);
    }
    let Some(store_path) = resolve_store_path(store_arg) else {
        log::error!(target: tag::CLI, "no data_local_dir; pass --store");
        return 1;
    };
    if let Some(code) = bail_unless_store_present(&store_path, 1) {
        return code;
    }
    let store = match open_total_store_read_only(&store_path) {
        Ok(s) => s,
        Err(e) => {
            log::error!(target: tag::CLI, "open total store failed: {e}");
            return 1;
        }
    };
    let sessions = match store.recent_sessions(limit, since_ms) {
        Ok(v) => v,
        Err(e) => {
            log::error!(target: tag::CLI, "recent_sessions failed: {e}");
            return 1;
        }
    };
    for s in &sessions {
        emit(&Out::RecentSession {
            source_type: s.source_type.clone(),
            source_location: s.source_location.clone(),
            source_path: s.source_path.clone(),
            session_id: s.session_id.clone(),
            last_occurred_at_unix_ms: s.last_occurred_at_unix_ms,
            first_occurred_at_unix_ms: s.first_occurred_at_unix_ms,
            events: s.event_count,
            store_id: None,
        });
    }
    emit(&Out::RecentSessionsSummary {
        sessions: sessions.len(),
        stores_searched: None,
        stores_unavailable: None,
    });
    0
}

/// 多库合读用得上的库：打开了、并且有标识的（挑库要靠标识决胜负，没有标识的挑不出确定的一份）。
/// 其余记一条日志，计入「打不开」。
#[cfg(feature = "store")]
fn readable_stores(slots: &[StoreSlot]) -> (Vec<(&str, &session_vault::TotalStore)>, usize) {
    let mut readable = Vec::new();
    let mut unavailable = 0;
    for slot in slots {
        match slot {
            StoreSlot::Open {
                store_id: Some(id),
                store,
                ..
            } => readable.push((id.as_str(), store.as_ref())),
            StoreSlot::Open { path, .. } => {
                unavailable += 1;
                log::warn!(
                    target: tag::CLI,
                    "{} has no store_id yet (open it once with a current svault writer); skipped",
                    path.display()
                );
            }
            StoreSlot::Unavailable { path, reason, .. } => {
                unavailable += 1;
                log::warn!(target: tag::CLI, "{} unavailable: {reason}", path.display());
            }
        }
    }
    (readable, unavailable)
}

#[cfg(feature = "store")]
fn run_sessions_recent_all(
    limit: usize,
    since_ms: Option<i64>,
    store_arg: Option<PathBuf>,
    replicas: Option<PathBuf>,
) -> i32 {
    let slots = match open_all_stores(store_arg, replicas) {
        Ok(slots) => slots,
        Err(why) => {
            log::error!(target: tag::CLI, "{why}");
            return 1;
        }
    };
    let (readable, unavailable) = readable_stores(&slots);
    let erased = match Erased::gather(readable.iter().map(|(id, s)| (Some(*id), *s))) {
        Ok(e) => e,
        Err(e) => {
            log::error!(target: tag::CLI, "read tombstones failed: {e}");
            return 1;
        }
    };
    type Key = (String, String, String, String);
    let mut copies: std::collections::BTreeMap<Key, Vec<(usize, session_vault::RecentSession)>> =
        Default::default();
    for (i, (_, store)) in readable.iter().enumerate() {
        let sessions = match store.recent_sessions(limit, since_ms) {
            Ok(v) => v,
            Err(e) => {
                log::error!(target: tag::CLI, "recent_sessions failed: {e}");
                return 1;
            }
        };
        for s in sessions {
            let key = (
                s.source_type.clone(),
                s.source_location.clone(),
                s.source_path.clone(),
                s.session_id.clone(),
            );
            copies.entry(key).or_default().push((i, s));
        }
    }
    let mut rows = Vec::new();
    for (key, mut found) in copies {
        // 别的库里按会话或文件路径删了它：不列。（按项目根删的，这一层没有项目根可比，
        // 列出来时 `sessions-read --all-stores` 会把命中的事件滤掉。）
        if erased.covers_session(&key) {
            continue;
        }
        let chosen = if found.len() == 1 {
            0
        } else {
            let mut counts = Vec::new();
            for (i, _) in &found {
                match readable[*i].1.count_session_events(&key) {
                    Ok(n) => counts.push((n, readable[*i].0)),
                    Err(e) => {
                        log::error!(target: tag::CLI, "count_session_events failed: {e}");
                        return 1;
                    }
                }
            }
            pick_store(&counts).unwrap_or(0)
        };
        let (i, session) = found.swap_remove(chosen);
        rows.push((readable[i].0, session));
    }
    // 与单库时同序：有时间的按最近在前，没有时间的排最后；同一时刻按身份排，输出才确定。
    rows.sort_by(|(_, a), (_, b)| {
        (
            a.last_occurred_at_unix_ms.is_none(),
            std::cmp::Reverse(a.last_occurred_at_unix_ms),
        )
            .cmp(&(
                b.last_occurred_at_unix_ms.is_none(),
                std::cmp::Reverse(b.last_occurred_at_unix_ms),
            ))
            .then_with(|| (&a.source_path, &a.session_id).cmp(&(&b.source_path, &b.session_id)))
    });
    rows.truncate(limit);
    for (store_id, s) in &rows {
        emit(&Out::RecentSession {
            source_type: s.source_type.clone(),
            source_location: s.source_location.clone(),
            source_path: s.source_path.clone(),
            session_id: s.session_id.clone(),
            last_occurred_at_unix_ms: s.last_occurred_at_unix_ms,
            first_occurred_at_unix_ms: s.first_occurred_at_unix_ms,
            events: s.event_count,
            store_id: Some(store_id.to_string()),
        });
    }
    emit(&Out::RecentSessionsSummary {
        sessions: rows.len(),
        stores_searched: Some(readable.len()),
        stores_unavailable: Some(unavailable),
    });
    0
}

/// `roots`：列出注册表里的项目根 + 归属修订号。
///
/// 🔴 **每一条失败路径都退非零**，一条都不吞。这个命令的全部价值就是让消费方
/// 不必自己再发现一遍项目 —— 而一个「成功但空」的输出会让它读作「这台机器上没有
/// 项目」，然后**心安理得地回退到自己那套发现**，正好把这个命令要消除的第二份
/// 实现重新请回来。空列表只有一个合法含义：读到了，注册表里确实没有根。
fn run_store_path() -> i32 {
    match resolve_store_path(None) {
        Some(p) => {
            emit(&Out::StorePath {
                path: &p.to_string_lossy(),
            });
            0
        }
        // 🔴 推不出来是「说不出来」，不是「在当前目录」。给一个兜底路径会让调用方
        // 拿着一个看起来正常的错答案去删东西。
        None => {
            log::error!(target: tag::CLI, "no data_local_dir on this platform");
            1
        }
    }
}

fn run_memory_roots(userprofile: Option<String>, timeout_secs: u64) -> i32 {
    let profile = userprofile.or_else(|| std::env::var("USERPROFILE").ok());
    let enumeration = session_vault::memory_roots::enumerate(
        profile.as_deref(),
        session_vault::deadline::Deadline::after(std::time::Duration::from_secs(timeout_secs)),
    );
    for r in &enumeration.roots {
        emit(&Out::MemoryRoot {
            location: &r.location,
            claude_home: &r.claude_home,
            codex_home: &r.codex_home,
            fs_prefix: &r.fs_prefix,
        });
    }
    for u in &enumeration.unreachable {
        emit(&Out::MemoryRootUnreachable {
            location: &u.location,
            reason: &u.reason,
        });
    }
    emit(&Out::MemoryRootsSummary {
        roots: enumeration.roots.len(),
        unreachable: enumeration.unreachable.len(),
    });
    // 🔴 退出码 0 **即使有 unreachable**：那不是本命令的失败，它诚实地报告了。
    // 非零会让调用方走「命令挂了」那条路，把一份有效的部分答案整个丢掉。
    0
}

#[cfg(feature = "store")]
fn run_key_export(to: PathBuf) -> i32 {
    match session_vault::TotalStore::export_master_key(&to) {
        Ok(()) => {
            emit(&Out::KeyExported {
                path: to.to_string_lossy().into_owned(),
            });
            0
        }
        Err(e) => {
            log::error!(target: tag::CLI, "key export failed: {e}");
            1
        }
    }
}

#[cfg(feature = "store")]
fn run_key_import(from: PathBuf, store_arg: Option<PathBuf>, rekey: bool) -> i32 {
    // 显式给的库必须在；没给就验本机默认的库 —— 在才验。探不动不是「没有库」：那样会跳过
    // 验证、把一把打不开本机数据的钥匙装进去。
    let explicit = store_arg.is_some();
    let store = match resolve_store_path(store_arg) {
        Some(path) => match total_store_present(&path) {
            Ok(true) => Some(path),
            Ok(false) if !explicit => None,
            Ok(false) => {
                log::error!(target: tag::CLI, "total store not found: {}", path.display());
                return 1;
            }
            Err(why) => {
                log::error!(target: tag::CLI, "key import aborted: {why}");
                return 1;
            }
        },
        None => None,
    };
    if rekey {
        let Some(store) = store else {
            log::error!(target: tag::CLI, "--rekey needs the total store (default path or --store)");
            return 1;
        };
        return match session_vault::TotalStore::rekey(&from, &store) {
            Ok(done) => {
                emit(&Out::KeyRekeyed {
                    outcome: match (&done.previous_key_backup, done.rewrapped) {
                        (Some(_), _) => "rekeyed",
                        (None, 0) => "already_present",
                        (None, _) => "healed",
                    },
                    rewrapped: done.rewrapped,
                    already: done.already,
                    previous_key_backup: done.previous_key_backup,
                });
                0
            }
            Err(e) => {
                log::error!(target: tag::CLI, "rekey failed: {e}");
                1
            }
        };
    }
    match session_vault::TotalStore::import_master_key(&from, store.as_deref()) {
        Ok(outcome) => {
            emit(&Out::KeyImported {
                outcome: match outcome {
                    session_vault::KeyImport::Installed => "installed",
                    session_vault::KeyImport::AlreadyPresent => "already_present",
                },
                verified_against_store: store.is_some()
                    && outcome == session_vault::KeyImport::Installed,
            });
            0
        }
        Err(e) => {
            log::error!(target: tag::CLI, "key import failed: {e}");
            1
        }
    }
}

#[cfg(feature = "store")]
fn run_store_info(store_arg: Option<PathBuf>) -> i32 {
    let Some(store_path) = resolve_store_path(store_arg) else {
        log::error!(target: tag::CLI, "no data_local_dir; pass --store");
        return 1;
    };
    if let Some(code) = bail_unless_store_present(&store_path, 1) {
        return code;
    }
    let store_id = match open_total_store_read_only(&store_path).and_then(|s| s.store_id()) {
        Ok(id) => id,
        Err(e) => {
            log::error!(target: tag::CLI, "read store id failed: {e}");
            return 1;
        }
    };
    emit(&Out::StoreInfo { store_id });
    0
}

#[cfg(feature = "store")]
fn run_roots(store_arg: Option<PathBuf>, duplicates: bool) -> i32 {
    let Some(store_path) = resolve_store_path(store_arg) else {
        log::error!(target: tag::CLI, "no data_local_dir; pass --store");
        return 1;
    };
    if let Some(code) = bail_unless_store_present(&store_path, 1) {
        return code;
    }
    let store = match open_total_store_read_only(&store_path) {
        Ok(s) => s,
        Err(e) => {
            log::error!(target: tag::CLI, "open total store failed: {e}");
            return 1;
        }
    };
    // 🔴 **表只读一次**，读两次会拿到两份运行期事实（中途 `wsl --shutdown` 就变），
    // 于是「用来收敛的表」与「报告说拿到了的表」可以不是同一份。
    let mounts = session_vault::host_drive_mounts();
    if mounts.is_empty() {
        log::warn!(
            target: tag::CLI,
            "drive mounts unavailable — /mnt roots will not converge with their host form;              consumers see them as separate projects (see RootsSummary.drive_mounts_available)"
        );
    }
    let (roots, attribution_revision) = match store.project_roots_report(&mounts) {
        Ok(v) => v,
        Err(e) => {
            log::error!(target: tag::CLI, "project_roots_report failed: {e}");
            return 1;
        }
    };
    for r in &roots {
        emit(&Out::ProjectRoot {
            root_key: r.root_key.clone(),
            root_path: r.root_path.clone(),
            root_source: r.root_source.clone(),
            first_seen_ms: r.first_seen_ms,
            last_seen_ms: r.last_seen_ms,
            aliases: r.aliases.clone(),
            canonical_id: r.canonical_id.clone(),
            claude_project_dirs: session_vault::project_dir::claude_project_dirs(
                &r.root_path,
                &r.aliases,
            ),
            host_path: session_vault::project_dir::host_openable_form(
                &r.root_path,
                &r.aliases,
                session_vault::pathnorm::HostPlatform::current(),
            ),
            // 拼写取自 `IdentityVerdict::as_str` —— 与库里 `outcome` 列同一份，
            // 在这里再写一遍 `match` 就是第二份实现（本仓当天刚为此栽过两次）。
            identity_verdict: r.identity_verdict.as_str(),
            identity_detail: r.identity_verdict.why().map(str::to_string),
        });
    }
    // 决定 9 的度量 —— 只在被要求时算，且**不算就报 `null`**（「没算」与「算出来
    // 是 0」是两件事；后者说「干净」，前者什么都没说）。
    let (mut dup, mut mergeable, mut checkouts, mut ambiguous) = (None, None, None, None);
    if duplicates {
        use session_vault::attribution::{same_directory_groups, GroupBasis, RootIdentity};
        let ids: Vec<RootIdentity> = roots
            .iter()
            .map(|r| RootIdentity {
                root: r.root_path.clone(),
                aliases: r.aliases.clone(),
                canonical_id: r.canonical_id.clone(),
                identity_verdict: r.identity_verdict.as_str().to_string(),
            })
            .collect();
        let grouping = same_directory_groups(&ids, &infer_distros(&roots), &mounts);
        for g in &grouping.groups {
            if g.roots.len() > 1 {
                emit(&Out::DirectoryGroup {
                    canonical_id: g.canonical_id.clone(),
                    roots: g.roots.clone(),
                    basis: match g.basis {
                        GroupBasis::Observed => "observed",
                        GroupBasis::DistroGuess => "guess",
                    },
                });
            }
        }
        for a in &grouping.ambiguous {
            emit(&Out::DirectoryAmbiguity {
                left: a.left.clone(),
                right: a.right.clone(),
                left_id: a.left_id.clone(),
                right_id: a.right_id.clone(),
            });
        }
        dup = Some(grouping.duplicate_directories());
        mergeable = Some(grouping.mergeable_duplicates());
        checkouts = Some(grouping.distinct_checkouts());
        ambiguous = Some(grouping.ambiguous.len());
    }
    emit(&Out::RootsSummary {
        roots: roots.len(),
        attribution_revision,
        checkout_missing: roots
            .iter()
            .filter(|r| r.identity_verdict.as_str() == "checkout_missing")
            .count(),
        duplicate_directories: dup,
        mergeable_duplicates: mergeable,
        distinct_checkouts: checkouts,
        ambiguous_overlaps: ambiguous,
        drive_mounts_available: !mounts.is_empty(),
    });
    0
}

/// 注册表里**实际见过**的 WSL 发行版 —— `attribute` 与 `roots --duplicates` 共用。
///
/// 🔴 不猜一个默认值（比如硬编码 `Ubuntu`）：那在别人机器上会安静地一条都展不开。
/// ⚠️ 反过来它也漏掉「装了但还没有根」的发行版 —— 那**不安全**，所以靠它相交出来的
/// 组一律标 `GroupBasis::DistroGuess`，写入侧不据此合并（见该枚举的文档）。
#[cfg(feature = "store")]
fn infer_distros(rows: &[session_vault::store::ProjectRootRow]) -> Vec<String> {
    let mut d: Vec<String> = rows
        .iter()
        .flat_map(|r| std::iter::once(&r.root_path).chain(r.aliases.iter()))
        .filter_map(|p| {
            let canon = session_vault::pathnorm::canonical_wsl_unc(p);
            let s = canon.as_deref().unwrap_or(p);
            s.strip_prefix("wsl:")
                .and_then(|rest| rest.split_once(':'))
                .map(|(distro, _)| distro.to_string())
        })
        .collect();
    d.sort();
    d.dedup();
    d
}

/// `attribute`：把路径反查成项目身份。**只读**。
///
/// 判定逻辑全在 [`session_vault::attribution::identify_path`]（纯函数、有单测）——
/// 这里只做「开库、取根、拼输出」。本仓的规矩：**探测器注入了才测得到调用点**，
/// 把判定写进 CLI 处理函数就等于它没有测试。
#[cfg(feature = "store")]
fn run_attribute(paths: Vec<String>, distros: Vec<String>, store_arg: Option<PathBuf>) -> i32 {
    use session_vault::attribution::{identify_path, PathIdentity, RootIdentity};

    let Some(store_path) = resolve_store_path(store_arg) else {
        log::error!(target: tag::CLI, "no data_local_dir; pass --store");
        return 1;
    };
    if let Some(code) = bail_unless_store_present(&store_path, 1) {
        return code;
    }
    let store = match open_total_store_read_only(&store_path) {
        Ok(s) => s,
        Err(e) => {
            log::error!(target: tag::CLI, "open total store failed: {e}");
            return 1;
        }
    };
    // 表只读一次 —— 与 `run_roots` 同一条理由（读两次会拿到两份运行期事实）。
    let mounts = session_vault::host_drive_mounts();
    // 🔴 拿不到挂载表时 `/mnt/<drive>/…` 与它的 Windows 根收敛不了，那些查询会落进
    // `unknown` —— 而「库里没有」与「本轮没拿到换算事实」必须分得开。摘要里带标志，
    // 这里再喊一声（与 `run_roots` 同一处置）。
    if mounts.is_empty() {
        log::warn!(
            target: tag::CLI,
            "drive mounts unavailable — /mnt paths cannot converge with their host roots;              such queries report unknown (see AttributeSummary.drive_mounts_available)"
        );
    }
    let (rows, _revision) = match store.project_roots_report(&mounts) {
        Ok(v) => v,
        Err(e) => {
            log::error!(target: tag::CLI, "project_roots_report failed: {e}");
            return 1;
        }
    };
    let roots: Vec<RootIdentity> = rows
        .iter()
        .map(|r| RootIdentity {
            root: r.root_path.clone(),
            // 🔴 别名必须带上：UNC 形式登记的根，它的规范形只在这里。
            aliases: r.aliases.clone(),
            canonical_id: r.canonical_id.clone(),
            identity_verdict: r.identity_verdict.as_str().to_string(),
        })
        .collect();

    // 🔴 不给 `--distro` 就**从注册表已有的规范形推**，而不是猜一个默认值：
    // 推出来的是「本机实际见过的发行版」，而猜出来的（比如硬编码 `Ubuntu`）在别人
    // 机器上会安静地一条都展不开 —— 那时 `unknown` 里全是本可以认出来的。
    // ⚠️ **根与别名都要看**：UNC 形式登记的根，发行版名只出现在它的规范形别名里。
    let distros: Vec<String> = if distros.is_empty() {
        infer_distros(&rows)
    } else {
        distros
    };
    if distros.is_empty() {
        log::warn!(
            target: tag::CLI,
            "no WSL distros known — bare Linux paths cannot be expanded and will report unknown"
        );
    }

    let (mut resolved, mut no_identity, mut ambiguous, mut unknown) = (0, 0, 0, 0);
    let mut identity_unavailable = 0;
    let mut mounts_blocked = 0;
    for path in &paths {
        let out = match identify_path(path, &distros, &roots, &mounts) {
            PathIdentity::Resolved {
                root,
                canonical_id,
                matched_form,
            } => {
                resolved += 1;
                Out::PathAttribution {
                    path: path.clone(),
                    verdict: "resolved",
                    root: Some(root),
                    canonical_id: Some(canonical_id),
                    matched_form: Some(matched_form),
                    candidates: Vec::new(),
                    tried: Vec::new(),
                    identity_verdict: None,
                    mounts_needed: false,
                }
            }
            PathIdentity::NoIdentity { root, matched_form } => {
                no_identity += 1;
                Out::PathAttribution {
                    path: path.clone(),
                    verdict: "no_identity",
                    root: Some(root),
                    canonical_id: None,
                    matched_form: Some(matched_form),
                    candidates: Vec::new(),
                    tried: Vec::new(),
                    identity_verdict: None,
                    mounts_needed: false,
                }
            }
            PathIdentity::IdentityUnavailable {
                root,
                matched_form,
                verdict,
            } => {
                identity_unavailable += 1;
                Out::PathAttribution {
                    path: path.clone(),
                    verdict: "identity_unavailable",
                    root: Some(root),
                    canonical_id: None,
                    matched_form: Some(matched_form),
                    candidates: Vec::new(),
                    tried: Vec::new(),
                    identity_verdict: Some(verdict),
                    mounts_needed: false,
                }
            }
            PathIdentity::Ambiguous { candidates } => {
                ambiguous += 1;
                Out::PathAttribution {
                    path: path.clone(),
                    verdict: "ambiguous",
                    root: None,
                    canonical_id: None,
                    matched_form: None,
                    candidates,
                    tried: Vec::new(),
                    identity_verdict: None,
                    mounts_needed: false,
                }
            }
            PathIdentity::Unknown {
                tried,
                mounts_needed,
            } => {
                unknown += 1;
                if mounts_needed {
                    mounts_blocked += 1;
                }
                Out::PathAttribution {
                    path: path.clone(),
                    verdict: "unknown",
                    root: None,
                    canonical_id: None,
                    matched_form: None,
                    candidates: Vec::new(),
                    tried,
                    identity_verdict: None,
                    mounts_needed,
                }
            }
        };
        emit(&out);
    }
    emit(&Out::AttributeSummary {
        paths: paths.len(),
        resolved,
        no_identity,
        identity_unavailable,
        ambiguous,
        unknown,
        mounts_blocked,
        distros,
        drive_mounts_available: !mounts.is_empty(),
    });
    0
}

/// `gc`：回收已被取代且来源明确的投影。
#[cfg(feature = "store")]
fn run_gc(dry_run: bool, store_arg: Option<PathBuf>) -> i32 {
    let Some(store_path) = resolve_store_path(store_arg) else {
        log::error!(target: tag::CLI, "no data_local_dir; pass --store");
        return 1;
    };
    if let Some(code) = bail_unless_store_present(&store_path, 1) {
        return code;
    }
    let store = match open_total_store(&store_path) {
        Ok(s) => s,
        Err(e) => {
            log::error!(target: tag::CLI, "open total store failed: {e}");
            return 1;
        }
    };
    match store.gc_superseded_projections(dry_run) {
        Ok(stats) => {
            emit(&Out::GcSummary {
                projections: stats.projections,
                events: stats.events,
                dry_run: stats.dry_run,
            });
            0
        }
        Err(e) => {
            log::error!(target: tag::CLI, "gc failed: {e}");
            1
        }
    }
}

/// `sessions-read`：按会话身份读当前投影的全部事件。
#[cfg(feature = "store")]
fn run_sessions_read(
    specs: Vec<String>,
    max_events: usize,
    after_seq: Option<u64>,
    store_arg: Option<PathBuf>,
    stores: AllStoresArgs,
) -> i32 {
    // 🔴 **让错的组合执行不了，而不是在文档里叮嘱。** `seq` 是每个会话各自的，
    // 拿一个 seq 去过滤多个会话几乎总是调用方搞错了 —— 而它错得很安静：
    // 每个会话都按别人的进度被裁一刀，结果看起来只是「少了些事件」。
    if after_seq.is_some() && specs.len() != 1 {
        log::error!(
            target: tag::CLI,
            "--after-seq 只能与恰好一个 --session 同用（本次 {} 个）—— seq 是每个会话各自的",
            specs.len()
        );
        return 2;
    }
    let mut sessions = Vec::new();
    for spec in &specs {
        let Some(s) = parse_session_spec(spec) else {
            log::error!(target: tag::CLI, "bad --session spec (need type/loc/path/session): {spec}");
            return 2;
        };
        sessions.push(s);
    }
    if stores.all_stores {
        return run_sessions_read_all(
            &specs,
            &sessions,
            max_events,
            after_seq,
            store_arg,
            stores.replicas,
        );
    }
    let Some(store_path) = resolve_store_path(store_arg) else {
        log::error!(target: tag::CLI, "no data_local_dir; pass --store");
        return 1;
    };
    if let Some(code) = bail_unless_store_present(&store_path, 1) {
        return code;
    }
    let store = match open_total_store_read_only(&store_path) {
        Ok(s) => s,
        Err(e) => {
            log::error!(target: tag::CLI, "open total store failed: {e}");
            return 1;
        }
    };
    match store.read_sessions_resumable(&sessions, max_events, after_seq) {
        Ok(pages) => {
            let mut total = 0u64;
            for page in &pages {
                for (offset, ev) in &page.events {
                    emit(&Out::Pulled {
                        offset: *offset,
                        event: ev,
                        store_id: None,
                    });
                }
                total += page.events.len() as u64;
            }
            // 🔴 游标行在事件之后、摘要之前 —— 消费方读完一个会话的事件，
            // 紧接着就拿到「它读到哪」，不必把整个输出缓存起来再回头找。
            for page in &pages {
                emit(&Out::SessionCursor {
                    // `index` 对回入参那一条 —— 不靠顺序猜。
                    session: specs[page.index].clone(),
                    events: page.events.len() as u64,
                    has_more: page.has_more,
                    last_seq: page.last_seq,
                    last_occurred_at: page.last_occurred_at.clone(),
                    decode_failed: page.decode_failed,
                    store_id: None,
                    found_in: None,
                    erased: None,
                });
            }
            emit(&Out::SessionsReadSummary {
                sessions: sessions.len(),
                events: total,
                // ⚠️ 旧字段**语义不动**（既有消费方在读它）：只说「有没有任何会话
                // 还有剩」。`None`（没查过）不算 —— 它没资格说「还有」。
                truncated: pages.iter().any(|p| p.has_more == Some(true)),
                stores_searched: None,
                stores_unavailable: None,
            });
            0
        }
        Err(e) => {
            log::error!(target: tag::CLI, "read_sessions failed: {e}");
            1
        }
    }
}

/// `sessions-read --all-stores`：每个会话在所有库里数一遍，按 [`pick_store`] 挑一份读。
/// 哪个库里都没有的会话也发一行游标（`found_in = 0`、`store_id = null`），不省略 ——
/// 消费方要据它说「这台机器暂时核不了」，而不是把它和「原文变了」混在一起。
#[cfg(feature = "store")]
fn run_sessions_read_all(
    specs: &[String],
    sessions: &[(String, String, String, String)],
    max_events: usize,
    after_seq: Option<u64>,
    store_arg: Option<PathBuf>,
    replicas: Option<PathBuf>,
) -> i32 {
    let slots = match open_all_stores(store_arg, replicas) {
        Ok(slots) => slots,
        Err(why) => {
            log::error!(target: tag::CLI, "{why}");
            return 1;
        }
    };
    let (readable, unavailable) = readable_stores(&slots);
    let erased = match Erased::gather(readable.iter().map(|(id, s)| (Some(*id), *s))) {
        Ok(e) => e,
        Err(e) => {
            log::error!(target: tag::CLI, "read tombstones failed: {e}");
            return 1;
        }
    };
    let mut remaining = max_events;
    let mut results = Vec::new();
    for session in sessions {
        let mut counts = Vec::new();
        for (id, store) in &readable {
            match store.count_session_events(session) {
                Ok(n) => counts.push((n, *id)),
                Err(e) => {
                    log::error!(target: tag::CLI, "count_session_events failed: {e}");
                    return 1;
                }
            }
        }
        let found_in = counts.iter().filter(|(n, _)| *n > 0).count();
        // 别的库里删了它（副本还没跟上）：不发它的事件。
        let session_erased = erased.covers_session(session);
        let page = match pick_store(&counts).filter(|_| !session_erased) {
            None => None,
            Some(k) => {
                let (id, store) = readable[k];
                match store.read_sessions_resumable(
                    std::slice::from_ref(session),
                    remaining,
                    after_seq,
                ) {
                    Ok(mut pages) => {
                        let mut page = pages.remove(0);
                        remaining -= page.events.len();
                        page.events
                            .retain(|(_, ev)| !erased.covers_root(ev.project_root.as_deref()));
                        Some((id, page))
                    }
                    Err(e) => {
                        log::error!(target: tag::CLI, "read_sessions failed: {e}");
                        return 1;
                    }
                }
            }
        };
        results.push((page, found_in, session_erased));
    }
    let mut total = 0u64;
    for (id, page) in results.iter().filter_map(|(p, _, _)| p.as_ref()) {
        for (offset, ev) in &page.events {
            emit(&Out::Pulled {
                offset: *offset,
                event: ev,
                store_id: Some(id),
            });
        }
        total += page.events.len() as u64;
    }
    for (spec, (page, found_in, session_erased)) in specs.iter().zip(&results) {
        emit(&match page {
            Some((id, page)) => Out::SessionCursor {
                session: spec.clone(),
                events: page.events.len() as u64,
                has_more: page.has_more,
                last_seq: page.last_seq,
                last_occurred_at: page.last_occurred_at.clone(),
                decode_failed: page.decode_failed,
                store_id: Some(Some(id.to_string())),
                found_in: Some(*found_in),
                erased: Some(false),
            },
            None => Out::SessionCursor {
                session: spec.clone(),
                events: 0,
                has_more: Some(false),
                last_seq: None,
                last_occurred_at: None,
                decode_failed: 0,
                store_id: Some(None),
                found_in: Some(*found_in),
                erased: Some(*session_erased),
            },
        });
    }
    emit(&Out::SessionsReadSummary {
        sessions: sessions.len(),
        events: total,
        truncated: results.iter().any(|(p, _, _)| {
            p.as_ref()
                .is_some_and(|(_, page)| page.has_more == Some(true))
        }),
        stores_searched: Some(readable.len()),
        stores_unavailable: Some(unavailable),
    });
    0
}

/// `<type>/<location>/<path>/<session>`：path 可能含 `/`，所以从两端切 —— 前两段
/// 与最后一段取值受限且不含分隔符，中间全归 path。与 EvidenceRef v1 同一个道理。
fn parse_session_spec(spec: &str) -> Option<(String, String, String, String)> {
    let parts: Vec<&str> = spec.split('/').collect();
    if parts.len() < 4 {
        return None;
    }
    Some((
        parts[0].to_string(),
        parts[1].to_string(),
        parts[2..parts.len() - 1].join("/"),
        parts[parts.len() - 1].to_string(),
    ))
}

fn run_session_origin(specs: Vec<String>) -> i32 {
    use session_vault::rawevent::SourceLocation;
    use session_vault::session_origin::{read_codex_origin, SessionOrigin};

    let mut parsed = Vec::new();
    for spec in &specs {
        let loc = parse_session_spec(spec)
            .and_then(|(t, l, p, s)| Some((t, SourceLocation::from_key(&l)?, p, s)));
        let Some(s) = loc else {
            log::error!(target: tag::CLI, "bad --session spec (need type/loc/path/session): {spec}");
            return 2;
        };
        parsed.push((spec, s));
    }
    let mut counts = [0usize; 4];
    for (spec, (source_type, location, path, session_id)) in parsed {
        let origin = if source_type == "codex" {
            read_codex_origin(
                &location,
                &path,
                &session_id,
                session_vault::deadline::Deadline::unbounded(),
            )
        } else {
            SessionOrigin::NotRecorded
        };
        let (slot, verdict, url, id, error) = match origin {
            SessionOrigin::Recorded {
                repository_url,
                canonical_id,
            } => (
                0,
                "recorded",
                Some(repository_url),
                Some(canonical_id),
                None,
            ),
            SessionOrigin::NotRecorded => (1, "not_recorded", None, None, None),
            SessionOrigin::SourceMissing => (2, "source_missing", None, None, None),
            SessionOrigin::Unreadable(e) => (3, "unreadable", None, None, Some(e)),
        };
        counts[slot] += 1;
        emit(&Out::SessionOrigin {
            session: spec,
            verdict,
            repository_url: url,
            canonical_id: id,
            error,
        });
    }
    let [recorded, not_recorded, source_missing, unreadable] = counts;
    emit(&Out::SessionOriginSummary {
        sessions: specs.len(),
        recorded,
        not_recorded,
        source_missing,
        unreadable,
    });
    0
}

/// `changes`：投影替换的变更流。
#[cfg(feature = "store")]
fn run_changes(since_seq: i64, limit: usize, store_arg: Option<PathBuf>) -> i32 {
    let Some(store_path) = resolve_store_path(store_arg) else {
        log::error!(target: tag::CLI, "no data_local_dir; pass --store");
        return 1;
    };
    if let Some(code) = bail_unless_store_present(&store_path, 1) {
        return code;
    }
    let store = match open_total_store_read_only(&store_path) {
        Ok(s) => s,
        Err(e) => {
            log::error!(target: tag::CLI, "open total store failed: {e}");
            return 1;
        }
    };
    match store
        .read_projection_changes(since_seq, limit)
        .and_then(|c| Ok((c, store.store_id()?)))
    {
        Ok((changes, store_id)) => {
            let mut last_seq = since_seq;
            for c in &changes {
                last_seq = c.seq;
                emit(&Out::ProjectionReplaced {
                    seq: c.seq,
                    at: c.at,
                    source_type: c.source_type.clone(),
                    source_location: c.source_location.clone(),
                    source_path: c.source_path.clone(),
                    old_source_revision: c.old_source_revision,
                    old_projection_revision: c.old_projection_revision,
                    new_source_revision: c.new_source_revision,
                    new_projection_revision: c.new_projection_revision,
                    reason: c.reason.clone(),
                });
            }
            emit(&Out::ChangesSummary {
                since_seq,
                last_seq,
                changes: changes.len() as u64,
                caught_up: changes.len() < limit,
                store_id,
            });
            0
        }
        Err(e) => {
            log::error!(target: tag::CLI, "read_projection_changes failed: {e}");
            1
        }
    }
}

/// `--only` 的过滤。**不挂 `feature = "store"`** —— 过滤与总库无关，
/// 挂上去只会让它在默认 `cargo test` 里缺席。
#[cfg(test)]
mod only_tests {
    use super::*;
    use std::path::PathBuf;

    fn src(t: SourceType, path: &str) -> SourceRef {
        SourceRef {
            source_type: t,
            source_location: SourceLocation::Local,
            source_mode: SourceMode::AppendLog,
            path: PathBuf::from(path),
            project_root: None,
            artifact_kind: None,
        }
    }

    fn fixture() -> Vec<SourceRef> {
        vec![
            src(SourceType::ClaudeCode, "a.jsonl"),
            src(SourceType::Jsonl, "b.jsonl"),
            src(SourceType::Codex, "c.jsonl"),
            src(SourceType::Jsonl, "d.jsonl"),
        ]
    }

    #[test]
    fn no_only_flag_changes_nothing() {
        // 既有调用方一个字节都不受影响 —— 这是这条新参数可以默认关着的前提。
        assert_eq!(select_scan_sources(fixture(), &[]).len(), 4);
    }

    #[test]
    fn only_keeps_exactly_the_requested_types() {
        let kept = select_scan_sources(fixture(), &[SourceTypeArg::Jsonl]);
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().all(|s| s.source_type == SourceType::Jsonl));
    }

    #[test]
    fn only_accepts_more_than_one_type() {
        let kept = select_scan_sources(fixture(), &[SourceTypeArg::Jsonl, SourceTypeArg::Codex]);
        assert_eq!(kept.len(), 3);
        assert!(!kept.iter().any(|s| s.source_type == SourceType::ClaudeCode));
    }

    #[test]
    fn a_wsl_source_is_filtered_out_like_any_other() {
        // 🔴 这条是这个参数存在的**理由**：`CLAUDE_CONFIG_DIR` / `CODEX_HOME`
        // 够不到 WSL 里的根，于是「靠环境变量隔离」在那条路径上失效。过滤在发现
        // 之后做，WSL 来源与本机来源在这里没有区别 —— 隔离因此是**结构性**的。
        let mut sources = fixture();
        let mut wsl = src(SourceType::Codex, "/home/u/.codex/x.jsonl");
        wsl.source_location = SourceLocation::Wsl("Distro".into());
        sources.push(wsl);
        let kept = select_scan_sources(sources, &[SourceTypeArg::Jsonl]);
        assert_eq!(kept.len(), 2, "WSL 来源必须与本机来源一样被挡在外面");
    }

    #[test]
    fn asking_for_a_type_that_is_absent_yields_nothing_not_everything() {
        // 「过滤后为空」不许退化成「那就全都要」—— 那正是护栏最容易的死法。
        assert!(select_scan_sources(fixture(), &[SourceTypeArg::Cursor]).is_empty());
    }
}
