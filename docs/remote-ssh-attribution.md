# Claude Remote SSH 转录的项目归属

本文记录 `.claude/projects/ssh-<uuid>/...` 布局的摄取契约及消费方验收判据。源码交付、独立 CLI 版本和当前验收状态见 [待做清单](backlog.md)。

## 来源位置与工作区位置

`SourceLocation` 表示转录文件的物理存放位置，保持 `Local` / `Wsl(distro)` 两个变体。不能因为文件存在本机，就把其远端 cwd 当作本机或默认 WSL 发行版的路径。

Claude 来源的完整 `source_path` 中出现 `.claude/projects/ssh-<uuid>/...` 目录段时，用该 UUID 识别 SSH endpoint；接受正斜杠、反斜杠及会话下的 `subagents` 子目录。UUID 使用标准连字符格式并收敛为小写。普通 `ssh-*` 项目目录、其他来源类型以及位于其他位置的同名目录不会触发该规则。

有 cwd 的事件使用以下归属：

| 字段 | 值 |
| --- | --- |
| `cwd` | 原始远端路径，保留证据 |
| `project_root` | `ssh:<endpoint>:<cwd>`；Linux 绝对路径形如 `ssh:<endpoint>:/abs` |
| `project_root_source` | `unattributed` |
| `workspace_location` | `ssh:<endpoint>` |
| `source_location` | 转录文件原来的 local / WSL 位置 |

SSH namespace 优先于宿主、默认发行版、盘符挂载规则与本地根注册表。因此远端 `/mnt/c/...` 也不会被换算成本机盘符。相同远端 cwd 在不同 endpoint 下是不同路径；endpoint 不是 git 身份，不能用远端目录名或同名本地仓库推导 git 身份。缺少 cwd 的事件仍按现有规则保留未知，不编造远端项目根。

## 探测边界

- `pathnorm::reach_of` 返回 `RootReach::Remote { namespace }`，不进入本机或 WSL 分支。
- `discovery::probe_path` 返回 `Probe::Remote { namespace }`；批量发现单独增加 `DiscoveryReport.remote`，不计入 `without_root` 或 `failed`。
- 消费方应将 Remote 作为已知缺少访问桥的状态，不能按 WSL 瞬时故障定时发 warning 并重试，也不能解释成探过后没有项目根。
- `identity::repo_id_for_root` 对已知远端返回缺少身份访问桥的错误。注册根身份扫描根据 `reach_of` 在进入探测前分流，计入 `IdentitySweep.skipped_remote`，不访问文件或记录探测判决。真实探测失败仍计入 `unresolved`，下一轮重试。
- `roots` 对 SSH 命名空间输出 `host_path: null`。格式错误的 `ssh:` 输入在 `reach_of` 返回 `Unknown`，不会降级成本机路径。当前不提供 SSH 文件访问、远端 git 探测或自动合并 endpoint 的能力。

## 存量数据

`PARSER_REVISION` 提升到 6。扫描与 `TotalStore::recompute_attribution` 从同一来源类型、源路径与原始 cwd 得到 namespace，并走同一归属逻辑。

已记录旧 revision、源文件仍可读且调度器正确传入 `PARSER_STALE` 的来源，全文读取后以新投影替换旧投影；不能仅把读取游标归零再按 `Append` 去重。仅调用库的扫描 API 不会替宿主补齐这一调度职责。未记录旧 revision、源文件消失或本轮预算未覆盖时，不声称 revision bump 已完成修复。

源已消失、但事件仍保留原始 cwd 与 source_path 时，可以预览再执行 `recompute_attribution`；它只重算归属，不把旧事件标成完成了 revision 6 的全部提取。无 cwd 的旧归属按既有保护规则保留。旧的错误根注册记录与历史身份不在本次解析修复中自动删除，消费方需要核实其他本地来源是否仍引用它们，再单独订正其索引。

本次不改 schema，不操作真实总库、索引或凭据，不执行消费方升级或存量订正。

## 四类消费影响

