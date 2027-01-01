# Rust 文件职责清单

本文档覆盖仓库当前全部 `.rs` 文件（排除 `target/`），说明每个文件的职责边界与关键入口。

## 1. Shared SDK (`crates/cordis-plugin-sdk`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `crates/cordis-plugin-sdk/src/lib.rs` | shell/expr 等外部 dylib 插件共用的 Rust ABI、docs helper 与导出宏 | `RustPluginApiV2`、`plugin_docs()`、`node_doc()`、`export_plugin_api!` |
| `crates/cordis-plugin-sdk/src/dsml.rs` | 工具调用的 DSML 方言解析/渲染；kernel 与 provider 共用，避免两边对“什么算一个调用”的判定分叉 | `parse()`、`render()`、`looks_like_dsml()` |
| `crates/cordis-plugin-sdk/src/service_threads.rs` | 插件后台线程的注册/join 契约：`ServiceThreads::spawn` 返回 `ThreadTicket`，runtime 在 unload 前 join；`allow_plugin_unload!` 显式声明可卸载 | `ServiceThreads`、`ThreadTicket`、`JoinOutcome`、`_cordis_join_service_threads`、`_cordis_allows_unload` |
| `crates/cordis-plugin-sdk/src/llm.rs` | kernel↔provider 插件的 LLM 契约类型；只以 JSON 过 payload，不改 vtable 布局故无需 ABI bump | `LlmCompletionRequest`、`LlmCompletion`、`LlmMessage`、`LlmStreamFrame` |
| `crates/cordis-plugin-sdk/src/workflow.rs` | 非宏 async workflow 作者接口：受控 await 原语、wait 句柄、runtime 提交/轮询/取消边界 | `WorkflowRuntime`、`WorkflowSession`、`WaitSpec`、`WaitFuture` |

## 1b. 构建系统 (`crates/cordis-tooling`)

构建逻辑已整体移出 runtime（5.2.48）：runtime 只保留加载期要用的 artifact 读取与 `PluginBuilder` 接缝，本 crate 由 `cordis-cli` 在启动时注入。

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `crates/cordis-tooling/src/lib.rs` | 构建系统全部实现（原 `cordis-runtime/src/plugin/tooling.rs`）：manifest/metadata 解析、dirty 指纹与 input probe、构建锁、`cargo` 子进程（超时/offline/proxy 清理）、`artifacts/index.json` 生成、`interfaces.json` 回写、dylib 工件构建；并通过 `CargoBuilder` 实现 runtime 的 `PluginBuilder` 接缝 | `prepare_artifacts()`、`rebuild_fixture_artifacts()`、`rebuild_plugin_workspace()`、`refresh_artifact_index()`、`CargoBuilder` |
| `crates/cordis-tooling/tests/tooling.rs` | 构建系统验收（原 `crates/cordis-runtime/tests/tooling.rs`）：docs 回写、artifact index 刷新、dirty/增量/全量重建、构建锁、cargo 失败臂 | `refresh_artifact_index_*`、`prepare_artifacts_*` |
| `crates/cordis-tooling/tests/support/mod.rs` | 本 crate 集成测试的 fixtures 根与宿主原生 dylib 探针 | `fixtures_root()`、`linux_dylib_artifacts_available()` |

## 2. Core 层 (`crates/cordis-runtime/src/core`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `crates/cordis-runtime/src/core/models.rs` | 统一数据契约：重导出共享 ABI/docs 类型，并补 runtime 专属工件、执行结果与加载状态结构 | `AbiFingerprint`、`PluginLoadResult`、`NodeOutcome` |
| `crates/cordis-runtime/src/core/error.rs` | 统一错误模型，覆盖 discover/resolve/load/context/execution | `RuntimeError` |
| `crates/cordis-runtime/src/core/mod.rs` | Core 模块导出聚合 | `pub mod error/models` |
| `crates/cordis-runtime/src/config.rs` | 运行时 YAML 配置入口：加载 `runtime.yaml`、`llm_api.yaml` 和 `plugins/*.yaml` | `RuntimeConfig::load()` |

