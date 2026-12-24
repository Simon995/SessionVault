# 总库只读元数据查询

2026-11-10，在本仓合成库验证；源码依据为 [`store.rs`](../src/store.rs) 和 [`svault.rs`](../src/bin/svault.rs)。本记录不包含真库测量，也不将消费方观测到的整条命令延迟归因于单条 SQL。

## 根因与修复

`stores` 只输出每份库的事件数与最大 offset，却调用了完整 `TotalStore::status()`。该接口还求 `MAX(ingested_at)` 和数据钥匙数量；将事件数量、offset 与入库时间放在同一聚合中，会逐行访问 `raw_events`。事件正文虽然不解密，仍与元数据同在较宽的数据表记录中。

单库 `pull` 的摘要也调用完整 `status()`，实际只使用最大 offset。两个调用点都承担了不需要的统计工作。

现在按所需信息选择接口：

| 调用方 | 查询接口 | 契约 |
| --- | --- | --- |
| `stores` | `TotalStore::event_summary()` | `StoreEventSummary { count, max_offset }`，两个标量子查询在同一条 SQL 的快照中执行 |
| 单库 `pull` 摘要 | `TotalStore::max_offset()` | 只查当前事件表的最大 offset，空表为 0 |
| 完整状态消费者 | `TotalStore::status()` | 保留原字段与统计含义 |

轻量摘要允许 SQLite 的 `Count` opcode 使用既有窄索引，并用主键末端求最大 offset。计数仍需访问索引页，不宣称常数时间。没有新增表列或计数缓存，也没有把 `sqlite_sequence` 的历史水位当成当前事件水位；擦除全部事件后，摘要水位仍为 0。

`count` 包括所有保留投影中的事件，与原 `status().count` 相同。`stores` 的 NDJSON 字段、不可用库报告及排序保持原契约。读取入口仍使用 `open_read_only`，不建库、不迁移。

## 可复现证据

运行：

```sh
uv run python scripts/verify-store-metadata.py
cargo test --lib --features store event_summary
cargo test --features store,acceptance-fixtures --test cli_union_it --test cli_read_only_it
```

探针从生产 Rust 常量读取 DDL 和新查询，仅创建独立合成 SQLite 库；正文为占位字符串，不冒充加密总库端到端测试。输出保留各轮原始耗时、查询计划、opcode、结果与 SQLite 版本，位于 `${CARGO_TARGET_DIR:-target}/store-metadata-*/report.json`。

2026-11-10 Windows 实跑：SQLite 3.50.4，4,096 行，每行占位正文 16,384 字节，库文件 69,505,024 字节，每条查询连续执行三次。

| 查询 | 结果 | 查询计划 / opcode | 三次耗时中位数 |
| --- | --- | --- | --- |
| 原完整事件聚合 | count=4096，max_offset=4096，last_ingested_at=4095 | `SCAN raw_events`，逐行聚合 | 4.116 ms |
| 轻量摘要 | count=4096，max_offset=4096 | 覆盖索引的 `Count` + 主键末端查询 | 0.064 ms |
| 单独最大 offset | max_offset=4096 | 主键末端查询 | 0.069 ms |

这是同一合成连接上的连续 SQL 样本，包含缓存与执行顺序影响；它不预测生产冷读延迟、解锁耗时、副本数量或整条 CLI 的耗时。

库回归另直接使用 bundled SQLite 的 `StatementStatus` 比较：旧查询 `FullscanStep > 0`，新摘要 `FullscanStep == 0` 且 `VmStep` 更少；不使用不稳定的耗时阈值。语义回归覆盖空库、Rollback 后保留两代、墓碑物理删除后的计数与水位。CLI 集成回归核对输出字段与计数，并验证旧库只读查询前后未迁移。

上述 2026-11-10 测量阶段未替换已安装 CLI、未访问真库。该修复随后已随 `v2026.11.11.1`（`b9339c3`）正式发布，本机独立 CLI 已升级；是否满足消费方生产时限仍由其按实际库与调用链复测，不能用本表的 SQL 时间替代。当前发布与任务状态只维护在 [backlog.md](backlog.md)。

## 规范项目与事件时间窗