| 消费形状 | 影响 |
| --- | --- |
| CLI | `project_root` 可出现 SSH namespace，`workspace_location` 增加 `ssh:<endpoint>` 值。显式登记的 SSH 根在 `roots` 的 `host_path` 为 `null` |
| Rust 构造与穷举 match | `RootReach`、`discovery::Probe` 增加 `Remote`。`DiscoveryReport` 增加 `remote`，`IdentitySweep` 增加 `skipped_remote`。穷举及字面量构造需适配 |
| Rust 逐字段读取 | 发现与身份扫描各有独立的远端计数。读取汇总时纳入新字段，处理 workspace 值时纳入 `ssh:<endpoint>` |
| discover / SourceMode 过滤 | 来源描述符、物理 SourceLocation 和 `SourceMode::AppendLog` 不变；远端隔离不等于来源不再被发现 |

消费方自行更新子模块、重新构建或冻结发行物。源码交付、消费方编译通过、存量投影修正与正式运行验收分别确认。

## 消费方固定副本验收

1. **核对构建与输入。** 确认实际运行构建、编入的 SessionVault 版本，以及构建包含空来源索引和非空来源空追加同步账本的两项稳态修复。从固定检查点复制总库与索引，另冻转录和绑定。按发现清单核对每个来源的普通件和压缩件回执，拒绝遗漏及重复；保留来源身份与各自的存在、确认缺席、未知。仅普通件确认缺席时才可选压缩件；已登记存在的工件丢失即阻塞。核对隔离环境与基线的挂载映射、实际构造的初始有效根注册表和每轮采用的项目根探测判决。稳态复跑须使用相同的有效归属输入；无法固定或核实时，预检保持阻塞。
2. **完整覆盖并双层确认。** 仅对隔离副本走宿主正常刷新，核活动 SSH、缺源 SSH 归档与同名本机/WSL 对照：有证据的旧错根应修正，对照不应串入 SSH，归档会话、用量和来源代次应保留。对每个纳入同步的来源，核实索引确认和总库确认均对应当前同步目标（`desired`）；缺源归档以双库保留证据对账，不要求重新读到来源。读失败、预算未覆盖、水位不明或无法解释的对照变化都不算通过。无 cwd 的事件可保留未知，不计为归属成功，也不猜根。
3. **对拍两轮持久化状态。** 收敛后以同一输入连续走两轮完整正常刷新，逐轮与稳态起点比较：索引文件行（含 `last_indexed_at`）、完整同步账本行（含更新时间）、总库水位与受验投影均须不变。仅 `changed_files=0` 或总库水位不动不算幂等；定向 worker、单测和输入仍在变化的轮次也不能替代此项。副本通过不授权改写真库。

## 2026-12-03 冻结输入离线预检

只复核消费方已留存的 12-02 冻结工件与 R4 实验检查点：逐个校验冻结转录文件、原逻辑来源键及清单，核对绑定摘要、挂载事实与根探测目录；只用 SQLite 不可变只读模式查历史检查点，核复制回执的查询摘要，并单独记录原始根注册表摘要。确认缺席沿用原回执，探测失败仍为失败，本轮未回头探原路径。没有开启新刷新或打开真库。

已核历史 Release 的构建、二进制摘要与保留日志相符，收敛后两轮受检表稳定。该构件以 QuotaBar `6b55cf5` 加当时的稳态修复及冻结适配、SessionVault `934c40a` 构建。它以冻结目录保留 WSL 发行版和逻辑路径，用归档的探测答案完成归属，不覆盖实时发现、真实 WSL 读盘或项目身份刷新。原始登记行的摘要不等于实际构造的有效根注册表摘要。复核消费方历史驱动发现：负缓存 TTL 仍按墙钟筛选候选，且没有逐轮留存实际采用的根和探测判决；同一答案目录和稳定的数据库行不能证明两轮有效输入相同。当前 QuotaBar 主线已含两项稳态修复，但没有核到绑定这批历史输入的完整回放候选；严格输入预检阻塞。后续先在隔离驱动固定根探测 TTL 和降级冷却使用的判定时钟，记录初始有效根和每轮实际探测选择；不要固定持久化写入时间，否则重复写入可能在对拍中失去可见性。当前候选新增普通件与压缩件的状态探测，预读和读后核对都只应使用冻结工件。缺件对照须在清单已加载后移走冻结副本、保留可用的非冻结合成哨兵；缺件必须可区分于已确认缺席，不能读到哨兵或唤起 WSL。旧适配层的隔离证明不能沿用，不补采真库或生产来源。原始材料和离线核验日志留本机，不入库。