## 3. Plugin 层 (`crates/cordis-runtime/src/plugin`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `crates/cordis-runtime/src/plugin/abi.rs` | runtime 侧 ABI 聚合：重导出共享函数表契约，并保留 host 本地元数据/trait | `RustPluginApiV2` |
| `crates/cordis-runtime/src/plugin/artifact.rs` | 预构建工件索引读取与哈希计算；加载期 docs 读取（dylib `docs()` / JSON artifact）与进程存活探活 | `load_artifact_index()`、`sha256_file()`、`read_plugin_docs()`、`lock_pid_is_live()` |
| `crates/cordis-runtime/src/plugin/builder.rs` | 构建系统的唯一 trait 接缝：runtime 只调用、嵌入方注入实现；未安装时的统一错误文本 | `PluginBuilder`、`PreparedArtifacts`、`install_plugin_builder()`、`plugin_builder()`、`missing_builder_error()` |
| `crates/cordis-runtime/src/plugin/dynamic.rs` | 动态库加载与固定符号解析 | `LoadedDylibApi::open()` |
| `crates/cordis-runtime/src/plugin/package.rs` | Phase A：按 direct-children metadata 递归发现并做 fail-fast 校验 | `PackageResolver::resolve()` |
| `crates/cordis-runtime/src/plugin/loader.rs` | Phase B：实例化、注册、required/optional 传播与禁回退策略；dylib 在 dlopen 前做宿主 target_triple 预检（不匹配 → AbiMismatch），docs 读取失败 → SymbolMissing 不回落；shell 与整棵 expr 子树现在都走 dylib 路径 | `Loader::load()` |
| `crates/cordis-runtime/src/plugin/invoke.rs` | 运行时插件调用桥：按统一入口执行 dylib 或外部进程插件 | `PluginInvoker::invoke()` |
| `crates/cordis-runtime/src/plugin/registry.rs` | 插件/节点注册中心，维护唯一性与状态 | `PluginRegistry`、`NodeRegistry` |
| `crates/cordis-runtime/src/plugin/mod.rs` | Plugin 模块导出聚合 | `pub mod abi/artifact/...` |

## 4. Execution 层 (`crates/cordis-runtime/src/execution`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `crates/cordis-runtime/src/execution/net.rs` | CPN Net 模型与校验：Place/Transition/Arc、join policy、token/correlation key 载体 | `build_petri_net()` |
| `crates/cordis-runtime/src/execution/gate.rs` | GatePolicy 决策（first_success、at_least_k 等）+ 运行策略（RunPolicy / BackoffPolicy）载体 | `GatePolicy::eval`、`RunPolicy` |
| `crates/cordis-runtime/src/execution/router.rs` | Router 子图事务边界：begin/commit/rollback + 指标；Timeout override 仅在非 Success 时生效 | `execute_router()` |
| `crates/cordis-runtime/src/execution/scheduler.rs` | 仅剩 `SchedulerConfig` 载体（`max_parallelism` / `max_concurrency`）；原 `run_deterministic` 死代码已删除，实际调度在 `engine.rs` | `SchedulerConfig` |
| `crates/cordis-runtime/src/execution/engine.rs` | 集成执行引擎：调度 + retry/backoff + cancel 传播 + Router pre-run + parallel key-shard（P1-1..8 系列修复） | `execute_net()`、`cmp_ready` |
| `crates/cordis-runtime/src/execution/mod.rs` | Execution 模块导出聚合 | `pub mod engine/gate/net/router/scheduler` |

> **已删除**: `execution/actor.rs`（历史上的 `ActorExecutor::dispatch_batch()` mailbox，5cc7c65 合并回 `engine.rs`）；`execution/scheduler.rs::run_deterministic` 及关联死代码（P2-7）。

## 5. Context 层 (`crates/cordis-runtime/src/context`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `crates/cordis-runtime/src/context/mod.rs` | `provide/inject/dispose`、overlay 事务、session CAS、context 指标，以及 `Service` trait + `ServiceRegistry` 后台服务生命周期管理 | `ContextRegistry`、`ContextTxn`、`Service`、`ServiceRegistry::start_service()` |

