# DSH rc.2 来源侧隔离验证

实验日期：2026-11-13；交付状态于 2026-11-16 核对。实验仅覆盖本机 Windows、Node `v25.2.1`、无模型合成来源；未打开真库或启动 Host/UI。源码 `a1435f5` 已合入并推送 main；这不代表已随独立 CLI 发布或在消费者安装。当前任务与交付状态统一见 [backlog.md](backlog.md)。

## 接线与固定证据

基线为 `74e9ca648f6d81db0694e281c45dd509d225634c`，候选适配与审查修复由分支 `fix/dsh-rc2-qualification` 合入为 `a1435f5`。以下保留该次隔离验证的取数口径与证据；不能由来源侧合成通过推导宿主生产准入通过。

共享 `scripts/dsh-installed.mjs` 保留默认 `0.2.2-rc.1`，继续接受 `0.2.1-rc.5` / `0.2.2-rc.1`，显式增加 `0.2.2-rc.2`。安装入口先取 `realpath`，再按真实 package.json 建立模块解析锚点，以兼容 pnpm 目录链接。原生 admission 和各检查报告使用 `installation.version`，不以默认版本常量替代实测。

本轮显式安装的 manifest 实测为 `@deepseek-ai/dsh@0.2.2-rc.2`，要求 Node `>=24.9.0`；真实安装锚点已核，个人绝对路径不写入公开记录。版本、源码和安装字节分别记录，不能相互替代。

| 证据 | 实测值 |
| --- | --- |
| 官方源码候选提交 | `ddac96760b6edf8fa0fe17cbdcf0b512f4c12b2c` |
| 候选 manifest 文件 SHA-256 | `7467026981c612f9e5d675a63174d39dcad1fcb7ff98019b3caac6500277b695` |
| 实际安装包文件树 | 541 个文件；摘要 `704b7ff5bea961b2bc5ca4efbea3e38fbd147b12351bd53cfbca842fcfab85bb` |
| `dsh-session` 入口 SHA-256 | `d9911b5e1585bcb142d03ce46eb2990b3fc7c254de5a76d3ffb124bd2469216c` |
| `dsh-session-format-v3-to-v4` 入口 SHA-256 | `da0b0c2e1460316e659f48f4222730962046b3634d1fb634683bb7243a7bba80` |
| `dsh-session-persistence-jsonl` 入口 SHA-256 | `69efef5f84dddf947032bc1425067878fa610416c8885acde2ded9b01230c9b7` |
| `dsh-token-meter` 入口 SHA-256 | `0f27f128e12aaecdf360de1f2c974d5d759bc1002c5a3de560322669d200cb9a` |

验收驱动通过 `scripts/dsh-tree-digest.mjs` 计算安装包文件树摘要。每层按 `localeCompare(..., "en")` 对名称排序，递归遍历，拒绝包内链接，以 `[根相对路径（使用 /）, 文件 SHA-256]` 列表的 JSON 字节计算 SHA-256。所列模块入口另取解析后文件的 SHA-256。表中的摘要只覆盖核心包目录。用同一源码提交重建 npm 安装字节仍待验证。

## 最终嵌入 loader 的 binary

本轮仅使用 worktree 的 `target` 作为 `CARGO_TARGET_DIR`，从修改后的源码新建 `target/debug/examples/dsh_snapshot.exe`，没有复用已安装 svault 或复制其他构建缓存。`src/dsh_snapshot/native.rs` 的 `include_str!` 嵌入共享 loader、admission 和 limits；该 Rust 文件本身未改。

构建命令为 `cargo build --example dsh_snapshot --features store,dsh-experimental`，自身 rc=0。binary 为 7,016,960 字节，SHA-256 为 `b504d9c87cb927b5685f2f5b5059e80390217ad6e4e3cd294907c63b3e21b536`；首轮验证结束时再次核对，字节未变。