同日已回读 QuotaBar `75005f6` 与固定依赖 `934c40a` 的实际 Cargo 隔离测试日志，核了最终构件与恢复源码摘要。读前普通件、读后压缩件缺失及退回墙钟的反证均触发失败；恢复后目标测试通过。同输入的初始有效根、TTL 输入及采用顺序摘要在合成对照中一致。该构件仅跑合成用例，完整刷新被禁用。

后续只读检查了历史 `corpus.json`、发现清单和回执，摘要一致。语料只记录选中的工件和元数据；旧采集器遇到 `FileNotFoundError` 后可试压缩件，但没有保存普通件的逐次探测结果。缺席回执只有汇总数，宿主探测目录针对项目根，两者都不提供转录文件的逐件三态。因此不能把选中压缩件倒推成普通件已确认缺席，也不能把没有记录当作「确认缺席」或「实测未知」。严格预检仍阻塞，不跑完整双库；该次核查未打开数据库或探原路径。

## 2026-12-04 合成三态清单接入候选

Windows 本地样本取自当天用 `lstat`、命名空间复查、真实 `.zst` 帧和定点错误注入生成的合成采集。隔离测试从 QuotaBar `75005f6` 与其钉住的 SessionVault `934c40a` 归档构建。Rust 驱动读取未改写的原始 JSON（SHA-256 `cbe8b45d746268d4991147c2305e4563fd4bc156ea5c571330f69ac78bb46973`），按两种形态分别载入 11 个来源的 22 条回执。候选探测返回存在 9、确认缺席 5、未知 8，实际预读计划选择普通件 3 个、压缩件 1 个，其余 7 个不形成物理戳。候选的读后核对使用压缩帧物理大小，合成读取结果给的是另一个大小。两件都存在时仍校验两件的物理大小、纳秒 mtime 和 SHA-256，只选普通件。

根探测在各自新建的合成索引和内存总库上运行。驱动在候选建立根注册表后记录有效根和挂载表摘要，在候选采用探测判决时记录顺序。两个同输入初态产生相同初始摘要，各采用同一条「无根」判决。第三轮只换预登记根，初始摘要随之改变，采用判决保持一致。挂载别名通过合成挂载表归到已登记根。既有 TTL 对照仍覆盖到期前 1 ms 与恰好到期，并校验实际持久化时间保留独立时钟。

负对照覆盖漏掉任一文件形态、漏掉整个来源、重复文件形态或来源键，以及压缩帧大小和 mtime 一致但哈希改变。在候选读取清单后移走普通件或压缩件，逻辑路径上仍留可读的合成哨兵。实际预读计划和读后重探均报 `MISSING_FROZEN_ARTIFACT`。刻意把候选改成访问哨兵、把未知普通件当作缺席时，相应测试失败。合成测试显式绑定空规则，根探测只询问夹具提供的闭包，完整刷新有入口拒绝。

在消费方仓库根运行 `uv run --offline --no-project python -I .claude/replay-paired-20261204/verify.py`。驱动读取本机保留的合成采集和前次隔离驱动，并以 `cargo test --locked --offline --lib` 运行隔离模块。Cargo 原生退出码依次为 `0`（11 项通过）、`101`（6 项按预期失败）、`0`（源码按字节恢复后 11 项通过），外层驱动退出 `0`。最终构件 SHA-256 为 `97510f1efb6f6f4333587001dc1a4ef3db094ef46e1a62b2e6c70970279f438f`。原始采集、脚本、`verification-final.log` 和构件保存在本机的私有实验目录。

复跑只触及合成槽位、新建索引与内存总库。这批输入来自 Windows 本地，权限错误为定点注入，WSL、UNC 与 SSH 的真实探测各自待验。历史冻结清单的缺失回执依然阻塞完整双库回放，未回生产补采。

## 2026-12-04 合成双库完整刷新

用 QuotaBar `75005f6` 与它钉住的 SessionVault `934c40a` 做独立 Windows 测试构建。驱动接管候选的五类宿主出口：发现、预取与物理状态、正文读取、根探测与身份扫描、位置枚举。根和身份各跑一个对照，共六个。每个对照都从同一个普通刷新入口请求冻结目录以外的可读合成路径，核对对应出口在访问前拒绝。所有对照通过后才运行双库实验。正文使用冻结字节和原逻辑来源键，保留候选原有的解析、游标、提交、归档和确认逻辑。预取和 Git 身份结果由夹具提供。

