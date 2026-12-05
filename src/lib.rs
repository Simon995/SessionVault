//! SessionVault — 共享摄取内核 + RawEvent 契约。
//!
//! 设计契约见 `docs/INGEST_KERNEL.md`；字段对账见 `docs/rawevent-reconciliation.md`；
//! 日志规范见 `docs/LOGGING.md`（对齐 QuotaBar）。
//!
//! 本 crate 是 **lib + CLI(`svault`)** 双形态。lib 只发 `log` 事件、**不装 sink**
//! （ADR-026），由宿主（QuotaBar / `svault`）决定输出。
#![allow(dead_code)]

mod antigravity;
pub mod attribution;
pub mod catalog;
/// Class-B（状态制品）快照来源的枚举 —— 2026-08-16 从 QuotaBar 搬来，
/// 因为它用到的每个原语本来就在这里，宿主只是在外面拼。
pub mod class_b;
/// 被写入方就地压缩的 append-log（Codex 的 `.jsonl.zst`）：同一个逻辑来源的另一种存放形态。
pub mod compressed;
pub mod cursor;
pub mod deadline;
pub mod discover;
pub mod discovery;
/// 显式配置的 DSH v4 来源接线；未配置时不扩大发现范围。
pub mod dsh_provider;
/// DSH v4 同缓冲区核验、原生 admission、归一化与保守提交门。
pub mod dsh_snapshot;
pub mod identity;
pub mod logging;
pub mod memory_roots;
pub mod observation;
pub mod parser;
pub mod pathnorm;
/// 存在性探测的唯一原语（ADR-051 §5 / §8）——`std::fs` 的存在性调用只许出现在这里。
pub mod probe;
pub mod project_dir;
pub mod project_root;
pub mod rawevent;
pub mod report;
pub mod scan;
/// 一次扫描提交的四个决定（ADR-051 §2）——`store` 门控（它答的是「总库怎么写」之一）。
///
/// 2026-08-21 从 QuotaBar 移入：它的依赖全是本仓类型，而现在有**两个**写者要问
/// 同一组问题。理由写在模块头。
#[cfg(feature = "store")]
pub mod scan_plan;
pub mod session_binding;
pub mod session_origin;
/// 不可变 RawEvent 总库（§13 / ADR-020）——`store` feature 门控（持久化组件，内核仍无状态）。
#[cfg(feature = "store")]
pub mod store;
#[cfg(feature = "store")]
mod store_crypto;
/// 投影操作的稳定身份（ADR-051 I7）——跟着 `store` 一起门控。
///
/// 🔴 它 `use crate::store::SourceKey`，而 `store` 是门控的：不加这个门，**默认
/// feature 下 `cargo check --lib` 直接编不过**（`unresolved import crate::store`）。
/// 之所以一直没人撞到，是因为本仓的日常命令都带 `--features store` —— 默认那条路
/// 没有任何闸在走。`token` 的全部使用点都在 `store.rs` 里，门控没有代价。
#[cfg(feature = "store")]
pub mod token;
pub mod wsl;

pub use catalog::{Artifact, Profile, ProviderDescriptor};
pub use cursor::{Cursor, CursorKind, ScanResult, ScanStatus};
pub use discover::{
    decode_discovery_source_key, discover_transcripts_by_source, encode_discovery_source_key,
    DiscoveryOutcome, HostProbe, ProjectSnapshotOutcome, ProjectSnapshotRoot, SourceRef,
    UnreachableProject, LOCAL_LOCATION, UNREACHABLE_ALL_WSL,
};
pub use parser::PARSER_REVISION;
pub use pathnorm::HostPlatform;
pub use rawevent::{
    effective_view_slice, effective_view_start_index, summarize_session_usage_evidence, Actor,
    EventAttribution, EventType, InputOrigin, InputTrustLevel, RawEvent, SenderKind,
    SessionUsageSummary, SourceLocation, SourceMode, SourceType, TimeConfidence,
    TotalTokenProvenance, UsageAvailability, UsageDiagnosticReason, UsageEvidence,
    UsageExecutionBindingStatus, UsageLineageStatus, UsageRouteStatus, UsageSampleOrigin,
    UsageSampleRecord, UsageSettlementRole, JS_MAX_SAFE_INTEGER,
};
pub use report::ScanReport;
pub use session_binding::{
    BindingUncertainty, IngestAdmissionVerdict, SessionBindingRegistry, TemporaryExclusionBasis,
};
#[cfg(feature = "store")]
pub use store::{
    AdoptStats, AmbiguousSpelling, AppendStats, AttributionChange, BindingProjection, EraseStats,
    FileProjectionBatch, GcStats, GenerationCoverage, KeyImport, Projection, ProjectionChange,
    ProjectionStats, ReadPage, ReattributeSkip, ReattributeStats, RecentSession, ReclaimStats,
    ReclaimedGeneration, RecomputeStats, Rekeyed, Respelling, SessionRead, SnapshotSyncStats,
    SourceKey, StoreStatus, Tombstone, TombstoneScope, TotalStore,
};
#[cfg(feature = "store")]
pub use store_crypto::StoreKey;