| 嵌入来源 | SHA-256 |
| --- | --- |
| `scripts/dsh-installed.mjs` | `46866892c52379f1423cad2ddb80f247995c71c60bb1e8b92998be93227cc6a0` |
| `scripts/dsh-native-admission.mjs` | `c301f612b7223266eacf92c534b8bdf9d7ff21bf36b6b82dc0ef39d116946c01` |
| `scripts/dsh-snapshot-limits.json` | `fe4921c393f0ab2b7f719ba884572b7e2e28c4b315d11273744ce66a96570e6e` |
| `src/dsh_snapshot/native.rs` | `5035d76c87c41411a655744778a57ef23c785be9aec3fbadde0edd8ac1d74ca1` |

## 合成兼容与持久化

复用既有 codec、Rust 捕获/归一化、提交规划和 TotalStore 路径，没有增加另一套来源解析器。所有合成检查均显式传入候选 package.json 与本轮新建 binary，所有成功报告均返回实际 `0.2.2-rc.2`。下表为适配首轮结果；审查后的完整复跑另列于后文。

| 命令入口 / 模式 | 自身 rc | 本轮结果 |
| --- | --- | --- |
| `verify-dsh-v4.mjs` | 0 | 20 项检查、13 个 usage 向量 |
| `verify-dsh-native-admission.mjs` | 0 | 19 项错误响应/预算/收尾检查；超时后本次父子 PID 均 absent |
| `verify-dsh-rust-snapshot.mjs`，物理模式 | 0 | 140 份快照，含截断、校验和、字节/帧位置 |
| 同入口，原生模式 | 0 | 140 份快照；语义 admission、生命周期绑定和位置对拍 |
| `verify-dsh-rust-source-capture.mjs` | 0 | 35 项来源选代、同句柄、旧前缀、改写、并发与保守提交门检查 |
| `verify-dsh-rust-normalize-store.mjs` | 0 | 25 项归一化、游标/状态、重放幂等、usage 与合成 TotalStore 持久化检查 |
| `node --test scripts/dsh-installed.test.mjs` | 0 | 3 项：旧版接受范围/默认值、目录链接解析、沙箱拒绝链接与独占新目录 |
| 全部 `scripts/*.mjs` 的 `node --check` | 0 | 脚本语法通过 |

旧版接受范围验证使用合成 manifest；本轮没有重新验证旧 SDK 的完整运行时矩阵。原生 admission 的故障 SDK 只验证错误处理，真实 rc.2 成功由原生快照与来源捕获矩阵证明。

Node 同步 zstd 原语仍实测为串联帧只返回第一帧，且撕裂校验和尾部可能返回完整 payload；既有断言保留这些结果。物理完整性由 Rust 核验与 Python 独立审计证明，没有据 Node 解压成功宽松放行。

normalize-store 原有系统临时目录与 finally 递归删除已移除，接到现有 `io-harness.mjs` 的受保护目录工具：只在项目 `target` 下创建独占新目录，拒绝链接、不接受复用路径，不自动递归清理。每次 CLI 的 stdout、stderr、rc/signal/error 以及检查状态落盘；成功、失败和命令超时走状态保存分支。本轮成功运行留下 `target/dsh-norm-store-NUQPrb/`，含合成数据库与状态文件。命令超时异常分支本身未单独注入实跑；原生子进程超时及树收尾已由上述故障矩阵验证。

## 源仓门与运行记录

首轮日志目录为 `target/dsh-rc2-qualification-oFB6NV/`，`status.json` 保存各命令自身 rc、时间、参数和 binary 摘要，每条命令有独立 `.stdout.log` / `.stderr.log`。脚本回归日志在 `target/dsh-rc2-qualification-w0N0t0/`。这些目录是本机忽略的证据目录，包含本机参数，不能直接作为公开附件。

| 源仓命令 | 自身 rc |
| --- | --- |
| `cargo fmt --all` | 0 |
| `cargo test --lib --features store,dsh-experimental` | 0；499 passed / 0 failed / 0 ignored |
| `cargo check --bins` | 0 |
| `cargo check --bins --features store` | 0 |
| `cargo clippy --all-targets --all-features -- -D warnings` | 0 |
| `uv run python scripts/check-public-safe.py` | 0 |
| `uv run python scripts/check-agents-budget.py` | 0 |

可复跑入口：

```sh
node scripts/verify-dsh-rc2-qualification.mjs --dsh-package <absolute-package-json> --source-repo <absolute-runtime-source-repo> --candidate-file <absolute-candidate-json>
```