## 6. Kernel 层 (`crates/cordis-runtime/src/kernel`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `crates/cordis-runtime/src/kernel/policy.rs` | 自迭代策略边界：路径白名单、敏感路径人工确认、diff 预算 | `IterationPolicy` |
| `crates/cordis-runtime/src/kernel/evaluator.rs` | 验证结果聚合与评分判定 | `EvalHarness::evaluate()` |
| `crates/cordis-runtime/src/kernel/memory.rs` | 迭代历史记忆（问题-补丁-结果） | `ChangeMemory::record()` |
| `crates/cordis-runtime/src/kernel/auto_update.rs` | 自动更新执行器：应用补丁、回调验证、失败回滚（P2-27：find 命中数 !=1 报错；P1-18：per-patch 失败回滚已应用部分） | `AutoUpdater::execute()` |
| `crates/cordis-runtime/src/kernel/plugin_iteration.rs` | 插件迭代：策略校验、编辑执行器（P0-5 备份先行）、回滚日志（P0-6 tmp+fsync+rename + generation_id）、canary 判定；symlink escape guard（P0-20） | `PluginEditExecutor`、`PluginEditRollback`、`CanaryReport`、`atomic_write` |
| `crates/cordis-runtime/src/kernel/verifier.rs` | 验证 pipeline：static_check / tests / safety stage；argv-based shell runner（P0-1 命令注入修复）、每命令 wall-clock timeout；`plugin:` 命令走 candidate invoker（P0-4）；tree hash TOCTOU 检查（P0-3） | `CommandVerifier`、`VerificationProfile`、`VerifyOptions`、`hash_source_tree` |
| `crates/cordis-runtime/src/kernel/notify.rs` | 通知总线：注册去重（P1-10）、发送、`unregister_plugin` | `notify::register`、`notify::send` |
| `crates/cordis-runtime/src/kernel/health.rs` | 定期健康检查循环 + 可停止 handle（P1-11）；纯函数 `format_health_line` 汇报入站时效 / 服务健康 / 重启失败计数（虚荣指标已移除） | `start_health_loop`、`HealthLoopHandle`、`format_health_line`、`HealthSnapshot` |
| `crates/cordis-runtime/src/kernel/mod.rs` | Kernel 模块导出聚合 | `pub mod auto_update/plugin_iteration/verifier/notify/health/...` |

> **已删除**: `kernel/loop.rs`（9 阶段 Petri Net 替换为 agent loop）、`kernel/planner.rs`（独立 LLM 路径合并到 AgentSession）

## 6a. 插件迭代管线 (`crates/cordis-agent/src/iteration/`)

> 2026-11-01 从 kernel 迁入。kernel 只保留接缝（`iteration_api::IterationRunner`）
> 与工具层需要的报告词汇（`crates/cordis-runtime/src/iteration/report.rs`）。

| 文件 | 职责 | 关键入口 |
|---|---|---|
| `policy.rs` | 纯策略：晋升判定、canary 探针比较、副作用/测试变更分类 | `promotion_verdict()`、`canary_probe_verdict()`、`test_changes()`、`node_declares_side_effects_in()` |
| `driver.rs` | 迭代状态机：agent → edit → rebuild → stage → verify → canary → promote/rollback；泛型于 `IterationHost` | `iterate_plugins()`、`run_plugin_canary()`、`finalize_plugin_iteration()` |
| `backend.rs` | 迭代 agent 后端：scaffold/edit/verify 工具集与状态记录 | `PluginIterationAgentBackend`、`impl AgentBackend` |
| `mod.rs` | 接缝实现 | `CargoIterationRunner`（cli 安装） |

## 6b. Agent 层 (`crates/cordis-agent/src/`、`crates/cordis-runtime/src/agent_tools.rs`、`agent_toolchain.rs`)

> **2026-10-31 已移出 kernel**：循环本体（`AgentSession`、`ShellAgentSession`、
> prompt 组装、工具分派）住在 `crates/cordis-agent/src/imp.rs`；DSML 方言的
> parser 已挪到 `crates/cordis-plugin-sdk/src/dsml.rs`，供 provider 与 kernel
> 共用；
> 接缝留在 `crates/cordis-runtime/src/agent_api.rs`（traits + DTOs）与
> `agent_loop.rs`（`AgentLoop` + 注册表 + 测试替身）。kernel 不再默认安装任何
> loop——由 `cordis-cli` 调 `cordis_agent::install()` 注入，与
> `install_plugin_builder` 同一形状。

> **不含 LLM 传输**：与供应商对话的 HTTP/SSE、鉴权、重试、wire format 已整体
> 移出到 `fixtures/plugins/llm_openai`（2026-08-05）。本层只构造请求体、经
> `LlmProvider` trait 拿回结构化补全，并负责轮次编排/工具分发/历史压缩。