`session-range` 是 `store` 功能下的独立、单库只读入口。必须显式提供已有库、一个或多个 `--project <代号>=<canonical_id>`、`--start-ms` 和 `--end-ms`。起点含、终点不含，单位是 UTC 毫秒。活跃日按 UTC 划分；可用 `--day-offset-minutes` 指定固定偏移，例如 `480`，不应用夏令时。

成功在 stdout 输出一行 `kind: session_range`，`report.schema_version` 为 `2`；不接受 `--limit`、不分页，成功报告 `truncated: false`。项目按输入顺序输出，只回显调用方给的代号，来源按已知来源类型分组，存储中未知类型统一为 `unknown`。不输出规范 ID、路径、会话标识、具体时间或正文。失败以非零退出码和脱敏 stderr 回执报告，不受诊断日志过滤影响，也不输出部分统计。代号应由调用方选为非识别性标记。

- **范围**：只从已登记的根解析规范身份，复用 `registry_key` 的逻辑别名规则。没有登记身份为 `unresolved`；身份冲突、无法归并的挂载拼写，或不早于最近身份的否定／不确定探测，均使相关项目成为 `ambiguous`，不输出其数量。确认 checkout 已搬走或消失不等于否定旧身份。无法换算的挂载拼写也可能对应本库里一个盘符根或删除记录，所以不猜盘符，相关盘符项目同样搁置。事件行只能用当前投影且未被墓碑排除的可见行作为挂载证据。注册表、身份探测和项目根墓碑仍是独立证据。`resolved` 下 `sources: {}` 才是成功限定范围但没有活动或未知候选。
- **会话**：按总库的 `(来源类型, 位置, 路径, 原生会话标识)` 分组，再按文件分为 `session` 和 `subagent`（路径含 `<父会话>/subagents/`）。`subagent` 按文件计数，不等于主会话数；其他来源的子会话在元数据里无从识别，归入 `session`。配置快照（`config_snapshot`，如项目记忆和指令文件）不是会话，不参与任何计数。候选必须有目标根的窗口内事件，或目标根的时间缺失事件；先用当前可见投影和墓碑筛选，再看候选会话的**全部可见事件**。已擦除行不进入分母，也不以删除计数暴露其存在。
- **归属证据**：每行按 `project_root` 分四种。命中目标项目；命中已登记且身份确定的其他项目；有路径但没有确定身份（未登记、身份冲突或挂载未知）；完全没有路径。最后一种只是缺证据，不当作另一个项目，也不计入 `window_events`，会话另计 `missing_project_sessions`。Claude 的 `api-request-blob` 行有正文和会话标识，却没有 `cwd` 和时间，入库后就是这一种。
- **计数**：`active_sessions` 是有目标项目窗口内事件的合格会话，`window_events` 只计其中归属目标项目的窗口内事件，`active_days` 是这些事件覆盖的不同日期数量。`fully_contained_sessions` 要求有归属的事件时间都已知，且所有已知时间都在窗口内；它不对没有路径又没有时间的行作保证。另有已知窗口外事件的计入 `cross_boundary_sessions`。`unknown_time_sessions` 和 `missing_project_sessions` 都是活跃会话的附加标记，可与前两项重叠。
- **仅时间未知**：窗口内没有目标项目事件、只因时间缺失而成为候选的，全部放进 `untimed_only`，合格数与排除原因都和窗口内的分开。它们不能证明窗口内有活动。
- **排除**：`excluded` 按 `unknown_source`、`mixed_project`、`unresolved_project`、`binding`、`unknown_binding` 的顺序只记一个原因。`mixed_project` 要求确有另一个已登记项目，`unresolved_project` 是有路径但说不清属于谁，两者都不计入合格会话。跨项目排除数不可相加；同一会话可能在多个请求项目都有锚点。
- **准入**：临时会话或明确禁止读取的会话（含已知祖先）记 `binding`；无冲突、已确认的直接排除不会被未知的祖先证据覆盖。读权限或父链冲突、未决绑定，以及未直接排除但存在可能覆盖父会话的限制且无法确认父链时，记 `unknown_binding`。Claude 子会话文件里记的是父会话标识，因此按父会话及其祖先的规则判断，不视为自指。这些会话都不进入合格计数；旧授权不能覆盖当前限制。该判据只用于此查询，不改摄取行为。
- **失败**：未知墓碑作用域、请求范围内不符合整数或 NULL 约定的时间、无法读取的绑定文件均拒绝整份报告。结束 SQLite 快照后，复核库内和外部绑定，并用同一连接的 `data_version` 拒绝可观察到的并发提交（含撤权、擦除）。这是结束校验时点的快照，不锁定其后提交，也不能证明两个读点之间被改回的外部文件从未变化。
- **读路径**：查询与身份注册、当前头及库内墓碑使用同一 SQLite 只读事务，不建库、不迁移，无 schema 或依赖变更。沿用本地密钥来源；已有数据钥匙用现有封装验证首把钥匙，不读取 `event_json` 或解密事件。独立副本可能滞后；首版不合读副本，也不替代既有 `sessions-recent` 的全项目最近活动列表。

