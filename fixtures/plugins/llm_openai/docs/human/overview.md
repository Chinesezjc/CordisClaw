# llm_openai

OpenAI 兼容的 LLM provider 插件。承载全部供应商专有的传输细节，kernel 只保留
agent 循环。

## 节点

- `llm_complete` — 执行一次补全。

## 配置

传输参数由 kernel 从 `llm_api.yaml` 的 profile 投影后随请求传入（`base_url` /
`api_key_env` / `organization` / `project` / `timeout_ms` / `stream_timeout_secs`）。

**API key 不经 payload 传递**：契约类型只带环境变量名，key 在请求时由插件从进程
环境读取，避免密钥落进日志或崩溃快照。

## 纯正文 agent 轮的恢复

agent 循环要求每轮以一个工具调用收尾。模型只回一段正文（"在，啥事"）时，kernel
会按 `no_tool_call` 把整轮丢掉，房间里一句话都看不到。这种短句**连着两次**回成纯
正文很常见，所以 `send_chat_request` 会重复问：把被弃用的草稿作为 assistant 消息、
外加一条说明作为 user 消息附到本次请求的私有副本上重发。

- 恢复与传输层重试**各记各的账**，两层预算互不吃对方的格子：传输层失败（连接 /
  5xx / 超时 / 读流失败）最多重试 3 次，纯正文恢复最多 2 次，因此单次
  `llm_complete` 最多 5 个上游请求。一次 5xx **不再**吃掉一次恢复机会——否则草稿
  会没问成工具调用就被交回 kernel。一旦恢复就换来工具调用，立刻停下。
- 说明是升级的，而且**具体**：第一次只是解释这一轮会被丢；第二次起明确告诉它上一次已经
  因为同样的原因被丢过，这一次第一个输出必须是工具调用，前后都不许写正文。两版都在
  末尾附一行可以照拄的调用：工具名从本次请求的 `tools` 里挑（参数声明了 `message`
  字符串、且不是 `suspend`），目标从历史消息里的会话地址读出（qq 群里是
  `group:<id>`、qq 私聊是 `private:<uid>`，飞书是 `chat:<id>` / `user:<id>`——
  都是各渠道 reply_target 现成的形状），草稿经 JSON 转义后原样拼进去——例如
  `{"node_id":"qq_send","target":"group:1","message":"刚回过了，在呢"}`。五个字的
  草稿摊在两千字的 turn contract 旁边时，「自己判断该调哪个工具」这一步最容易丢；
  现在它只剩「复制这一行」。挑不出发送工具就退回原来的纯话术，绝不编一个不存在的调用。
- 恢复预算用尽仍是纯正文时，传输层用草稿 + 发送工具 + 会话地址自己拼出那次发送调用
  （与恢复说明里让模型照抄的那一行同一形状）交回去，所以这一轮不再变成
  `no_tool_call` 死轮；只有挑不出发送工具或读不到会话地址时才原样交回 kernel 并留
  一行诊断（不受 `CORDIS_AGENT_DIAG` 控制，记录恢复了几次、草稿多少字符）。

## DSML 工具目录部署（kernel 的新协议）

kernel 已经**不再在请求体里发 `tools` 数组**：工具目录改成一段 DSML 文本走 system
消息（`TOOL PROTOCOL — … AVAILABLE TOOLS — \`tool\` (parameters):`，每行
`- \`<name>\` — <desc> (<params>)`；收尾工具那行
`- \`suspend\` — End this turn. Call it after your last message; text alone never ends a turn.`
没有括号），模型的工具调用也随之变成正文里的 `<|DSML|calls>` /
`<|DSML|invoke name=…>` 方言，由 kernel 从 content 里解析。

上面那几道门的判据原本全读 `tools` 数组（「声明了工具吗」「声明了收尾工具吗」
「发送节点叫什么」），`tools` 一没有，纯正文恢复一次都不会发生——草稿原样交回
kernel，那边又是一个 `no_tool_call` 死轮。所以现在目录从消息文本里读回来：

- 目录行解析成工具（`dsml_tool_line` / `dsml_tool_catalog`）：`…_send` 且参数里有 `message` 的
  那条就是发送节点（`send_to_session` 这种会话中继节点不算）；`suspend` 那行就是
  「这是 agent 轮」的硬标记。
- 恢复说明里让模型照抄的那一行、以及恢复预算用尽后的兜底，都换成正文里的那个信封：
  `<|DSML|calls>{"node_id":"qq_send","target":"group:1","message":"<草稿>"}</|DSML|calls>`
  （与老形状同一份 `node_id`+`target`+`message` JSON，只是外面套了信封）。
- 两处不能碰：正文里带着一个**解析得开**的 DSML 调用时这一轮已经收尾了，不许再
  当成纯正文去恢复（那会把已经说过的话再发一遍）；当前 `<|DSML|invoke>` 方言和旧的
  `<|DSML|calls>{…}</|DSML|calls>` JSON 信封都算收尾。检测直接复用 kernel 打捞时的
  `cordis_plugin_sdk::dsml::parse`，全角/双管道写法与 kernel 一致；真正解析不出来的
  内容才恢复。
- 请求体里没有 `tools` 数组时**不加** `tool_choice: "required"`——没有函数工具可强制，
  这个参数只会换回一个 400。
- 目录里既没有收尾工具、历史里也没有 `[turn contract: …]` 时，普通补全的正文就是
  答案，一个字不改、一次不多问。

## native 工具协议（DSH 形状）