| 职责定位 | 关键入口 |
|---|---|
| 统一的 LLM agent 会话：SSE 流解析、tool-calling loop（最多 96 轮，overflow 保留 partial history P1-31）、重试/超时管理（4xx 不重试 P1-35，budget 合并 P1-37）、消息历史（单一阈值 `estimated_tokens > COMPACT_AT_TOKENS` 触发真摘要、失败兜底永不清空、压缩后重算 estimated_tokens，5.2.59；图片按张计入 estimate 且摘要保留图片标记，5.2.57）、**压缩之后按需注入能力清单**（指纹存 `capability_memo`、随快照持久化、`install_memory` 清空，3.50）、快照落盘前把内联图片换成带缓存地址的占位符（5.2.57/3.38，模型可用 `view_image` 取回）、orphan-User cleanup（P2-31）、内核自省工具（get_runtime_status/list_plugins/list_nodes/get_kernel_status/get_kernel_issues）的 tool call/result 不写入跨轮持久化历史（5.2.36）；两个后端：`RuntimeShellAgentBackend`（26 个交互式工具，含 `view_image`、`run_command`；P2-1 边界收敛待做）和 `PluginIterationAgentBackend`（scaffold/edit/verify 工具集，含同一个 `run_command`） | `AgentSession::respond` / `respond_inner`、`ShellAgentSession`、`AgentToolHost` trait、`estimate_message_tokens()`、`summarize_message_content()`、`PendingSessionAction`（P1-25 self-lookup 侧信道） |
| `image_input.rs`：入站图片 → 多模态 content part（纯逻辑 + 注入式 fetch）。魔数嗅探 png/jpeg/webp/gif、base64 内联、按 `runtime.images` 预算做张数/字节/超时裁剪并把跳过原因交给调用方打日志；`user_content_with_images` 在无图时返回纯字符串，保证既有请求体形状不变（5.2.41） | `plan_image_parts()`、`plan_for_settings()`、`user_content_with_images()`、`fetch_http()` |
| `image_budget.rs`：**发送前**的图片字节预算（纯函数，无 I/O）。输入按时间顺序的 messages + 字节预算，从最老的图片开始规划剥离直到总量 ≤ 预算；base64 大小按 `ceil(len/3)*4` 精确折算，占位符带 `sha256:<前8位>`、`<W>x<H> <fmt>`（拿不到就退化）与可取回的 `path data/media/<sha256>`。调用方是 agent 的 `respond_inner` 与 `to_snapshot`（落盘前 `strip_inline_images` 剥掉全部 base64），占位符就地写回 history（5.2.56 字节预算 / 5.2.57 快照） | `plan_image_omissions()`、`apply_image_omissions()`、`enforce_image_budget()`、`strip_inline_images()`、`image_parts_bytes()`、`INLINE_IMAGE_BUDGET_BYTES` |
| `image_cache.rs`：**内容寻址**的图片缓存 `data/media/<sha256>`。下载入口 `caching_fetcher` 把入站图片原始字节落盘（已存在则跳过写，临时文件 + rename）；生图插件把渲染字节写成 `data/media/<sha256>.png`。`load_part` 支撑 `view_image` 工具把被预算剥成占位符的图片按路径或摘要取回成 `image_url` part：完整 64 位摘要（`sha256:<hex>` 或裸 hex）精确定位 `<hex>.png`（兼容旧的 `<hex>`），8~63 位按唯一前缀匹配；路径入口在完整摘要时也回退 `<hex>.png`。只接受 `data/media/<name>` 形状，绝对路径/`..`/子目录/URL 一律拒。测试全部注入临时目录，不碰仓库 `data/`（3.38） | `store()`、`fetch_and_cache()`、`caching_fetcher()`、`load_part()`、`digest_hex()`、`placeholder_path()`、`parse_sha256()`、`resolve_sha256()`、`resolve_path()`、`MEDIA_DIR` |
| `agent_toolchain.rs`：请求前的 tool_calls 链**整形**（纯函数，无 I/O）。两遍：先按「紧跟其后的连续 `tool` 消息」过滤 assistant 的 `tool_calls`、整条删除一个结果都没有的 assistant；再删除 `tool_call_id` 已无人引用的孤儿 `tool` 消息。幂等，返回 `RepairStats` 供 `[tool_calls repair]` 诊断行使用（5.2.40：链破形会让 DeepSeek 整轮 400） | `sanitize_tool_chains()`、`RepairStats` |

## 6c. Soul 与指令路由（`crates/cordis-runtime/src/soul.rs`、`command_router.rs`）

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `crates/cordis-runtime/src/soul.rs` | per-用户人格（soul）存储槽：`Soul` 数据模型（persona + LLM profile 引用）、`SoulProvider` trait、kernel 内建 `FileSoulProvider`（`data/souls/*.json`，0600）。插件同时声明 `soul_get`+`soul_set` 节点即覆写（host 侧 `PluginSoulProvider`） | `SoulProvider::get/set`、`FileSoulProvider::new`、`sanitize_soul_key` |
| `crates/cordis-runtime/src/command_router.rs` | bypass-LLM 指令路由：`/` 前缀消息不经 LLM 直接执行，经 envelope 回复通路返回；内建 /status /help /reset /soul，插件经 `command_name`+`command_entry` 节点注册；LLM 全挂时的管理面 | `dispatch`、`CommandContext`、`CommandOutcome` |