`schema_version: 1` 只存在于 `0f9c488`。它把缺路径的行当成其他项目、把 Claude 子会话误判为自指、把配置快照算成会话，活跃数会严重偏低，不能用于估计活动量。版本 2 的字段布局不同，消费方应先核对版本号。

合成端到端回归可用 `cargo test --locked --features store --test cli_session_range_it`，其中包含经 `scan-all` 入库的 Claude 与 Codex 日志形状，不使用真实来源或总库。

## 历史项目根枚举

`TotalStore::distinct_project_roots()` 枚举所有保留事件里的非空文本根候选，不只看当前投影。读事务先经保留名 `main.sqlite_schema` 钉住读快照（以 `PinnedReadSnapshot` 类型保证选路与枚举看到同一份 schema），再用纯安全的 `PRAGMA main.table_info('raw_events')` 确认 `project_root` 为 `TEXT` 亲和列，并用 `EXPLAIN QUERY PLAN` 核实锚点与递归子查询均按 `USING COVERING INDEX idx_raw_events_project (project_root>? AND project_root<?)` 做范围下探（零 `unsafe`，不依赖 `sqlite_stat1`）。

非 `TEXT` 亲和列，或计划未确认两次覆盖索引范围查找（如索引缺失、同名索引不能按 `project_root` 做范围查找、排序规则不匹配），回退到单次 `SELECT DISTINCT ... WHERE project_root > '' AND project_root < X''`。快路径首行前报基础 `SQLITE_ERROR` 时回退，若已取得缓存语句则丢弃该项；忙锁不回退、不重试。SQLite 产出首行后，即使该行不可解码，中途步进出错也只保留已解码的根，不重跑。

用 `cargo test --lib --features store project_root -- --nocapture` 复现。2026-12-01 隔离合成库对照如下：执行实际库方法，与对齐范围条件的 `DISTINCT` 逐项比较排序后的根。数字为顶层缓存枚举语句的 SQLite VM 步数（不含事务起止与选路语句），**不是耗时**，也不能外推消费方整轮刷新收益；全唯一分布下按根定位会多做索引下探，取舍上优先保证无统计信息的高重复历史库跳重收益与实现简单性。

| 合成数据 | 统计信息 | 范围 `DISTINCT` | 递归跳重（CTE） |
| --- | --- | ---: | ---: |
| 8,192 行，6 个非空候选根 | 无 | 24,597 | 261 |
| 同一数据 | `ANALYZE` 后 | 56 | 261 |
| 256 个唯一根，尾段一个根重复 100,000 次 | 无 | 401,547 | 9,799 |
| 2,048 行，根各不相同 | 无 | 12,297 | 77,857 |

回归覆盖冷、热语句缓存下缺索引及部分/复合/表达式/异排序规则索引回退、小写 `COLLATE binary`、`NOCASE` 列与倒序大小写变体、`NUMERIC` 亲和列（含真实 `TEXT '123'` 与 `INTEGER 456`）、WAL 下跨连接单步切换与恢复索引（经公开 `distinct_project_roots()` 入口）、冷热忙锁不重试、畸形 UTF-8 / 含 `NUL` 的合法 UTF-8 / 多类 `BLOB`，以及首行有效或不可解码后中途步进出错。未接触真实库或替换安装版本。