同一个来源集合包含活动 SSH、同 `cwd` 的本机 Claude、合成 WSL 上的 Codex `.zst`、随后确认缺席的 SSH 归档，以及双形态均未知的来源。准备轮先把归档样本写入双库，下一轮用缺席回执驱动归档。收敛后关闭两库，记录逻辑检查点、逐来源清单、绑定、挂载与固定判定时钟，再重开同一对库。准备轮实际采用一次「无根」判决。正式对拍的两轮都从同一负缓存输入开始，两轮初始有效根摘要一致，TTL 生效，两轮实际采用的新判决均为零。持久化时间仍使用实际时钟，两轮间隔超过一秒。

两轮均经 `refresh_index` 普通入口。三条活动来源的 `desired`、索引确认和总库确认逐条相等；缺席的 SSH 归档保留用量和总库投影，未读回冻结槽位。对比完整文件索引与同步账本（含时间列）、本地会话及用量、归档行、总库头、原始事件、投影记录及事件和投影两条水位，均与检查点一致。总库按来源键解密回读核对归属和用量，同 `cwd` 的本机与 SSH 来源分开。驱动记录每轮实际读取的来源，未读取未知来源，也未产生 WSL 启动调用。

从 SessionVault 仓库根运行 `uv run --offline --no-project python -I scripts/synthetic-ssh-replay/verify.py --consumer "<consumer-repo>"`。需要 Windows、Python 3.14、对应的本地 Git 对象和离线 Cargo 依赖。只读取消费方 Git 对象，不使用其工作区内容；每次重新解包源码，只复用编译缓存。归档、合成库和构件留在本仓 `target/synthetic-ssh-refresh` 下，源码仅用于测试构建。实验只验证合成输入下的刷新机制，真实 WSL、UNC、SSH 文件探测与 Git 身份扫描仍待验。新检查点不补历史回放缺失的原始回执，也不替代历史验收。

2026-12-05 用全新源码归档复跑：六项出口对照和一项完整刷新用例通过，两个 Cargo 原生退出码和外层驱动均为 `0`。两轮受检状态与检查点的 SHA-256 均为 `5149a2d7e7a1738b87efa20ff1a66c3c1ad96a4fabb30be387b98f13a3a40567`；实际初始有效根与挂载摘要前缀均为 `4c7a429d7012`，采用判决为零。状态摘要含实际写入时间，只要求同一次实验内一致，不要求跨次复跑的哈希相同。原始日志只留本机。

## 2026-12-05 真实 WSL 与 UNC 出口实测

以 `dc342e5` 为基线构建测试目标。不调用全宿主发现：WSL 只问指定的发行版和夹具家目录，使用实际批量列表脚本、解析器和描述符；Windows 本地与 UNC 用同一配置根发现逻辑，只传显式夹具根。生产入口仍枚举原有位置，测试的 `$HOME` 替换不编入正常构建。没有访问真实 `~/.claude`、`~/.codex` 或已有项目，也没有打开真实库。

| 路径 | 实际判据 |
| --- | --- |
| Windows 本地、WSL 桥、`\\wsl.localhost` | 各发现两条合成来源。Codex 只存 `.zst`，发现仍报逻辑 `.jsonl`；真实 `wsl.exe` 文件状态和 UNC 元数据都确认压缩件存在、普通件缺席。UNC 对目录、文件和 Git config 的成功访问未启动 WSL 桥进程。 |
| 根与身份 | WSL 规范形、UNC 传给根分派的结果都是同一 WSL Git 根；后者的根分派按契约走桥。独立用 UNC backend 直接找到 Git 根、读本地 Git config。合成内存总库对 Windows、WSL 的两个 checkout 写入相同 Git 身份，未访问配置里的远端。 |
| 实际失败与空结果 | 确认不存在的发行版使 `wsl.exe` stat 报错、根为 `Failed`、对应 UNC 为 `Unknown`。批量 WSL 发现报 `wsl:<distro>` 不可达，UNC 配置根发现报 `local` 不可达。可达命名空间中的空来源路径则不报不可达；不能把单纯缺件或删目录当作发行版/共享故障。 |