## 7. Service 层 (`crates/cordis-runtime/src/service`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `crates/cordis-runtime/src/service/doc_registry.rs` | docs 注册与查询（含 GET 路径解析） | `DocRegistry::handle_get()` |
| `crates/cordis-runtime/src/service/graph_registry.rs` | 已注册插件/节点图与推导 net 服务：输出 JSON 图模型与自包含 HTML 可视化；多 producer 排序稳定（P1-50）、cycle 节点 topo_level=usize::MAX（P1-51） | `GraphRegistry::render_registered_nodes_html()`、`GraphRegistry::render_registered_net_html()` |
| `crates/cordis-runtime/src/service/html_render.rs` | HTML 转义与嵌套元素渲染 helper | `escape_html`、`text`、`raw` |
| `crates/cordis-runtime/src/service/supervisor.rs` | startup 服务监管的纯策略与探针：端口 bind 探针、`ServiceThreads` 存活计数、grace/退避/连续失败状态机、`restart_outcome` 对插件 `ok:false` 的判定 | `ServiceSupervisorConfig`、`probe_service()`、`ServiceRecord::observe()`、`restart_outcome()` |
| `crates/cordis-runtime/src/service/mod.rs` | Service 模块导出聚合 | `pub mod doc_registry/graph_registry/html_render/supervisor/tasks` |
| `crates/cordis-runtime/src/service/tasks.rs` | `start_task` 的有界后台任务池：4 worker + 32 队列、任务注册表与保留策略、shutdown 取消/join、任务全程的插件库租约 | `TaskPool::submit()`、`TaskPool::get()`、`TaskPool::shutdown()`、`TaskStatus`、`TaskState`、`TaskRunner` |

## 8. Crate 根与 CLI

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `crates/cordis-runtime/src/lib.rs` | crate 对外模块导出 | `pub mod core/.../kernel`、`#[cfg(test)] mod testutil` |
| `crates/cordis-runtime/src/capability_manifest.rs` | 按需能力清单：`plugin → agent_accessible node ids` 映射、sha256 指纹、全量/增量格式与来源前缀识别；`RuntimeSnapshot::capability_notice()` 从已注册 manifest 生成，供 agent 循环在压缩之后、发请求之前调用（3.50） | `prepare_capability_notice()`、`CapabilityMemo`、`CapabilityNotice`、`capability_notice_kind()`、`RuntimeSnapshot::capability_notice()` |
| `crates/cordis-runtime/src/testutil.rs` | `#[cfg(test)]` 单测公共工具：全 crate 唯一的 euid 特权探测点，root 下声明式跳过文件权限故障注入测试 | `skip_if_root()` |
| `crates/cordis-runtime/src/llm_sink.rs` | token 流式旁路的 host 侧：TCP 回环监听、行分隔 JSON 帧解析、握手校验。帧判定与超时判定抽成纯函数以便全覆盖 | `SinkListener::bind()`、`classify_frame()`、`TokenSink` |
| `crates/cordis-runtime/src/host.rs` | 常驻宿主：持有当前快照、执行原子 `reload`、保留 kernel 状态并清理 retired snapshots；snapshot 目录 GC（跨 hash 目录孤儿回收 + 退出时回收 live staged root） | `RuntimeHost::boot()`、`RuntimeHost::reload()`、`cleanup_orphaned_snapshot_roots()`、`RuntimeHost::cleanup_live_snapshot()` |
| `crates/cordis-runtime/src/guard.rs` | 确定性危机护栏（Kernel 机制；纯函数、无 I/O、无 LLM）：高精度危机短语命中即返回固定求助回复（含真实热线），`FLOOD_WARNING` 供 prompt 层复用；模糊片段（`想死你了`/`笑死`）刻意不收，避免误报把日常玩笑当求助。重复/刷屏判定已交给 prompt 层 conduct 规则，本模块不再有代码级 repeat brake | `crisis_reply()`、`CRISIS_REPLY`、`FLOOD_WARNING` |
| `crates/cordis-cli/src/main.rs` | 进程入口（原 `crates/cordis-runtime/src/main.rs`）：加载 fixtures、`serve`、`replay` 评测重放、通用 invoke、导出图 HTML、运行 auto-update、`gc` 回收 snapshot 目录、prepare/sync/refresh 构建命令；`main()` 一开始把 `cordis_tooling::CargoBuilder` 注入 runtime 的 `PluginBuilder` 接缝 | `main()`、`run_replay()` |

