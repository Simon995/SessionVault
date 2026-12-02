//! 显式多项目预检：只观察目录与工件元数据，不签发授权，也不进入扫描或总库。

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::deadline::Deadline;
use crate::dsh_snapshot::{discover_dsh_sessions_for_preflight, Blocked, DshRootDiscoveryReport};
use crate::probe;

/// 已由宿主核验的项目和真实会话父目录。整个切片必须属于同一 owner/host；
/// 预检不验证所有权，不应接收前端或会话自报的路径。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DshProjectRoot {
    pub project: String,
    pub sessions_root: PathBuf,
}

/// 一份项目登记的浅枚举和选代结果。`session_dir` 即旧 provider 使用的逻辑来源路径。
/// `ready_v4` 只表示元数据选代成功，不表示内容有效或会话获准。
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DshProjectPreflight {
    pub project: String,
    #[serde(flatten)]
    pub discovery: DshRootDiscoveryReport,
}

#[derive(Debug, thiserror::Error)]
pub enum DshPreflightError {
    #[error("at least one project root is required")]
    EmptyBatch,
    #[error("project identifier must be nonempty without surrounding whitespace")]
    InvalidProject,
    #[error("expected an absolute host directory without path aliases: {0}")]
    InvalidRoot(PathBuf),
    #[error("cannot verify project root {path}: {error}")]
    RootUnverified {
        path: PathBuf,
        #[source]
        error: std::io::Error,
    },
    #[error("conflicting registrations for the same directory: {first} and {second}")]
    ConflictingRoot { first: PathBuf, second: PathBuf },
    #[error("overlapping project roots: {parent} and {child}")]
    OverlappingRoots { parent: PathBuf, child: PathBuf },
    #[error("DSH preflight deadline exhausted")]
    DeadlineExhausted,
    #[error("cannot enumerate project root {path}: {reason:?}")]
    DiscoveryBlocked { path: PathBuf, reason: Blocked },
}

/// 只枚举已登记会话父目录的直接子目录。先核对整个批次，再枚举任一根；根不能
/// 确认或枚举失败时不返回部分清单。叶的选代失败则保留在该叶的报告中。
///
/// 不读取事件、启动原生运行时、加载绑定、打开状态或总库，也不回读环境里的旧配置。
/// 本接口不是访问控制或针对并发目录替换的隔离边界，不能拿报告当作捕获许可。
pub fn preflight_project_roots(
    roots: &[DshProjectRoot],
    deadline: Deadline,
) -> Result<Vec<DshProjectPreflight>, DshPreflightError> {
    if roots.is_empty() {
        return Err(DshPreflightError::EmptyBatch);
    }
    let mut registered: BTreeMap<PathBuf, &DshProjectRoot> = BTreeMap::new();
    for root in roots {
        if deadline.expired() {
            return Err(DshPreflightError::DeadlineExhausted);
        }
        if root.project.is_empty() || root.project.trim() != root.project {
            return Err(DshPreflightError::InvalidProject);
        }
        let key = verified_root_key(&root.sessions_root)?;
        if let Some(previous) = registered.get(&key) {
            // Path 的 Eq 会折叠一些路径段；去重必须要求登记的原始拼写也相同。
            if previous.project != root.project
                || previous.sessions_root.as_os_str() != root.sessions_root.as_os_str()
            {
                return Err(DshPreflightError::ConflictingRoot {
                    first: previous.sessions_root.clone(),
                    second: root.sessions_root.clone(),
                });
            }
        } else {
            registered.insert(key, root);
        }
    }
    for (key, root) in &registered {
        for ancestor in key.ancestors().skip(1) {
            if let Some(parent) = registered.get(ancestor) {
                return Err(DshPreflightError::OverlappingRoots {
                    parent: parent.sessions_root.clone(),
                    child: root.sessions_root.clone(),
                });
            }
        }
    }
    registered
        .into_values()
        .map(|root| {
            let discovery = discover_dsh_sessions_for_preflight(&root.sessions_root, deadline)
                .map_err(|reason| {
                    if deadline.expired() {
                        DshPreflightError::DeadlineExhausted
                    } else {
                        DshPreflightError::DiscoveryBlocked {
                            path: root.sessions_root.clone(),
                            reason,
                        }
                    }
                })?;
            Ok(DshProjectPreflight {
                project: root.project.clone(),
                discovery,
            })
        })
        .collect()
}

fn verified_root_key(path: &Path) -> Result<PathBuf, DshPreflightError> {
    let invalid = || DshPreflightError::InvalidRoot(path.to_path_buf());
    let spelling = path.to_str().ok_or_else(invalid)?;
    if !path.is_absolute()
        || !path
            .components()
            .any(|part| matches!(part, Component::Normal(_)))
        || spelling
            .split(std::path::is_separator)
            .any(|part| matches!(part, "." | ".."))
    {
        return Err(invalid());
    }
    let supplied = host_key(path, false).ok_or_else(invalid)?;
    let resolved = probe::resolve_plain_directory(path).map_err(|error| {
        DshPreflightError::RootUnverified {
            path: path.to_path_buf(),
            error,
        }
    })?;
    let actual = host_key(&resolved, true).ok_or_else(invalid)?;
    if supplied != actual {
        return Err(invalid());
    }
    Ok(actual)
}

#[cfg(windows)]
fn host_key(path: &Path, resolved: bool) -> Option<PathBuf> {
    use std::path::Prefix;

    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    // 不把 UNC、WSL、设备路径或其他命名空间当成本机 DSH 根。canonicalize 返回的
    // verbatim 盘符只在比较键里还原，绝不拿它构造 source_path。
    let spelling = path.to_str()?;
    let ordinary = match prefix.kind() {
        Prefix::Disk(_) => spelling,
        Prefix::VerbatimDisk(_) if resolved => spelling.strip_prefix(r"\\?\")?,
        _ => return None,
    };
    for part in path.components() {
        if let Component::Normal(name) = part {
            let name = name.to_str()?;
            if name.contains(':') || name.ends_with(['.', ' ']) {
                return None;
            }
        }
    }
    Some(PathBuf::from(crate::attribution::registry_key(
        ordinary,
        &crate::pathnorm::DriveMounts::default(),
    )))
}

#[cfg(not(windows))]
fn host_key(path: &Path, _resolved: bool) -> Option<PathBuf> {
    // Unix 的大小写与反斜杠可以区分真实目录，不能套 Windows 的比较规则。
    Some(path.components().collect())
}