use thiserror::Error;

#[derive(Debug, Error)]
pub enum Error {
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),
    #[error("parse error: {0}")]
    Parse(String),
    #[error("unsupported provider: {0}")]
    UnsupportedProvider(String),
}

pub type Result<T> = std::result::Result<T, Error>;

/// §9 `catalog()`：返回内置 provider 描述符（后续接 user_config 覆盖）。
pub fn catalog() -> Vec<ProviderDescriptor> {
    catalog::builtin_descriptors()
}

/// §9 `discover()`：发现 transcript + snapshot 来源（本地 + WSL）。
pub fn discover() -> Result<Vec<SourceRef>> {
    discover::discover_all(crate::deadline::Deadline::unbounded())
}

/// 仅发现宿主系统本机来源，不调用 WSL。用于需要确定性和文件系统隔离的宿主测试。
pub fn discover_local() -> Result<Vec<SourceRef>> {
    discover::discover_local(crate::deadline::Deadline::unbounded())
}

pub fn discover_transcripts() -> Result<Vec<SourceRef>> {
    discover::discover_transcripts(crate::deadline::Deadline::unbounded())
}

/// 同 [`discover_transcripts`]，但报出哪些位置没问成 —— 要据发现结果删存量的调用方
/// **必须**用这个（见 [`DiscoveryOutcome`]）。
///
/// 🔴 **预算由调用方给，这里不再兜底成 `unbounded()`。**（评审 P2-3）
///
/// 同族其它包装都是「注入 `unbounded()`」的便利函数，而这一个的调用方
/// （QuotaBar 的整轮刷新）**手上正好有一份预算**，却因为签名不收就把它丢了 ——
/// 那边的注释写着「一整轮的 deadline 覆盖发现与扫描」，而发现阶段实际不受约束：
/// 一个卡住的 WSL 下，同一 distro 四个 artifact 各等一次 `find` 超时，整轮预算
/// 在扫描开始前就见底了。
///
/// **一个默认参数省下的那点便利，换来的是一条无人知晓的无界路径。**
pub fn discover_transcripts_reported(
    deadline: crate::deadline::Deadline,
) -> Result<DiscoveryOutcome> {
    discover::discover_transcripts_reported(deadline)
}

pub fn discover_transcripts_local() -> Result<Vec<SourceRef>> {
    discover::discover_transcripts_local(crate::deadline::Deadline::unbounded())
}

pub fn discover_snapshots() -> Result<Vec<SourceRef>> {
    discover::discover_snapshots(crate::deadline::Deadline::unbounded())
}

/// 在宿主已确认的项目根内发现 CLAUDE.md / AGENTS.md。
///
/// 🔴 返回 [`discover::ProjectSnapshotOutcome`] 而不是裸列表 —— 「没问成」必须
/// 能说出口；预算由调用方给，理由同 [`discover_transcripts_reported`]。
pub fn discover_project_snapshots(
    roots: &[ProjectSnapshotRoot],
    deadline: crate::deadline::Deadline,
) -> discover::ProjectSnapshotOutcome {
    discover::discover_project_snapshots(roots, deadline)
}