## 8b. CLI crate (`crates/cordis-cli`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `crates/cordis-cli/src/replay.rs` | 只用于评测的重放驱动器：解析 `cases.jsonl`（`input` 原文 + `context` 的 `input`/`text`，兼容 `text: null` 的静默轮次）、每条 case 起独立会话并把 context 逐条 `inject_turn` 进历史、捕获本轮 `tool_events` 与 `delivered_text` 语义的正文、按 `preds.jsonl` 逐行输出。单条 case 在独立 worker 上跑，超时/panic/LLM 错误都退化成 `{"id":…,"calls":[],"text":""}` 并继续下一条；`ReplayHost` trait 让整套格式/顺序/失败路径用假 host 离线测 | `parse_args()`、`parse_cases()`、`replay()`、`run_case()`、`write_predictions()` |
| `crates/cordis-cli/Cargo.toml` | 二进制 crate：`[[bin]] name = "cordis-runtime"`（**二进制名保持不变**，systemd / `scripts/*.sh` 仍按 `target/debug/cordis-runtime` 调用）；依赖 `cordis-runtime` + `cordis-tooling` | — |

## 9. Runtime 测试 (`crates/cordis-runtime/tests`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `crates/cordis-runtime/tests/architecture.rs` | 架构契约验收：discover/resolve/load、grants、required/optional、hash mismatch、Unavailable 注入行为 | `load_success_and_grants_enforced` 等 |
| `crates/cordis-runtime/tests/semantics.rs` | 语义契约验收：CPN Net/Context/Engine（join policy、late token、deterministic mode） | `petri_net_*`、`engine_*`、`context_*` |
| `crates/cordis-runtime/tests/actor_executor.rs` | Actor 执行批次和并发上限行为 | `actor_executor_respects_parallel_limit_and_order` |
| `crates/cordis-runtime/tests/auto_update.rs` | 自动更新行为验收：应用成功保留、验证失败回滚、路径越界拒绝 | `auto_update_*` |
| `crates/cordis-runtime/tests/shell_plugin.rs` | 外部 shell 插件验收：loader 注册、generic invoke、交互 REPL、Expr 分发 | `shell_plugin_*` |
| `crates/cordis-tooling/tests/tooling.rs` | 工具链验收（5.2.48 起随构建系统搬到 `cordis-tooling`）：构建时自动回写 `interfaces.json` 与自动刷新 artifact index 哈希 | `refresh_artifact_index_*`、`prepare_artifacts_*` |
| `crates/cordis-runtime/tests/runtime_host.rs` | RuntimeHost 验收：boot/invoke、reload、旧快照隔离、agent 迭代、rollback、canary、serve CLI、YAML config | `runtime_host_*`、`serve_mode_*` |

> **已删除**: `tests/kernel.rs`（测试已删除的 SelfIterationKernel）、`tests/llm_auto_update.rs`（测试已删除的 LlmPatchPlanner）

## 10. 外部表达式聚合插件 (`fixtures/plugins/expr`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `fixtures/plugins/expr/src/lib.rs` | 外部表达式顶层 dylib：导出 ABI 符号、声明 `Expr` 命令并委托 evaluator core 执行 | `cordis_plugin_api_rust_v2`、`evaluate_expression()` |
| `fixtures/plugins/expr/tests/eval.rs` | 外部表达式插件验收：算术优先级、括号、非法表达式 | `evaluate_*` |
| `fixtures/plugins/expr/lexer/src/lib.rs` | 词法子插件 dylib 包装层：导出 ABI，并把表达式文本转换成 token 流 | `cordis_plugin_api_rust_v2`、`lex()` |
| `fixtures/plugins/expr/lexer/src/core.rs` | 词法核心逻辑：供 lexer dylib、自上层 parser/evaluator 复用 | `Token`、`TokenKind`、`lex()` |
| `fixtures/plugins/expr/parser/src/lib.rs` | 语法子插件 dylib 包装层：导出 ABI，并把 token 流转换成 AST | `cordis_plugin_api_rust_v2`、`parse()` |
| `fixtures/plugins/expr/parser/src/core.rs` | 语法核心逻辑：供 parser dylib、自上层 evaluator 复用 | `ExprAst`、`parse_expression()`、`parse()` |
| `fixtures/plugins/expr/evaluator/src/lib.rs` | 计算子插件 dylib 包装层：导出 ABI，并把 AST 计算成数值 | `cordis_plugin_api_rust_v2`、`evaluate()` |
| `fixtures/plugins/expr/evaluator/src/core.rs` | 计算核心逻辑：供 evaluator dylib 和顶层 expr 复用 | `evaluate_expression()`、`evaluate()` |

## 11. 外部表达式实现插件树（当前启用）

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `fixtures/plugins/expr/lexer/tests/lexer.rs` | 词法实现测试 | `lexes_*` / `rejects_*` |
| `fixtures/plugins/expr/parser/tests/parser.rs` | 语法实现测试 | `parses_*` / `rejects_*` |
| `fixtures/plugins/expr/evaluator/tests/evaluator.rs` | 计算实现测试 | `evaluates_*` / `rejects_*` |