kernel 配置 `tool_protocol: native` 时，请求体直接带 `tools` 数组（OpenAI function
schema，含 `suspend`）；插件原样转发，并把 SSE 里的结构化 `tool_calls` 交回 kernel。
没有 DSML 的 system message，也不再因为正文里出现 DSML 而重问。真正的纯正文（既没有
结构化调用，也没有可解析的 DSML 调用）仍走上面的恢复兜底——渠道会话的正文不是回复，
这层兜底不能直接照搬 DSH 的“没有 tool call 就结束”。

## 委派部署里的发送形状

有的部署的 kernel 不给模型每节点一个函数工具，只给一个委派工具（`invoke_plugin`，
参数 `plugin_path` / `node_id` / `payload_json`），旁边还有 `send_to_session` 这种会话
中继工具。后者也声明了 `message` 字符串，按上面那条判据会被当成发送工具挑中——它的
`target` 是会话 id，不是房间地址，拼出来的参数那个部署根本不认。

所以挑工具之前先问一句：请求里有没有委派工具（`parameters` 声明了 `plugin_path` +
`node_id` + `payload_json`/`payload`）？有的话，发送节点 id 从历史里的 turn contract
示例读（`"node_id":"qq_send"`，只认 `_send` 结尾），插件名取节点 id 去掉 `_send` 的
前缀，目标仍来自 `find_reply_target`，草稿原样放进 payload：

```json
{"plugin_path":"qq","node_id":"qq_send","payload_json":{"node_id":"qq_send","target":"group:1","message":"一点见，明天败者组好好打"}}
```

- 委派工具与同名直接工具（真的一个 `qq_send` 函数工具）同时存在时，保持现有形状：直接
  调那个工具。
- 请求里没有委派工具时同样一个字不改。
- 委派部署里既读不出 `_send` 节点 id、又没有同名直接工具时**不合成**：拿房间地址去调
  会话中继工具只会把整轮换成另一次失败，因此正文照旧交回 kernel。

## 内容信封部署（飞书渠道）

还有的部署的收尾形状**根本不是函数工具**：飞书渠道的 turn contract 规定回复是
content 里的一行信封 `{"action":"respond","message":"<正文>"}`。这种部署的历史里没有
`"node_id":"…_send"` 这样的示例（只有散文里提到 `feishu_send`），委派那条路径挑不出
发送调用，裸正文交回 kernel 同样是确定的 `no_tool_call` 死轮。

- 恢复说明里给出可照抄的一行：从带 `turn contract` 的那条历史消息里读出信封动作
  （`"action":"respond"`，且同一段正文里要有 `"message"` 那一半），草稿 JSON 转义后
  拼成 `{"action":"respond","message":<草稿>}`。
- 恢复预算用尽仍是纯正文时，返回消息的 content 被改写成那个信封、工具调用保持为空，
  而不是交回裸正文。
- 发送调用路径优先：能拼出委派/直接发送调用时信封路径不参与；读不出信封动作时行为
  与从前逐字节一致（正文原样交回 kernel，并留一行诊断）。

只动 agent 轮：请求带工具且声明了收尾工具 `suspend`（含 `qq::suspend` /
`feishu__suspend` 这类命名空形式）或历史里带着 `[turn contract: …]` 标记。普通补全
的正文本身就是答案，一个字不改、一次不多问。

## GPT-6 / Responses API

传输参数带 `wire_api: responses` 时，`gpt-6` / `gpt-5.6+` 模型走 `/v1/responses`；
DeepSeek 等按模型名回退到 Chat Completions。请求转换：

- Chat system prompt → leading `developer` input item（顶层 `instructions` 不行）；
- user/assistant → `input_text` / `output_text`；`image_url` → `input_image`；
- assistant `tool_calls` → `function_call`，`role: tool` → `function_call_output`；
- Chat function tools → 扁平 Responses tools。

打开 `prompt_cache_control` 时，在**最后一条历史 user**（不是最后一条消息，也不是
当前 user batch）的 `input_text` 上放 `prompt_cache_breakpoint: {"mode":"explicit"}`，
并带 `prompt_cache_options: {"mode":"explicit","ttl":"30m"}` 和稳定
`prompt_cache_key`（由 kernel 的 session id 传入）。这是 GPT-6 Astra 的 history cache
必要形状；Chat Completions 的 `cache_control` 不能缓存 fresh history。SSE 的
`response.output_text.delta` / `function_call_arguments.delta` / `response.completed`
会被解析成 `LlmMessage` + 工具调用，usage 从 `input_tokens_details` 映射到既有
`prompt_tokens_details` 供 usage 日志消费。

## usage / prompt-cache 观测

当 `CORDIS_LLM_DEBUG=1` 时，每个上游响应打一行：

```text
[llm_openai] usage attempt=… prompt_tokens=… cached_tokens=… cache_write_tokens=… completion_tokens=… reasoning_tokens=… total_tokens=… <请求摘要>
```

这些数取自最终 SSE chunk 的 `usage`。`cached_tokens` 接近 `prompt_tokens` 表示前缀命中；
`cached_tokens` 很小而 `cache_write_tokens` 很大表示这次是 cache miss。以前插件直接丢掉
这段 usage，线上只能看本地 `chars/2` 估算，无法判断真实 prompt 大小和缓存命中情况。

## token 流式

请求带 `sink_addr` 时，插件边读上游 SSE 边把增量写到该 TCP 地址（行分隔 JSON，
首帧握手）。这是纯旁路——连不上或写失败都不影响补全结果，只是 REPL 不再逐字显示。
