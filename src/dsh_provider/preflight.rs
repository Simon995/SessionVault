//! 显式多项目预检：只观察目录与工件元数据，不签发授权，也不进入扫描或总库。

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

use serde::Serialize;

use crate::deadline::Deadline;
use crate::dsh_snapshot::{
    list_dsh_session_dirs, select_dsh_session_dirs, Blocked, DiscoveryMode, DshRootDiscoveryReport,
};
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
    #[error("project root has the same physical identity as one of its ancestors: {0}")]
    RootReentersAncestor(PathBuf),
    #[error("cannot verify session directory {path}: {error}")]
    SessionUnverified {
        path: PathBuf,
        #[source]
        error: std::io::Error,
    },
    #[error("session directory {leaf} is also registered as a project root: {root}")]
    SessionIsRoot { leaf: PathBuf, root: PathBuf },
    #[error("session directory {leaf} is an ancestor of a registered project root: {root}")]
    SessionIsRootAncestor { leaf: PathBuf, root: PathBuf },
    #[error("same physical session directory discovered at {first} and {second}")]
    DuplicateSession { first: PathBuf, second: PathBuf },
    #[error("DSH preflight deadline exhausted")]
    DeadlineExhausted,
    #[error("cannot enumerate project root {path}: {reason:?}")]
    DiscoveryBlocked { path: PathBuf, reason: Blocked },
}

/// 只枚举已登记会话父目录的直接子目录。先核根，再核整批叶的拼写和物理身份，
/// 然后才选代。根或叶不能确认时不返回部分清单；选代失败保留在该叶的报告中。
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
    let mut registered: BTreeMap<probe::DirectoryIdentity, (&DshProjectRoot, Vec<_>)> =
        BTreeMap::new();
    for root in roots {
        if deadline.expired() {
            return Err(DshPreflightError::DeadlineExhausted);
        }
        if root.project.is_empty() || root.project.trim() != root.project {
            return Err(DshPreflightError::InvalidProject);
        }
        let observed = observe_root(&root.sessions_root)?;
        if let Some((previous, _)) = registered.get(&observed.identity) {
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
            registered.insert(observed.identity, (root, observed.ancestors));
        }
    }
    let mut root_ancestors = BTreeMap::new();
    for (identity, (root, ancestors)) in &registered {
        for ancestor in ancestors {
            if identity == ancestor {
                return Err(DshPreflightError::RootReentersAncestor(
                    root.sessions_root.clone(),
                ));
            }
            if let Some((parent, _)) = registered.get(ancestor) {
                return Err(DshPreflightError::OverlappingRoots {
                    parent: parent.sessions_root.clone(),
                    child: root.sessions_root.clone(),
                });
            }
            root_ancestors.entry(*ancestor).or_insert(*root);
        }
    }
    let discovery_error = |path: &Path, reason| {
        if deadline.expired() {
            DshPreflightError::DeadlineExhausted
        } else {
            DshPreflightError::DiscoveryBlocked {
                path: path.to_path_buf(),
                reason,
            }
        }
    };
    // 输出按逻辑路径排序，不让文件系统分配的身份决定报告顺序。
    let mut roots: Vec<_> = registered.values().map(|(root, _)| *root).collect();
    roots.sort_unstable_by(|a, b| a.sessions_root.cmp(&b.sessions_root));
    let mut batches = Vec::with_capacity(roots.len());
    let mut seen = BTreeMap::new();
    let mode = DiscoveryMode::Preflight(deadline);
    for root in roots {
        let subdirs = list_dsh_session_dirs(&root.sessions_root, mode)
            .map_err(|reason| discovery_error(&root.sessions_root, reason))?;
        for (_, path) in &subdirs {
            if deadline.expired() {
                return Err(DshPreflightError::DeadlineExhausted);
            }
            let identity = probe::plain_directory_identity(path).map_err(|error| {
                DshPreflightError::SessionUnverified {
                    path: path.clone(),
                    error,
                }
            })?;
            if let Some((registered_root, _)) = registered.get(&identity) {
                return Err(DshPreflightError::SessionIsRoot {
                    leaf: path.clone(),
                    root: registered_root.sessions_root.clone(),
                });
            }
            if let Some(registered_root) = root_ancestors.get(&identity) {
                return Err(DshPreflightError::SessionIsRootAncestor {
                    leaf: path.clone(),
                    root: registered_root.sessions_root.clone(),
                });
            }
            if let Some(first) = seen.insert(identity, path.clone()) {
                return Err(DshPreflightError::DuplicateSession {
                    first,
                    second: path.clone(),
                });
            }
        }
        batches.push((root, subdirs));
    }

    // 确认每个物理会话叶在批次中只出现一次后，才进入任何叶枚举工件。
    batches
        .into_iter()
        .map(|(root, subdirs)| {
            let discovery = select_dsh_session_dirs(&root.sessions_root, subdirs, None, mode)
                .map_err(|reason| discovery_error(&root.sessions_root, reason))?;
            Ok(DshProjectPreflight {
                project: root.project.clone(),
                discovery,
            })
        })
        .collect()
}

fn observe_root(path: &Path) -> Result<probe::ObservedDirectory, DshPreflightError> {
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
    let supplied = host_root_spelling_key(path, false).ok_or_else(invalid)?;
    let observed = probe::observe_plain_directory(path).map_err(|error| {
        DshPreflightError::RootUnverified {
            path: path.to_path_buf(),
            error,
        }
    })?;
    let actual = host_root_spelling_key(&observed.resolved, true).ok_or_else(invalid)?;
    if supplied != actual {
        return Err(invalid());
    }
    Ok(observed)
}

// 只把同一登记的输入与其解析路径对照，不用于跨根判重或判断父子关系。
#[cfg(windows)]
fn host_root_spelling_key(path: &Path, resolved: bool) -> Option<PathBuf> {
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
            if !probe::plain_windows_component(name.to_str()?) {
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
fn host_root_spelling_key(path: &Path, _resolved: bool) -> Option<PathBuf> {
    // Unix 的大小写与反斜杠可以区分真实目录，不能套 Windows 的比较规则。
    Some(path.components().collect())
}