## 11.1 Evaluator 算子子插件（当前启用）

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `fixtures/plugins/expr/evaluator/add/src/lib.rs` | 加法算子 dylib 包装层 | `cordis_plugin_api_rust_v2`、`apply()` |
| `fixtures/plugins/expr/evaluator/add/src/core.rs` | 加法算子核心逻辑 | `AddPlugin::apply()` |
| `fixtures/plugins/expr/evaluator/add/tests/add.rs` | 加法算子实现测试 | `add_works` |
| `fixtures/plugins/expr/evaluator/sub/src/lib.rs` | 减法算子 dylib 包装层 | `cordis_plugin_api_rust_v2`、`apply()` |
| `fixtures/plugins/expr/evaluator/sub/src/core.rs` | 减法算子核心逻辑 | `SubPlugin::apply()` |
| `fixtures/plugins/expr/evaluator/sub/tests/sub.rs` | 减法算子实现测试 | `sub_works` |
| `fixtures/plugins/expr/evaluator/mul/src/lib.rs` | 乘法算子 dylib 包装层 | `cordis_plugin_api_rust_v2`、`apply()` |
| `fixtures/plugins/expr/evaluator/mul/src/core.rs` | 乘法算子核心逻辑 | `MulPlugin::apply()` |
| `fixtures/plugins/expr/evaluator/mul/tests/mul.rs` | 乘法算子实现测试 | `mul_works` |
| `fixtures/plugins/expr/evaluator/div/src/lib.rs` | 除法算子 dylib 包装层（含除零保护） | `cordis_plugin_api_rust_v2`、`apply()` |
| `fixtures/plugins/expr/evaluator/div/src/core.rs` | 除法算子核心逻辑（含除零保护） | `DivPlugin::apply()` |
| `fixtures/plugins/expr/evaluator/div/tests/div.rs` | 除法算子实现测试 | `div_*` |

## 11b. Evaluator 算子子插件（取模、幂）

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `fixtures/plugins/expr/evaluator/modulo/src/lib.rs` | 取模算子 dylib 包装层（含除零保护） | `cordis_plugin_api_rust_v2`、`apply()` |
| `fixtures/plugins/expr/evaluator/modulo/src/core.rs` | 取模算子核心逻辑 | `ModPlugin::apply()` |
| `fixtures/plugins/expr/evaluator/modulo/tests/modulo.rs` | 取模算子实现测试 | `modulo_works`、`modulo_rejects_zero` |
| `fixtures/plugins/expr/evaluator/pow/src/lib.rs` | 幂算子 dylib 包装层 | `cordis_plugin_api_rust_v2`、`apply()` |
| `fixtures/plugins/expr/evaluator/pow/src/core.rs` | 幂算子核心逻辑 | `PowPlugin::apply()` |
| `fixtures/plugins/expr/evaluator/pow/tests/pow.rs` | 幂算子实现测试 | `pow_*` |

## 12. 外部 Shell Dylib 插件 (`fixtures/plugins/shell`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `fixtures/plugins/shell/src/lib.rs` | 外部 shell dylib 插件：通过共享 SDK 导出 Rust ABI，承接 REPL、脚本执行和基于 `command_name` 的外部命令分发 | `cordis_plugin_api_rust_v2` |
| `fixtures/plugins/shell/tests/basic.rs` | shell 插件工程测试占位 | `shell_scaffold_test()` |

## 13. QQ Adapter 插件 (`fixtures/plugins/qq`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `fixtures/plugins/qq/src/lib.rs` | QQ 适配器 dylib：OneBot v11 协议。入站事件接收走 HTTP webhook（`qq_serve`）+ WebSocket 服务器（`qq_ws_serve` Task 节点，tungstenite 接收线上 Napcat ws 端口事件，bind 竞态修复 + stop 关 listener/join 线程优雅停机）；出站走 HTTP API，支持 configure/send/status/call | `onebot_call()`、`parse_target()`、`handle_qq_ws_serve()`、`start_ws_server()` |
| `fixtures/plugins/qq/tests/test_parse.rs` | QQ 适配器测试：target 字符串解析 | `test_parse_target` |

## 13.0 QQ 官方协议插件 (`fixtures/plugins/qqbot`)