/// 本机 WSL 里 Windows 盘的挂载表 —— **发现与归属共用的一项运行期事实**。
///
/// best-effort：没 WSL / `wsl.exe` 卡住 ⇒ 空表 ⇒ `/mnt/…` 那族不与宿主形式收敛，
/// **不是**退回按盘符猜（那会把事件归到别的项目名下）。
/// 🔴 **四种结果从前压成同一个空 vec，而只有其中一种会 log（还是 `debug` 级）。**
///
/// | 实际发生的 | 从前的返回 | 从前说了吗 |
/// | --- | --- | --- |
/// | 列不出发行版（没装 WSL / `wsl.exe` 卡住） | 空表 | ❌ |
/// | 列得出但没有默认发行版 | 空表 | ❌ |
/// | 取挂载表失败 | 空表 | 只有 `debug` |
/// | **取到了，而它本来就是空的** | 空表 | ❌ |
///
/// 后果实测过（2026-09-02 跨会话排查）：一轮重投影里 `/mnt/…` 与它的宿主形式**没有
/// 收敛**，而那一轮的日志里**关于挂载表一个字都没有** —— 于是「机制成立」查得出来，
/// 「那一轮到底是不是空表」**永远证不了**。⇒ 每一种都说出来，并且**报条数**：
/// 「0 条」与「没问成」在布尔上一样，在计数上不一样。
///
/// ⚠️ **返回类型仍然把四种压成一个空 vec** —— 消费方分不出。改类型会动两个消费者的
/// 签名，属于另一个决定；这里先让**日志**分得出（见下方 `next`）。
pub fn host_drive_mounts() -> pathnorm::DriveMounts {
    let distros = match wsl::list_distros(crate::deadline::Deadline::unbounded()) {
        Ok(d) => d,
        Err(e) => {
            log::info!(
                target: logging::tag::SCAN,
                "drive mounts: none — cannot list distros ({e}); /mnt paths will not converge with their host form"
            );
            return Vec::new();
        }
    };
    let Some(distro) = wsl::default_distro(&distros) else {
        log::info!(
            target: logging::tag::SCAN,
            "drive mounts: none — no default distro among {} listed; /mnt paths will not converge",
            distros.len()
        );
        return Vec::new();
    };
    match wsl::drive_mounts(&distro, crate::deadline::Deadline::unbounded()) {
        Ok(m) => {
            // 🔴 **报条数，不报「有没有」**：`0 条`（问到了，机器上就没有映射）与
            // 「没问成」是两件事，而布尔把它们说成同一件。
            log::info!(
                target: logging::tag::SCAN,
                "drive mounts: {} entries from distro <default>", m.len()
            );
            m
        }
        Err(e) => {
            log::info!(
                target: logging::tag::SCAN,
                "drive mounts: none — probe failed ({e}); /mnt paths will not converge with their host form"
            );
            Vec::new()
        }
    }
}

/// 读出项目根注册表 —— **归属的唯一输入**（ADR-050）。
///
/// 🔴 **收口在这里，因为它有两个客户端**（QuotaBar 的 session index、`svault scan-all`），
/// 而「注册表 = 表里的行 + 本机挂载表」这条规则若各写一遍，两边会对「哪些路径算同一个
/// 根」给出不同答案 —— 而 `project_root` 本该是事件的客观属性，不是「取决于谁跑」。
/// 本仓已有判例：会话枚举曾有两条路径，对「有哪些文件」给出 201 vs 23 两个答案。
///
/// `mounts` 显式传入（而不是在函数里读）：发现侧也要用同一份表，读两次会拿到两份
/// 运行期事实，而它们**可以不同**（中途 `wsl --shutdown`）。
#[cfg(feature = "store")]
pub fn project_root_registry(
    store: &TotalStore,
    mounts: &pathnorm::DriveMounts,
) -> attribution::RootRegistry {
    store.project_root_registry(mounts)
}

/// §9 `scan()`：单来源增量扫描（按 source_mode 分派）。
///
/// `roots` 是已知项目根的注册表 —— 归属的**唯一**输入（ADR-050 步 3）。
/// 🔴 **空注册表合法**，含义是「一个根都不知道」⇒ 每条路径归 `Unattributed`。
/// 它不是「退回旧的 cwd 兜底」：调用方**必须**显式决定给什么，而给不出来时
/// 得到的是「说不出来」，不是另一个答案。
pub fn scan(
    source: &SourceRef,
    cursor_in: Option<Cursor>,
    profile: Profile,
    roots: std::sync::Arc<crate::attribution::RootRegistry>,
) -> ScanResult {
    scan::scan_source(
        source,
        cursor_in,
        profile,
        roots,
        crate::deadline::Deadline::unbounded(),
    )
}
