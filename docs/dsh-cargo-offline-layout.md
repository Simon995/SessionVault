# DSH Linux 矩阵前置：Cargo 离线源布局预检

[离线材料预检](dsh-rc2-source-qualification.md#离线材料预检) 的 `archive_only` 回执只覆盖静态归档。本门用 crates.io 的 Cargo 原生 `local-registry` 验证依赖能否离线解析，复用锁解析、文件树摘要和命令退出留证工具。可独立运行，也可由[资格驱动的离线预检](#资格驱动的离线预检)调用。索引由调用者提供。

## 输入和信任边界

- `--project` 是调用者已确认的稳定、可信单包源码目录，包含 `Cargo.toml` 和版本 4 的 `Cargo.lock`。布局门验证锁，不复验完整候选源码。Git、path 依赖和其他 registry 不在本门范围内：锁中只允许根包和 crates.io 依赖。
- `--archive-root` 指向已经验真的 `.crate` 原始归档目录。`--lock-sha256` 与 `--archive-sha256` 应从同一份已独立钉定的期望清单取得，分别对应 `lockSha256` 和 `cargoSha256`；不要对新收到的材料现场取摘要来补缺失的可信值。归档逐项与锁比较，同时核对树摘要。
- `--registry` 指向独立的标准本地 registry 目录：根下是与归档完全相符的 `.crate`，`index/` 是 Cargo 本地索引。预检拒绝受检路径中的链接，不从其他缓存或目录补齐。用 Cargo 自身验证索引与锁是否能共同解析，不解释索引格式。
- 从可信开发工作树用本机已安装的 Node、uv/Python、Cargo/Rust 运行；不使用材料中的工具。宿主工具链和预检所处的可信目录链是信任前提。运行期间保持输入稳定。Windows 下使用本地盘符的绝对路径。

```sh
node scripts/check-dsh-cargo-layout.mjs --project "<absolute-trusted-project>" --archive-root "<absolute-verified-archives>" --registry "<absolute-local-registry>" --lock-sha256 "<pinned-lock-sha256>" --archive-sha256 "<pinned-archive-sha256>"
node --test scripts/dsh-offline-cargo-layout.test.mjs
```

每轮在可信工作树的 `target/` 中建立独占的 `CARGO_HOME` 与构建目录，用指定的本地 registry 替换 crates.io。先运行 `cargo locate-project --workspace --locked --offline`，检查 Cargo 命中的工作区 manifest 就是获准源码根内的 `Cargo.toml`。如果 Cargo 选中父工作区，布局门停在 `workspace` 阶段。`cargo metadata --locked --offline --all-features --format-version 1` 返回后，再核 `workspace_root` 和其中 `Cargo.lock` 的实际路径和原始字节。索引必须解析出根项目、全部锁定的 crates.io 包及隔离缓存中的解包位置。

`layout_verified`（退出 `0`）记录 `workspaceRoot` 与 `effectiveLock`（实际路径和 SHA-256）。`blocked`（退出 `1`）报告失败阶段。两种终态均记录 `build: not_run` 和 `matrix: not_run`。独立运行的证据在当轮 `target/dsh-cargo-layout-gate-*/`，资格驱动调用时在当轮 `cargo-layout/`。

## 资格驱动的离线预检

在归档期望 JSON 的 schema 3 字段之外，绑定模式要求同一份独立钉定清单提供 `indexSha256`（`<registry>/index` 的文件树摘要）和 `metadataTools`（`node`、`cargo`、`rustc` 三个宿主可执行文件的字节 SHA-256）。后者独立于 `toolchain/` 中的目标工具制品。使用实际可执行文件的绝对路径，例如 `rustup which cargo` 与 `rustup which rustc` 的输出。用可信宿主 Git、uv 和已安装的 Python 核归档及锁，uv 禁用联网和 Python 下载。

```sh
node scripts/verify-dsh-rc2-qualification.mjs --offline-preflight \
  --offline-bundle "<absolute-bundle>" --offline-manifest "<absolute-expected-json>" \
  --offline-manifest-sha256 "<independently-pinned-sha256>" \
  --offline-commit "<full-candidate-commit>" --offline-target x86_64-unknown-linux-gnu \
  --offline-registry "<absolute-local-registry>" \
  --offline-metadata-cargo "<absolute-cargo-executable>" --offline-metadata-rustc "<absolute-rustc-executable>"
```

资格入口先验证清单原始字节，再启动当轮归档验证器，要求它确认同一提交、目标、清单、锁、归档及目标工具链。归档回执新增经 Git blob 核过的 `sourceSha256`。布局验证器从同一个材料目录读取 `source/` 和 `cargo/`，在运行 Cargo 前核源码树和锁、两份归档、指定索引和宿主工具。两份归档分别是原始 `.crate` 目录和 registry 里的 `.crate` 文件，逐项与同一锁校验。布局运行使用显式宿主 Cargo 路径和 `RUSTC`，丢弃继承的 Cargo、编译器包装器与 rustup 环境覆盖。若验证工作目录的祖先存在 `.cargo/config` 或 `.cargo/config.toml`，绑定模式会报 `cargo_config`，以免 Cargo 合并环境中的其他来源或包装器。Cargo 结束后复核锁、源码树、registry 和宿主工具。

`offline_inputs_bound`（退出 `0`）保存同轮 `archive_only` 和 `layout_verified` 回执，并将 `workspaceRoot` 和 `effectiveLock` 绑定到经过 Git blob 验证的 `<bundle>/source` 及其中的 `Cargo.lock`。`blocked`（退出 `1`）给出失败阶段。进入子验证器后，`status.json` 及相应 stdout、stderr、原生命令退出记录留在独占 `target/` 目录。只认当轮子进程以 `0` 退出且回执字段与材料一致的结果。离线参数和旧资格驱动的 `--dsh-package`、`--source-repo`、`--candidate-file`、`--only` 互斥。两种终态均为 `build: not_run`、`matrix: not_run`。

布局验证器为 `cargo-locate-project` 和 `cargo-metadata` 分别保存 `<stage>.started.json`。文件在尝试启动前写入，包含命令、参数和绝对截止时刻。独立监督进程直接启动并观察 Cargo，沿用资格驱动的绝对截止。上级提前退出或 IPC 断开时，监督进程可以在原截止之前清理。到期后资格驱动关闭 IPC，限时等待布局进程保存回执，必要时强制收尾。直接超时且直接子进程尚未退出时，Windows 沿用 `taskkill /T /F`，POSIX 向进程组发送 `SIGKILL`。直接子进程已退出但退出观察达到或越过截止时，Windows 通过 `Win32_Process` 筛选存活后代（任何同 PID 存活均截断，递归不选早于父创建的节点），在判断 `HasExited` 前先通过 `Process.Handle` 显式锁定原生句柄直至 `Dispose`，核对精确微秒创建时间并在父链身份逐层确认后再终止（父未确认的递归候选跳过并记为未确认），POSIX 在 Linux 经 `/proc/<pid>/stat`（含 `pgrp`/`session` 与 `starttime` 核验）、其余 POSIX 经 `ps` 清理存活后代并避开已复用的根 PID。

阶段最终回执 `<stage>.json` 与 stdout/stderr 同目录。`exit_observed` 表示监督进程收到了实际命令的原生退出事件，`exit_observed_at` 记录观察时刻（Unix 时间戳，毫秒），`rc` 与 `signal` 保留原生值。观察时刻达到或越过截止，即使先收到退出事件且 `rc=0`，该命令仍以 `ETIMEDOUT` 拒绝通过，并按同一平台隔离规则收尾可能仍存活的后代进程，再按实际收尾结果写入 `cleanup_confirmed`。截止前的 IPC 失联用 `EPARENTLOST` 表示。`cleanup_confirmed` 为真时，监督进程已确认原进程树无残留存活后代并观察到直接子进程退出。

只有启动记录时，退出状态仍未知。若布局进程能继续汇报，则以 `COMMAND_OUTCOME_UNKNOWN` 拒绝通过。若外层已强制终止，按同一目录的阶段证据判断，外层的 `rc` 只属于布局验证器。合成回归覆盖截止前、截止时及截止后观察（含存活后代与无关兄弟进程对照）、Windows/POSIX PID 复用筛选边界，以及上级退出、IPC 断开和最终回执缺失。失联用例先验证空临时文件尚未触发就绪，再用同目录改名发布完整 PID，核 PID 存活后才触发失联，最后核该 PID 已退出。

输入目录必须在预检期间保持稳定，回执记录本轮观察。实际目标机 ABI、sysroot、动态依赖和 SDK 执行留给独立真矩阵。合成回归入口为 `node --test scripts/dsh-offline-closure.test.mjs scripts/dsh-offline-cargo-layout.test.mjs scripts/dsh-installed.test.mjs`：

- 若仓库祖先目录存在 `.cargo/config` 或 `.cargo/config.toml`，`scripts/dsh-offline-closure.test.mjs` 支持通过 `SVAULT_DSH_OFFLINE_TEST_ROOT` 指定已预检无上级 Cargo 配置且非链接的隔离根目录运行正常夹具；生产布局门与负例仍保留对上级 Cargo 配置的拒绝。
- 绑定对照支持通过 `SVAULT_DSH_OFFLINE_CARGO` 与 `SVAULT_DSH_OFFLINE_RUSTC` 成对显式指定本机可执行文件；未指定时默认调用 `rustup which`（显式设 `RUSTUP_AUTO_INSTALL=0` 并带超时），无 `rustup` 时回退在 `PATH` 查找实际可执行文件。
- 历史提交 `6247494` 的归档核验已收口到专属用例内；浅克隆仅明确跳过该用例（设置 `SVAULT_DSH_OFFLINE_REQUIRE_CANDIDATE=1` 时浅克隆也拒绝跳过），正式离线材料门 `check-dsh-offline-closure.mjs` 始终要求候选提交对象存在于本地 Git 对象库。

真实材料与其运行窗口见[待做清单](backlog.md#执行顺序)。