| 文件 | 职责 | 关键项 |
| --- | --- | --- |
| `fixtures/plugins/qqbot/src/lib.rs` | 节点分发与 ABI 出口：configure/status/serve/send/ask/send_media/download_media/set_policy/ack | `api_handle()`、`handle_serve()`、`handle_send()` |
| `fixtures/plugins/qqbot/src/api.rs` | token 缓存 + 401 重试一次 + 业务 API 调用 | `Api::access_token()`、`Api::call()` |
| `fixtures/plugins/qqbot/src/gateway.rs` / `serve.rs` | 官方 Gateway 线协议与帧循环（Identify/Resume/Heartbeat → 门控 → `agent_trigger`） | `decode_frame()`、`pump()`、`AgentSink` |
| `fixtures/plugins/qqbot/src/inbound.rs` / `envelope.rs` | 事件解析、白黑名单与 @ 门控、去重、kernel envelope | `parse_message_event()`、`build_envelope()`、`Dedup` |
| `fixtures/plugins/qqbot/src/outbound.rs` / `interaction.rs` / `media.rs` | 分片/流式/按钮消息，交互回执，富媒体收发与下载 | `send_text()`、`send_stream_c2c()`、`send_media()` |

## 13.1 Feishu Adapter 插件 (`fixtures/plugins/feishu`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `fixtures/plugins/feishu/src/lib.rs` | 飞书适配器 dylib：事件解析（challenge/AES/schema 2.0、媒体消息占位符 image/post/file/audio/media/sticker）、openclaw 风格访问策略（dm_policy/group_policy/pairing）、出站消息/卡片（tenant_access_token 缓存、卡片两段式 PATCH 更新）、消息资源节点（fetch_resource/fetch_image 带鉴权下载到 temp、send_image multipart 上传、get_message/get_chat_info/list_chats） | `interpret_inbound()`、`extract_content()`、`policy_gate()`、`handle_feishu_send()`、`fetch_resource_core()` |
| `fixtures/plugins/feishu/src/ws.rs` | 飞书长连接（WSS）事件模式：bootstrap 换 wss URL、手写 proto2 Frame 编解码、心跳/合包/帧内 ACK/断线重连 | `run_ws_loop()`、`Frame::encode/decode` |
| `fixtures/plugins/feishu/tests/scaffold.rs` | 占位（实质单测内嵌于 lib.rs/ws.rs 的 `mod tests`） | `scaffold()` |

## 14. 插件样例工程 (`fixtures/plugins`)

| 文件 | 职责定位 | 关键入口 |
|---|---|---|
| `fixtures/plugins/root/src/lib.rs` | 顶层样例插件源码占位 | `root_plugin_marker()` |
| `fixtures/plugins/root/tests/basic.rs` | 顶层样例插件测试占位 | `root_scaffold_test()` |
| `fixtures/plugins/root/child/src/lib.rs` | 子插件样例源码占位 | `child_plugin_marker()` |
| `fixtures/plugins/root/child/tests/basic.rs` | 子插件样例测试占位 | `child_scaffold_test()` |

## 15. 推荐阅读顺序

1. `crates/cordis-plugin-sdk/src/lib.rs` + `crates/cordis-plugin-sdk/src/workflow.rs`（共享 ABI / docs 契约和 workflow 接口）。
2. `core/models.rs` + `core/error.rs`（runtime 专属契约与错误语义）。
3. `plugin/package.rs` + `plugin/loader.rs`（发现/解析/实例化主流程）。
4. `context/mod.rs`（注入链、overlay、CAS、Service 生命周期）。
5. `crates/cordis-agent/src/imp.rs`（agent 会话、工具执行、轮次编排）+
   `crates/cordis-runtime/src/agent_api.rs`（接缝：trait 与 DTO）。
6. `host.rs`（常驻宿主、iterate_plugins、自迭代 agent loop、回退安全网）。
7. `execution/net.rs` + `execution/gate.rs` + `execution/actor.rs`（执行语义骨架）。
8. `execution/engine.rs` + `execution/router.rs`（CPN 运行时集成与子图边界）。
9. `kernel/` 各文件（策略、评估、记忆、自动更新、插件迭代、验证器）。
10. `tests/*.rs`（对照验收场景）。

## 16. 覆盖声明

## `crates/cordis-runtime/src/host/`

`host/mod.rs` holds the runtime host (loader wiring, snapshots, reload,
plugin-iteration pipeline, agent tools). Its test modules live in sibling
files (`*_tests.rs`, `tests.rs`) so the production file stays navigable;
`crates/cordis-runtime/src/iteration/` holds the iteration policy and result
reporting as pure functions.

`host/service_guard.rs` is the runtime side of startup-service supervision:
per-node records, the probe→restart→record round, the background loop, and
the `services` array behind `get_kernel_status`. Its policy/probe half is
`crates/cordis-runtime/src/service/supervisor.rs` (ports, thread contracts,
grace/backoff state machine).