复跑：分别在 WSL 原生侧和 Windows 原生侧执行 `uv run --offline --no-project python -I scripts/prepare-host-exit-fixture.py`。前者在 `/tmp` 建新目录（需 Git、`libzstd.so.1`），后者在本仓 `target` 建新目录（需 Git、Python 3.14）。在 Windows 设置 `SVAULT_WSL_IT=1`、`SVAULT_HOST_EXIT_DISTRO=<distro>`、`SVAULT_HOST_EXIT_WSL=<linux-fixture>`、`SVAULT_HOST_EXIT_WINDOWS=<windows-fixture>`，运行：

```bash
cargo test --lib --features store discover::host_exit_test::real_wsl_unc_and_identity_exits -- --ignored --exact --nocapture --test-threads=1 > target/host-exit-native.log 2>&1
```

在 Git Bash 须设置 `MSYS2_ENV_CONV_EXCL=SVAULT_HOST_EXIT_WSL`，否则 POSIX 环境变量值会被换成 Windows 路径，夹具前置断言拒绝执行。Windows 实机用例原生退出码为 `0`（1 项通过）。

另从固定 QuotaBar `75005f6` 和它钉住的 `934c40a` 新建隔离测试构件：运行 `uv run --offline --no-project python -I scripts/synthetic-ssh-replay/verify.py --consumer "<consumer-repo>" --host-exit-log target/host-exit-native.log`。驱动读入实机发现回执，不手填不可达位置。针对 WSL 和 UNC 分别先写入活动来源，再在没有发现目标的轮次回放对应不可达键：两例都不归档、不清理，受检文件、会话、用量、账本和总库快照不变。各自的确认缺席对照使用同一逻辑来源和同样的空负载，只移除不可达判决，两例各归档一次，保留用量并关闭活动账本。这一步验证消费方处置，不声称在同一物理故障位置实测了断开和恢复。

候选三组 Cargo 原生退出码为 `0 / 0 / 0`（六项隔离负对照、一项双库回放、一项覆盖两类位置的归档回归）。日志和夹具均留本机。此轮不触发生产宿主刷新，不做真实 SSH 访问，也不验证主机性能或历史生产输入。

## 交付前复审（2026-11-26）

1. **身份扫描。** 同一进程的两个扫描轮次都把显式登记的 SSH 根计为 `skipped_remote`，探测判决保持 `not_probed`。本机给 `.git/config` 写入无效 UTF-8，首轮报 `unresolved`，恢复配置后次轮写入 git 身份。修复前两个根都计为 `unresolved`。
2. **调度与投影。** 隔离 `scan-all` 夹具以 revision 5 写入 SSH 旧投影，状态保留 EOF 游标和全文指纹。转录字节与 mtime 未变时，实际 CLI 调度全文读并执行 `reparse`，源版本保持、投影版本加一，变更流新增一条 `reparse`。SSH 事件保留原始 cwd，同一 cwd 的普通 Claude 来源保持本机归属。再扫时两份来源均追加零条，头和变更流保持。
3. **兼容与交接。** 对 QuotaBar 实际调用点的穷举模式做了隔离编译，确认新增的 `Probe::Remote` 与 `IdentitySweep.skipped_remote` 需要适配。片段补齐枚举分支和统计字段后编译通过；这项证据只覆盖编译适配。

## 本仓验证（2026-11-26）

`cargo test --lib --features store,dsh-experimental` 在 Windows 通过 511 项，在 WSL Linux 通过 496 项。Linux 的 `cargo test --features store --test cli_scan_baseline_it` 通过 6 项。CLI 用例在 Linux 构建运行，避免 Windows CLI 枚举宿主的真实 WSL 转录。

两端的默认与 `store` feature 均通过 `cargo check --bins`，`cargo clippy --all-targets --all-features -- -D warnings` 也通过。格式、公开仓及指令体量门通过。

将源码副本的 stale 判据从 `rev != current` 改为 `rev > current` 后，旧版 SSH 来源走成 `append`，新增 CLI 用例失败，同组其余五项通过。变异结束后核对了源码字节。

合成夹具还覆盖来源路径分隔符、subagent、同名本机与 WSL 根、远端 `/mnt/c`、SSH 根的宿主路径、实际 append-log 扫描和存量归属重算。这些是本仓回归，不替代消费方验收。