该入口串行执行大构建并逐命令记录真实 rc；`--only` 只运行指定名称的子集，子集通过不能当全套交付通过。所有目录保留，未自动清理。

## 审查修复与完整复跑

2026-11-13 审查后修复六项问题：步骤超时时收尾整个子进程树；最终复核包目录外的依赖入口；记录并绑定跳过构建时实际使用的 binary；预检和最终摘要失败均保存失败终态；pnpm 链接回归实际验证依赖解析；normalize-store 将执行与留证封装在局部函数中，消除可变全局空回调。

修复后的完整记录为 `target/dsh-rc2-qualification-2KyPfu/status.json`：`full_qualification=true`，16 个步骤各自 rc=0，binary、嵌入源码、安装包与依赖入口的结束复核均匹配。该轮包括上述来源、游标、usage 矩阵、499 项库测试、两种 bins 编译、全特性 Clippy 和两道仓库闸；binary 摘要与前表一致。官方源码提交与候选 manifest 摘要来自首轮 `oFB6NV` 的可选预检，最终 `2KyPfu` 未重新传入这两项预检参数；结束绑定证明实际安装与执行字节一致，不能声称最终轮重新验证了源码提交与安装包的对应关系。

安装与验收驱动回归由三项增至七项，新增非零退出/启动失败、超时后的父子进程退出、预检失败留证、包外依赖变更或消失时拒绝通过。跳过构建的 Rust 子集另行复核，明确记录 `built_by_this_run=false`，并核 binary 与依赖入口绑定；子集通过仍不替代完整验收。Windows 进程树超时路径通过，Unix 进程组路径通过 WSL 只读加载实际函数单独核验；这不等于 Linux 完整来源验收通过。normalize-store 自身的超时留证分支仍未单独注入。

## 2026-11-16 命令成功判据复核

本次复核发现 normalize-store 的局部执行器只对启动错误或超时抛错，部分后续业务检查仅看 JSON；有效 stdout 配合普通非零退出，仍可能被记为检查通过。对原保留输出的内存替身复现中，将第 4–11 次调用的退出码改为 7、保持 stdout 不变，旧判据仍通过 25 项；第 1 次调用改为 7 的对照则失败，证明退出检查分散且不完整。旧两轮保留记录各 20 次调用实际均为 rc=0，因此这项缺陷不推翻它们已有的成功结果。

修复把 JSON 命令执行与留证合并到实际共用的 `runLoggedJsonCommand`：先保存 stdout、stderr 与调用记录，再拒绝启动错误、非零 rc 或 signal，最后解析 JSON。normalize-store 所有调用均走这个出口；删除重复 binary 参数与状态赋值，业务检查保留。驱动回归增至十项，自身 rc=0，新增“有效 JSON + rc=7 必须失败”、rc=0 成功对照、超时保留部分输出及父子进程退出三项。

修复后 normalize-store 自身 rc=0、25 项通过，保留于 `target/dsh-norm-store-PzN4DY/`，20 次调用实际均为 rc=0。本次显式复用此前保留的 rc.2 安装与 snapshot binary，核的是修改后执行器和既有合成矩阵，未重建或交付新的 snapshot binary。共享执行函数的真实超时分支已注入并核对落盘记录与后代 PID 消失；整个 normalize-store 脚本的 `timed_out` 终态仍未另做进程级故障注入，不能把前者记为后者完成。

同日后续 diff 审查补修完整 JSON 判据：执行器解析整个 stdout，拒绝首行有效但尾随错误文本、第二份结果或空输出，并接受格式化多行 JSON；原始输出与退出记录仍先落盘。Node 回归现为十一项，自身 rc=0。normalize-store 用同一份保留 binary 与 rc.2 安装复跑，`target/dsh-norm-store-OnWfM3/` 的二十五项通过，自身 rc=0；未修改消费方或操作真库。

## 生产 gate 与未验边界

