# 配置说明

`CordisClaw` 现在会在运行时自动查找 YAML 配置目录：

1. 如果 `fixtures_root` 目录名是 `fixtures`，优先读取它同级的 `config/`
2. 否则读取 `fixtures_root/config/`

当前默认文件：

- `runtime.yaml`
  - RuntimeHost / Kernel 的基础运行参数
- `llm_api.yaml`
  - 内建 kernel 后续接入大模型时使用的 API 配置
  - `provider` 目前支持 `openai` 和 `deepseek`
  - `openai` 走 `/responses` JSON schema
  - `deepseek` 走 `/chat/completions` + `response_format.type=json_object`
- `plugins/*.yaml`
  - 各插件自己的预留配置位

仓库同时提供了一份 `config.example/` 模板目录，方便新环境初始化。`config/` 作为本地运行目录默认不入库，运行时也不会自动读取 `config.example/`，需要按需复制到 `config/`。

建议：

- 把真实密钥放到环境变量里，例如 `OPENAI_API_KEY`
- DeepSeek 可使用 `DEEPSEEK_API_KEY`，并把 `provider` 设为 `deepseek`
- 或者在本地新增 `config/*.local.yaml` / `config/plugins/*.local.yaml`
- 不要把真实密钥直接提交到仓库

## 工具协议

`tool_protocol` 决定模型怎么调用工具：

- `dsml`（缺省）：请求体不发 `tools`，工具目录和调用都写成正文里的
  `<|DSML|…>` 方言，由 kernel 从 content 打捞。
- `native`：请求体带 OpenAI function `tools`，模型回结构化 `tool_calls`（DSH 的
  形状）；不再注入 DSML 目录。

它和 `model` / `temperature` 一样属于**会话的请求形状**，恢复会话时不会跟随全局
配置；切换线上会话要同步改快照。`provider` 字段只是状态标签，两种协议都由
`llm_openai` 插件按请求体里有没有 `tools` 处理。

## Prompt cache

`wire_api` 默认 `chat`；写 `responses` 时，provider 会把 **gpt-6 / gpt-5.6+**
会话发到 `/v1/responses`。DeepSeek 等模型在 provider 里按模型名回退到 Chat
Completions，不会被这条全局值影响。`prompt_cache_control` 默认 `false`；打开时
Responses transport 按 GPT-6 Astra 的 Codex 形状打 cache breakpoint：

- system prompt 是 leading `developer` input item（不是顶层 `instructions`，也不是
  Chat Completions 的 system message）；
- `prompt_cache_options: {"mode":"explicit","ttl":"30m"}`；
- 最后一条历史 user 的 `input_text` 上放
  `prompt_cache_breakpoint: {"mode":"explicit"}`；
- 带稳定 `prompt_cache_key`：kernel 通过 `AgentBackend.prompt_cache_key()` 传当前
  会话 id。

实测：100 对/19,427 input tokens 的 call2 `cached=19,317`；生产 2,762 条历史/
231,098 input tokens 的 call2 `cached=230,854`。Chat Completions 即使换成正确
字段、system/developer role、稳定 key，也不能缓存 fresh history；所以
`wire_api: responses` 是 GPT-6 拿 history cache 的必要条件。`llm_openai` 也把
system/user/assistant/tool 消息和 Chat tools 转成 Responses 的
`input_text` / `output_text` / `function_call` / `function_call_output` 和扁平
function tools，并解析 Responses SSE 与 usage。

`wire_api` / `prompt_cache_control` 属于**传输配置**，恢复旧会话时会随 `base_url`
等一起刷新；`tool_protocol` / `model` / `temperature` 仍属于会话请求形状。
`prompt_cache_key` 是会话级 key，不写入会话配置；summary 等无 backend 的请求不传。
system prompt 本身仍必须稳定；群记忆/失败记录/能力清单变化、compaction、历史图片
裁剪都会让断点前缀失效一次，之后重新写缓存。

## 温度参数

`llm_api.yaml` 里的 `temperature` 缺省仍为 `0.2`。显式写 `temperature: null`
表示请求体里**完全不发送**这个字段，用于接不接受 `temperature` 的模型
（GPT-6.x 会返回 `Unsupported parameter: 'temperature'`）。该值随会话快照保存；
恢复旧会话时只刷新 `base_url` / `api_key_env` 等传输段，模型名和温度仍是会话
自己的请求形状。切换线上模型时，需要同时更新目标会话快照（或新建会话），
只改全局配置不会改变已恢复的会话。