该次实验完成候选来源接线和合成兼容，不授予宿主生产候选晋升。实验未执行真实 Host 的 pending/晚到输入或 dispose 生命周期验证，不能证明 Runtime 收尾正确；这类准入与解除条件由宿主独立验收。该次实验没有重试完整 bundle/UI，也未修改 Runtime 内核、消费者指针或部署状态。

物理/来源证据继续断言 `production_advance_permit: false`，没有放宽捕获、语义或提交门。合成持久化通过不等于真实宿主来源的授权、原子快照或生产准入通过。

Linux 完整验收矩阵、远端、真实 Host/UI、真实模型与真库兼容均未验；WSL 仅单独核验新增的 Unix 进程组超时路径，未做跨系统写入。旧 SDK 的完整运行时矩阵仍未复跑。源码后续已推送，但上述实验没有执行发布或安装；不要将后续交付状态回填成当时已经验证。

## 2026-12-03 本地证据归档

归档 `target/rc2-qualification-archive-a1435f5/` 包含旧工作树的 `Cargo.lock`、普通文件和逐项 SHA-256 清单，最终 `status.json` 与上文固定的 snapshot binary 均在。夹具的 12 个 NTFS junction 指向工作树外，清单只记录链接。当前登记的工作树和本地分支中已无旧 rc.2 工作树及其分支。原提交 `a1435f5` 仍可从 `main` 到达。归档不构成可独立复跑的外部依赖闭包。清单含本机链接目标，仅留在本机。

## 离线材料预检

`check-dsh-offline-closure.mjs` 从可信开发工作树运行，使用宿主可信的 Node、Git、uv 和已具备 `tomllib` 的 Python。传入完整 SessionVault 提交、目标平台、本地材料目录、目录外的期望 JSON 和 `--manifest-sha256`。调用者须通过独立可信渠道事先得到这个摘要；不能现场对收到的 JSON 取哈希并把所得值当信任依据。预检先对实际读到的清单字节核摘要，再读取清单内容。运行期间保持输入稳定；Windows 下绝对路径须带本地盘符，输入路径及受检树不接受符号链接和 junction。静态工具校验仅接受 `x86_64-unknown-linux-gnu`，宿主无需运行该目标二进制。

| 材料目录中的位置 | 检查内容 |
| --- | --- |
| `candidate.json` | 原候选 manifest 文件的字节摘要 |
| `source/` | `Cargo.lock` 的字节摘要和全部已跟踪文件的 Git blob；提交须已存在于本地可信 Git 对象库。可用 `git -c core.autocrlf=false -c core.eol=lf archive` 为本候选生成源树归档，解包后保留 blob 字节。 |
| `toolchain/` | `receipt.json` 和工具制品。回执含 `target`，以及 `tools` 中每个工具的 `version` 及以 `/` 分隔的相对 `path`。实际文件须匹配独立清单中该工具角色的 SHA-256；不同角色不得复用同一摘要。命令制品须是目标 ELF 可执行文件；`zstandard` 须是带 x86-64 `manylinux` 标签且含目标原生 `.so` 的 wheel，同一 `.dist-info/` 下须有 `WHEEL`、`METADATA` 和非空 `RECORD`。 |
| `cargo/` | **仅原始归档**。每个 crates.io 锁项对应根下的 `<name>-<version>.crate`，原始归档的 SHA-256 必须等于 `Cargo.lock` 的校验值。覆盖锁中所有 registry 记录（含其他平台条件项），缺件和额外文件均拒绝。仅支持当前单包仓和 crates.io 来源；遇到 workspace、Git 及其他源会阻塞。此目录不是 Cargo 可直接消费的 registry/vendor。 |
| `sdk/<version>/` | 每版独立安装树。入口为 `node_modules/@deepseek-ai/dsh/package.json`；用验证宿主的 Node `require.resolve` 核对 `dsh-session`、`dsh-session-format-v3-to-v4`、`dsh-session-persistence-jsonl`、`dsh-token-meter`、`dsh-llm`（含 `assistant-stream` 子路径）及 `cordis`。从实际解析到的 meter 入口目录另查 `types/turn-usage.js` 和 `types/usage-projection.js`，不是从包根推算。结果都须是各自包内的 JavaScript 普通文件，不加载或执行。 |

期望 JSON 的 `schemaVersion` 为 `3`，`commit` 与 `target` 须与命令行相同。四个必填摘要为 `lockSha256`、`candidateManifestSha256`、`toolchainSha256`、`cargoSha256`。`tools` 按角色提供 `{version, sha256}`，必须包含 `git`、`cc`、`rustc`、`cargo`、`rustfmt`、`clippy`、`node`、`uv`、`python` 和 `zstandard`。每条工具身份须来自独立可信材料；不能根据待核目录里的文件或回执补写缺失记录。`sdk` 按 `0.2.1-rc.5`、`0.2.2-rc.1`、`0.2.2-rc.2` 分别提供 `packageSha256`（核心包目录）和 `installationSha256`（整个版本目录）。摘要均为 64 位小写十六进制。文件取原字节，目录记录根相对路径及文件摘要。每层沿用 `en` 排序，排序相等的不同名称按原始 UTF-8 字节排序，避免结果依赖文件系统枚举顺序。Git 树与归档文件名都要求 UTF-8 原字节可往返，拒绝会被解码成替换字符的非法字节。

重算树摘要时使用同一 Node 版本、ICU 和 locale 数据。`localeCompare(..., "en")` 的主排序取决于该运行时，按原始 UTF-8 字节排序只处理主排序并列。单独运行归档门时由调用者固定宿主运行时，资格驱动也核对宿主 Node 可执行文件的摘要。静态 SDK 检查只用宿主 Node 的 `require.resolve` 定位直接入口。目标 Node 的 `import` 条件、传递依赖和加载结果须另行运行验证。

wheel 检查要求 `RECORD` 为普通条目且非空。在 ZIP 的解压预算内分块读到结束，核对读取字节数及 ZIP CRC。合成对照使用完整的 `RECORD` 和只改动末段内容、保留原 CRC 的归档。逐条 CSV 内容和成员哈希留给安装验证。规范来源（2026-12-07 查证）见 [PyPA Wheel binary distribution format](https://packaging.python.org/en/latest/specifications/binary-distribution-format/)。

```sh
node scripts/check-dsh-offline-closure.mjs --root "<absolute-bundle>" --manifest "<absolute-expected-json>" --manifest-sha256 "<independently-pinned-sha256>" --commit 6247494ddb771f11ff89b81355a2806457e9980d --target x86_64-unknown-linux-gnu
node --test scripts/dsh-offline-closure.test.mjs scripts/dsh-offline-cargo-layout.test.mjs scripts/dsh-installed.test.mjs
```

缺件、不能确认材料或比对不符时返回 `status: blocked` 和首个失败阶段，退出码为 `1`。静态检查成功时返回 `status: archive_only`、`cargo.verifiedArchives` 和 `cargo.offlineBuildReady: false`，退出码为 `0`。两种结果均返回 `matrix: not_run`。工具身份来自钉定清单，不从二进制自报版本推断；目标机 ABI、Rust 动态库和 sysroot、Cargo 离线构建和 SDK 传递依赖仍待独立验证。

[Cargo 本地布局预检](dsh-cargo-offline-layout.md)用相同的锁与 `.crate` 验证本地索引能否解析，返回 `layout_verified`。[资格驱动的离线预检](dsh-cargo-offline-layout.md#资格驱动的离线预检)再把两项检查绑定到同一份期望清单及实际材料，保留各自的原生退出证据。历史 `6247494` 源码和锁的缺归档核验仅在专属回归用例内按需归档，浅克隆下明确跳过该项，正式门仍要求候选提交对象存在于本地 Git 对象库；正常夹具另支持隔离根与显式本机 Cargo/Rust 工具路径，测试只用合成依赖和独占 Cargo 缓存。

旧归档缺候选 manifest 原件、三套完整 SDK 安装树、旧 SDK 的独立期望摘要，以及离线工具链和依赖材料。表中的 rc.2 核心包摘要只覆盖原实验安装的部分字节，不能填作完整安装树摘要。历史复验使用 `a1435f5` 与对应旧锁；新候选复验使用 `6247494` 或另行固定的候选提交及其锁。Linux 完整矩阵与两套旧 SDK 的当前候选完整矩阵仍待运行。
