//! OpenAI 兼容的 LLM provider 插件。
//!
//! 本插件承载**全部**供应商专有的传输细节：`/chat/completions` 端点拼装、
//! Bearer 鉴权与 `OpenAI-Organization`/`OpenAI-Project` 头、5xx/超时重试、
//! SSE 增量解析与 tool_call 分片重组。kernel 侧只保留 agent 循环（轮次管理、
//! 工具分发、历史压缩），把构造好的请求体原样交过来。
//!
//! 这条边界让"换 provider"变成"写一个插件"。（拆分前配置里虽有
//! `provider: openai|deepseek`，但全仓没有一处按它分支 wire format——所谓
//! DeepSeek 支持就是同一套 OpenAI 格式换个 base_url。）
//!
//! # 节点
//!
//! `llm_complete` — 执行一次补全，请求/回复形状见 `cordis_plugin_sdk::llm`。
//!
//! # token 流式旁路
//!
//! 请求带 `sink_addr` 时，插件边读上游 SSE 边把增量逐帧写到该 TCP 地址
//! （行分隔 JSON，首帧 `{"key":...}` 握手）。**纯旁路**：连不上、写失败或
//! 整个忽略都不影响结果——补全始终完整地由本次调用的返回值给出。
//!
//! # 纯正文 agent 轮的恢复
//!
//! agent 循环要求每轮以工具调用收尾；模型只回一段正文时，kernel 会按
//! `no_tool_call` 整轮丢弃。草稿句子写在任何工具调用之前，事后的
//! `[turn contract: …]` 提醒劝不动它——但草稿在 `send_chat_request` 里还完整
//! 握着。所以这里**问到工具调用为止**：把草稿作为 assistant 消息、外加一条说明
//! 作为 user 消息附到本次请求的私有副本上重发。
//!
//! 一句短话（"在，啥事"）连续两次回成纯正文很常见，因此恢复可以重复。恢复与
//! 传输层重试**各记各的账**，互不吃对方的预算：
//!
//! - 传输层失败（连接/5xx/超时/读流失败）最多重试 3 次；
//! - 纯正文恢复最多 2 次；
//! - 因此单次 `llm_complete` 最多 5 个上游请求。
//!
//! 一次 5xx 不再吃掉一次恢复机会——否则草稿会没问成工具调用就被交回 kernel。
//! 说明本身会升级——第一次只是解释这一轮会被丢；第二次起明确告诉它上一次已经
//! 因为同样的原因被丢过，这一次第一个输出就必须是工具调用，前后都不许写正文。
//! 门控靠 agent 标记（声明了收尾工具 `suspend` 或历史里有 turn contract 提醒），
//! 普通补全的正文就是答案，不动——最后那一步合成发送调用同样走这道门，所以非
//! agent 的补全逐字节不变。
//!
//! 说明本身还必须**具体**：一句五个字的草稿摊在两千字的 turn contract 旁边，
//! 「把它原样放进发送工具的 message 参数」只会让模型自己再推一遍该调哪个工具、
//! 发给谁——而那一步正是它刚才没做的。所以恢复说明里直接给出一次可以照抄的
//! 调用：工具名从本次请求的 `tools` 里挑（参数声明了 `message` 字符串、且不是
//! 收尾工具），目标从历史消息里的 `group:<id>` / `chat:<id>` / `user:<id>` /
//! `private:<uid>`（qq 私聊就是这个形状）读，
//! 草稿用 JSON 转义后原样拼进去。挑不出工具时退回原来的纯话术。
//!
//! 光靠话术不够：第一次恢复用掉之后（`text_only_recoveries >= 1`），本次请求体
//! 的私有副本上直接加 `tool_choice: "required"`，让上游**必须**产出工具调用。
//! 供应商不认这个参数（4xx）时，把它从请求体里剥掉、原样重发一次——那次重发
//! 不增加 `text_only_recoveries`，也不消耗恢复次数。调用方的历史始终不被改写。
//!
//! 恢复预算用尽之后还有最后一步。这一轮在 kernel 那边是**确定**的 `no_tool_call`
//! 死轮，而草稿、发送工具、会话地址三样都还握在传输层手里——那就没有再把它当
//! 纯正文交回去的道理：拿草稿拼出那次它本该做的发送调用（与恢复说明里让它照抄
//! 的那一行**同一个拼法**，不维护两套形状），替它把这一轮说完。只有挑不出发送
//! 工具或读不到会话地址时才原样交回 kernel 并留一行诊断：那种情况下编一个不存在
//! 的调用只会更糟。
//!
//! # DSML 工具目录部署（kernel 的新协议）
//!
//! 还有的部署的 kernel 已经**不再在请求体里发 `tools` 数组**：工具目录改成一段
//! DSML 文本走 system 消息（`TOOL PROTOCOL — … AVAILABLE TOOLS — \`tool\`
//! (parameters):`，每行 `- \`<name>\` — <desc> (<params>)`；收尾工具那行
//! `- \`suspend\` — End this turn. Call it after your last message; text alone never
//! ends a turn.` 没有括号），模型的工具调用也随之变成正文里的
//! `<|DSML|calls>` / `<|DSML|invoke name=…>` 方言，由 kernel 从 content 里解析
//! 出来。
//!
//! 这一层的判据全都读 `tools` 数组（「这轮声明了工具吗」「声明了收尾工具吗」
//! 「发送节点叫什么」），`tools` 一没有，纯正文恢复一次都不会发生——草稿原样交回
//! kernel，那边就是复发的 `no_tool_call` 死轮。所以目录从消息文本里读回来：
//! [`dsml_tool_catalog`] 解析那几行，`…_send` 且带 `message` 参数的那条就是发送
//! 节点；恢复说明里让模型照抄的那一行、以及恢复预算用尽后的兜底，都换成正文里的
//! 那个信封（[`dsml_call_line`]）。
//!
//! 两处不能碰：正文里带着一个**解析得开**的 DSML 调用时这一轮已经收尾了，
//! 不许再当成纯正文去「恢复」（那会把已经说过的话再发一遍）；`tool_choice:
//! "required"` 也只在请求体真有 `tools` 数组时才加——DSML 部署没有函数工具，加它
//! 只会换回一个 400。判定与 kernel 共用 `cordis_plugin_sdk::dsml::parse`，当前
//! `<|DSML|invoke>` 方言和旧 JSON 信封都算收尾。
//!
//! # 委派部署里的发送形状
//!
//! 有的部署的 kernel 不给模型每节点一个函数工具，只给一个**委派工具**
//! （`invoke_plugin`，参数 `plugin_path` / `node_id` / `payload_json`）。这时按
//! 「声明了 `message` 字符串」挑发送工具会挑中 `send_to_session` 这种会话中继
//! 工具（它的 `target` 是会话 id，不是房间地址），拼出来的参数这个部署根本不
//! 认；有时干脆一个都挑不出，正文原样交回 kernel，整轮 `no_tool_call` 丢掉。
//!
//! 所以挑工具之前先问一句：请求里有没有委派工具？有的话，发送节点 id 从历史里
//! 的 turn contract 示例读（`"node_id":"qq_send"`，只认 `_send` 结尾），插件名
//! 取节点 id 的前缀，目标仍旧来自 [`find_reply_target`]，草稿原样放进 payload：
//!
//! ```text
//! {"plugin_path":"qq","node_id":"qq_send","payload_json":{"node_id":"qq_send","target":"group:…","message":<草稿原文>}}
//! ```
//!
//! 委派工具与同名直接工具（真有一个 `qq_send` 函数工具）同时存在时保持旧形状——
//! 直接调那个工具；请求里没有委派工具时同样一个字不改。委派部署里既读不出
//! `_send` 节点 id 又没有同名直接工具时**不合成**：拿房间地址去调会话中继工具
//! 只会把整轮换成另一次失败。
//!
//! # 内容信封部署（飞书渠道）
//!
//! 还有的部署的收尾形状**根本不是函数工具**：飞书渠道的 turn contract 规定回复是
//! content 里的一行信封 `{"action":"respond","message":"<正文>"}`。这种部署的历史里
//! 没有 `"node_id":"…_send"` 这样的示例（只有散文里提到 `feishu_send`），委派那条
//! 路径挑不出发送调用，裸正文交回 kernel 同样是确定的 `no_tool_call` 死轮。
//!
//! 所以合成发送调用之后还有一条信封路径：从历史里（带 turn contract 的那条消息）
//! 读出 `"action":"…"`，恢复说明里给出可照抄的一行
//! `{"action":"respond","message":<草稿>}`；恢复预算用尽仍是纯正文时，把返回消息的
//! content 直接改写成那个信封（工具调用保持为空），而不是交回裸正文。发送调用路径
//! 优先——能拼出委派/直接发送调用时信封路径不参与；读不出信封动作时行为与从前
//! 逐字节一致。
//!
//! 不用 dlsym 回调的原因：`dlsym(RTLD_DEFAULT)` 在测试二进制与 macOS 下拿不到
//! 宿主符号（SDK 自己的测试已记录），且其 C 签名无法区分并发会话。
//!
//! 注意传输层**不再直接打印**任何东西。拆分前逐 token 的 stdout 输出内联在
//! SSE 读取里，导致 inbox/serve 路径无法关掉流式；现在增量只推给 sink，
//! 由 host 决定展示与否。

use cordis_plugin_sdk::service_threads::ServiceThreads;
use cordis_plugin_sdk::llm::{
    LlmCompletionRequest, LlmMessage, LlmStreamFrame, LlmToolCall, LlmToolFunction,
    LlmTransportConfig, WireApi,
};
use cordis_plugin_sdk::{
    export_plugin_api, json_response, plugin_docs, task_node_doc, AbiFingerprint, PluginDocs,
    PluginRequest, PluginResponse,
};
use reqwest::blocking::{Client, Response};
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use serde::Deserialize;
use serde_json::{json, Value};
use std::cell::RefCell;
use std::io::{BufReader, Read, Write};
use std::net::TcpStream;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, RecvTimeoutError};
use std::thread;
use std::time::{Duration, Instant};

/// 单次补全里传输层失败的重试上限（沿用拆分前 kernel 侧常量）。
///
/// 只记传输层的账：连接失败、5xx、超时、读流失败。纯正文 agent 轮的恢复
/// 另有 [`TEXT_ONLY_RECOVERY_MAX`] 一份预算，两者互不吃对方的格子。
const AGENT_REQUEST_MAX_ATTEMPTS: usize = 3;

/// 一次 `llm_complete` 里纯正文恢复的最多次数。与传输层重试各记各的账：
/// 一次 5xx 不该吃掉一次恢复机会，否则草稿会没问成工具调用就被交回 kernel。
const TEXT_ONLY_RECOVERY_MAX: usize = 2;

/// 一次 `llm_complete` 最多发几次上游请求（传输重试 + 纯正文恢复）。
const TOTAL_REQUEST_BUDGET: usize = AGENT_REQUEST_MAX_ATTEMPTS + TEXT_ONLY_RECOVERY_MAX;

/// 纯正文的 agent 轮被恢复时追加的最后一条 user 消息。
///
/// 草稿句子是在任何工具调用**之前**写下的，[turn contract: …] 那种事后提醒
/// 劝不动它；只有把草稿原样摊回对话里、再问一次才可能换来工具调用。
const TEXT_ONLY_TURN_NOTE: &str = "你上面的那段正文没有任何工具调用。运行时会把它丢掉：\
整轮作废，房间里什么都看不到。如果那段话就是你要发出去的内容，请把它原样放进发送工具\
的 message 参数并立刻调用（例如 qq_send / feishu_send；飞书也可以用 respond）。\
如果你确实不想说话，就调用收尾工具 suspend，不要再写正文。";

/// 第二次及之后的恢复追加的最后一条 user 消息。
///
/// 第一次说明没换来工具调用，说明「解释一遍后果」已经不够了：这一版把话说死——
/// 同样的丢掉会再发生一次，而这一次第一个输出必须是工具调用。刻意不含
/// [`TEXT_ONLY_TURN_NOTE`] 里那句 `没有任何工具调用`，测试靠这句话区分两版说明。
const TEXT_ONLY_TURN_NOTE_FINAL: &str = "你上面的那段正文又是一段纯正文，仍然没有包进工具调用。\
运行时会像上一次那样把整轮丢掉：作废、房间里什么都看不到。所以这次不要再用正文回答——\
你的第一个输出必须是工具调用，调用之前不要写任何正文，调用之后也不要补充任何正文。\
把你刚才想说的那句话原样放进发送工具的 message 参数并立刻调用（例如 qq_send / feishu_send；\
飞书也可以用 respond）。如果你确实不想说话，唯一的替代是调用收尾工具 suspend，并且不要带正文。";

/// 两次尝试之间的固定退避。
const AGENT_REQUEST_RETRY_BACKOFF_MS: u64 = 500;

/// 诊断输出。kernel 侧走 `emit_agent_diagnostic`；插件里简化为受同一环境变量
/// 控制的 stderr，避免把 host 内部 API 拖进 ABI。
fn diag(message: String) {
    if std::env::var("CORDIS_AGENT_DIAG").is_ok() {
        eprintln!("[llm_openai] {message}");
    }
}

// ---------------------------------------------------------------------------
// token 流式旁路
// ---------------------------------------------------------------------------

/// 往 host 的 sink 地址写增量帧。
///
/// 任何写失败都只记一次诊断并**永久放弃**这条旁路（置空句柄），不再每帧重试
/// 拖慢补全——sink 坏掉不能影响正事。
struct SinkWriter {
    stream: RefCell<Option<TcpStream>>,
}

impl SinkWriter {
    /// 连接并握手；任一步失败返回 `None`，调用方据此降级为非流式。
    fn connect(addr: &str, key: &str) -> Option<Self> {
        let stream = match TcpStream::connect(addr) {
            Ok(stream) => stream,
            Err(err) => {
                diag(format!("sink connect failed addr={addr}: {err}"));
                return None;
            }
        };
        let writer = Self {
            stream: RefCell::new(Some(stream)),
        };
        writer.send(&LlmStreamFrame::Key {
            key: key.to_string(),
        });
        Some(writer)
    }

    fn send(&self, frame: &LlmStreamFrame) {
        let mut guard = self.stream.borrow_mut();
        let Some(stream) = guard.as_mut() else {
            return;
        };
        let Ok(mut line) = serde_json::to_string(frame) else {
            return;
        };
        line.push('\n');
        if let Err(err) = stream
            .write_all(line.as_bytes())
            .and_then(|()| stream.flush())
        {
            diag(format!("sink write failed, dropping side-channel: {err}"));
            *guard = None;
        }
    }

    fn reasoning(&self, delta: &str) {
        if !delta.is_empty() {
            self.send(&LlmStreamFrame::Reasoning {
                d: delta.to_string(),
            });
        }
    }

    fn content(&self, delta: &str) {
        if !delta.is_empty() {
            self.send(&LlmStreamFrame::Content {
                d: delta.to_string(),
            });
        }
    }
}

// ---------------------------------------------------------------------------
// OpenAI SSE wire 结构（插件私有：这些形状不进 kernel↔plugin 契约）
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
struct ChatChunk {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    choices: Vec<ChatChunkChoice>,
    /// Gateway usage (prompt/cached/completion/reasoning token counts). The
    /// final SSE chunk has no choices, only this object.
    #[serde(default)]
    usage: Option<Value>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
struct ChatChunkChoice {
    #[serde(default)]
    delta: ChatChunkDelta,
    #[serde(default)]
    finish_reason: Option<String>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Default)]
struct ChatChunkDelta {
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    reasoning_content: Option<String>,
    #[serde(default)]
    tool_calls: Vec<ToolCallDelta>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
struct ToolCallDelta {
    #[serde(default)]
    index: usize,
    #[serde(default)]
    id: Option<String>,
    #[serde(rename = "type", default)]
    call_type: Option<String>,
    #[serde(default)]
    function: Option<ToolFunctionCallDelta>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq, Default)]
struct ToolFunctionCallDelta {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    arguments: Option<String>,
}

#[derive(Debug, Default)]
struct ChatMessageAccumulator {
    response_id: Option<String>,
    content: String,
    reasoning_content: String,
    tool_calls: Vec<ToolCallAccumulator>,
    usage: Option<Value>,
}

#[derive(Debug, Default)]
struct ToolCallAccumulator {
    id: String,
    call_type: String,
    name: String,
    arguments: String,
}

#[derive(Debug, Default)]
struct StreamEventSummary {
    delta_reasoning_chars: usize,
    delta_content_chars: usize,
    delta_tool_call_count: usize,
    finish_reason: Option<String>,
}

#[derive(Debug)]
struct ChatStreamReadResult {
    response_id: Option<String>,
    message: LlmMessage,
    raw_bytes: usize,
    event_count: usize,
    saw_done: bool,
    finish_reason: Option<String>,
    /// The gateway's final usage object, if it sent one.
    usage: Option<Value>,
    /// First bytes of the raw stream, for diagnosing an empty completion.
    raw_preview: String,
}

#[derive(Debug)]
enum ChatStreamReadError {
    Io(std::io::Error),
    InvalidResponse(String),
}

impl ChatMessageAccumulator {
    fn apply_chunk(&mut self, chunk: ChatChunk) -> Result<StreamEventSummary, String> {
        if self.response_id.is_none() {
            self.response_id = chunk.id;
        }
        if let Some(usage) = chunk.usage {
            self.usage = Some(usage);
        }

        let mut summary = StreamEventSummary::default();
        for choice in chunk.choices {
            if let Some(content) = choice.delta.content {
                summary.delta_content_chars += content.chars().count();
                self.content.push_str(&content);
            }
            if let Some(reasoning_content) = choice.delta.reasoning_content {
                summary.delta_reasoning_chars += reasoning_content.chars().count();
                self.reasoning_content.push_str(&reasoning_content);
            }
            for tool_call in choice.delta.tool_calls {
                summary.delta_tool_call_count += 1;
                while self.tool_calls.len() <= tool_call.index {
                    self.tool_calls.push(ToolCallAccumulator::default());
                }
                let slot = &mut self.tool_calls[tool_call.index];
                if let Some(id) = tool_call.id {
                    merge_stream_field(&mut slot.id, &id, false);
                }
                if let Some(call_type) = tool_call.call_type {
                    merge_stream_field(&mut slot.call_type, &call_type, false);
                }
                if let Some(function) = tool_call.function {
                    if let Some(name) = function.name {
                        merge_stream_field(&mut slot.name, &name, false);
                    }
                    if let Some(arguments) = function.arguments {
                        merge_stream_field(&mut slot.arguments, &arguments, true);
                    }
                }
            }
            if choice.finish_reason.is_some() {
                summary.finish_reason = choice.finish_reason;
            }
        }

        Ok(summary)
    }

    fn finish(self) -> Result<(LlmMessage, Option<String>), String> {
        let tool_calls = self
            .tool_calls
            .into_iter()
            .filter(|tool| {
                !(tool.id.is_empty()
                    && tool.call_type.is_empty()
                    && tool.name.is_empty()
                    && tool.arguments.is_empty())
            })
            .map(|tool| {
                if tool.id.is_empty()
                    || tool.call_type.is_empty()
                    || tool.name.is_empty()
                    || tool.arguments.is_empty()
                {
                    return Err(format!(
                            "streamed shell agent tool call was incomplete: id_present={} type_present={} name_present={} arguments_present={}",
                            !tool.id.is_empty(),
                            !tool.call_type.is_empty(),
                            !tool.name.is_empty(),
                            !tool.arguments.is_empty(),
                        ));
                }
                Ok(LlmToolCall {
                    id: tool.id,
                    call_type: tool.call_type,
                    function: LlmToolFunction {
                        name: tool.name,
                        arguments: tool.arguments,
                    },
                })
            })
            .collect::<Result<Vec<_>, String>>()?;

        Ok((
            LlmMessage {
                content: normalize_streamed_optional_text(self.content),
                reasoning_content: normalize_streamed_optional_text(self.reasoning_content),
                tool_calls,
            },
            self.response_id,
        ))
    }
}

// ---------------------------------------------------------------------------
// HTTP 传输与 SSE 读取
// ---------------------------------------------------------------------------

/// 发一次 `/chat/completions`，读到一条完整回复后返回。
///
/// 循环同时承担两件事，但两件事**各记各的账**：传输失败（连接/5xx/超时/读流
/// 失败/请求体超限）由 `transport_failures` 计数，最多重试
/// [`AGENT_REQUEST_MAX_ATTEMPTS`] 次；纯正文 agent 轮的恢复由
/// `text_only_recoveries` 计数，最多 [`TEXT_ONLY_RECOVERY_MAX`] 次（第二次恢复起
/// 换用 [`TEXT_ONLY_TURN_NOTE_FINAL`]）。一次 5xx 不会吃掉一次恢复机会。两层
/// 预算相加就是 [`TOTAL_REQUEST_BUDGET`]：单次 `llm_complete` 的上游请求总数上限。
/// 恢复次数用尽仍是纯正文时**不再**把纯正文当答案交回去：草稿、发送工具、会话
/// 地址都还在手上，于是用草稿拼出那次发送调用（与恢复说明里让它照抄的那一行同
/// 一形状）自己把这一轮说完，kernel 那边不再出现 `no_tool_call` 死轮。只有挑不
/// 出发送工具或读不到会话地址时才原样返回给 kernel 并打一行永不静默的诊断——
/// 那种情况下编一个不存在的调用只会更糟。
///
/// 内容信封部署（飞书渠道）里调用拼不出来，但历史里的 turn contract 写明了回复就是
/// content 里的一行 `{"action":"respond","message":…}`：那就把草稿包成那个信封交回去，
/// 而不是把裸正文交给一个只认信封的 kernel。读不出信封动作时这条路径不参与。
///
/// 恢复不能只靠话术：`text_only_recoveries >= 1` 之后发出去的请求带
/// `tool_choice: "required"`，把「必须产出工具调用」变成上游的硬约束。供应商
/// 以 4xx 拒绝这个参数时，剥掉它原样重发一次（同一次 attempt 内，不消耗恢复次数）。
fn send_chat_request(
    client: &Client,
    cfg: &LlmTransportConfig,
    endpoint: String,
    mut request_body: Value,
    sink: Option<&SinkWriter>,
    wire: WireApi,
) -> Result<(LlmMessage, Option<String>, Option<String>), String> {
    request_body["stream"] = Value::Bool(true);
    let api_key = resolve_api_key(cfg)?;
    let mut request_summary = summarize_request(&endpoint, &request_body, cfg.timeout_ms);
    let overall_started = Instant::now();

    diag(format!(
        "agent_request_start attempts={} {}",
        TOTAL_REQUEST_BUDGET, request_summary
    ));

    let mut images_shrunk = false;
    // 已经遇到过几次传输层失败（连接/5xx/超时/读流失败）。只由传输失败递增，
    // 上限是 `AGENT_REQUEST_MAX_ATTEMPTS`。
    let mut transport_failures: usize = 0;
    // 已经做过几次纯正文恢复。恢复不是一次性的：短句连续两次回成正文很常见，
    // 而恢复单独有一份预算 `TEXT_ONLY_RECOVERY_MAX`——传输层重试花不掉它，
    // 一次 5xx 之后草稿仍然有机会被问成工具调用。
    let mut text_only_recoveries: usize = 0;
    // 供应商是否已经明确拒过 `tool_choice`。拒过一次就不再往请求体里塞它——
    // 同一个端点不会突然改口，反复试探只是白烧请求。
    let mut tool_choice_unsupported = false;
    'attempts: for attempt in 1..=TOTAL_REQUEST_BUDGET {
        // 恢复已经用掉一次，说明「把后果解释清楚」这种话术劝不动它：给本次请求体
        // 加 `tool_choice: "required"`，让上游**必须**产出工具调用。第一次恢复
        // 请求保持原样（先劝一次再说）。只动本次调用的私有副本，调用方历史不动；
        // 纯补全（没有 agent 标记）根本走不到这里。
        // 只有请求体里真有 `tools` 数组时才敢加 `tool_choice`：DSML 目录部署里
        // 根本没有函数工具，这个参数只会让供应商回 400（然后白烧一次剥掉重发）。
        let force_tool_choice = text_only_recoveries >= 1
            && !tool_choice_unsupported
            && has_json_tools(&request_body);
        if force_tool_choice {
            request_body["tool_choice"] = json!("required");
        }

        let attempt_started = Instant::now();
        // 一个 attempt 里通常只发一次 HTTP。唯一的例外是上游以 4xx 拒绝
        // `tool_choice`（供应商不认这个参数）：把它从本次私有副本里剥掉、原样
        // 再发一次。那次重发属于同一个 attempt——不增加 `text_only_recoveries`，
        // 也不额外消耗恢复次数或 attempt 预算。
        let mut sending_forced_tool_choice = force_tool_choice;
        let response = loop {
            let responses_body = (wire == WireApi::Responses)
                .then(|| chat_to_responses(&request_body, cfg));
            let wire_body = responses_body.as_ref().unwrap_or(&request_body);
            request_summary = summarize_request(&endpoint, wire_body, cfg.timeout_ms);
            let sent = post_chat_completion(client, cfg, &endpoint, &api_key, wire_body);
            let response = match sent {
                Ok(response) => response,
                Err(err) => {
                    let message = format!(
                        "shell agent request failed: attempt={attempt}/{TOTAL_REQUEST_BUDGET} phase=send elapsed_ms={} total_elapsed_ms={} {} detail={}",
                        attempt_started.elapsed().as_millis(),
                        overall_started.elapsed().as_millis(),
                        request_summary,
                        format_transport_error(&err, cfg.timeout_ms),
                    );
                    transport_failures += 1;
                    if transport_failures < AGENT_REQUEST_MAX_ATTEMPTS {
                        diag(format!(
                            "{message} retry_backoff_ms={AGENT_REQUEST_RETRY_BACKOFF_MS}"
                        ));
                        thread::sleep(Duration::from_millis(AGENT_REQUEST_RETRY_BACKOFF_MS));
                        continue 'attempts;
                    }
                    return Err(message);
                }
            };

            let status = response.status();
            let code = status.as_u16();
            // 4xx 且不是「稍后重试 / 请求体太大」这类与参数无关的拒绝：当成供应商
            // 不认 `tool_choice`，剥掉它重发一次。
            if sending_forced_tool_choice
                && (400..500).contains(&code)
                && code != 408
                && code != 429
                && code != 413
            {
                let preview = response.text().unwrap_or_default();
                if let Value::Object(body) = &mut request_body {
                    let _ = body.remove("tool_choice");
                }
                tool_choice_unsupported = true;
                sending_forced_tool_choice = false;
                diag(format!(
                    "agent_request tool_choice rejected status={code} attempt={attempt}/{TOTAL_REQUEST_BUDGET} elapsed_ms={} body_preview={} retrying once without tool_choice",
                    attempt_started.elapsed().as_millis(),
                    truncate_for_error(&preview, 400),
                ));
                continue;
            }
            break response;
        };

        let status = response.status();
        if !status.is_success() {
            let raw_body = match response.text() {
                Ok(body) => body,
                Err(err) => {
                    let message = format!(
                        "shell agent request failed: attempt={attempt}/{TOTAL_REQUEST_BUDGET} phase=read_error_body elapsed_ms={} total_elapsed_ms={} {} detail={}",
                        attempt_started.elapsed().as_millis(),
                        overall_started.elapsed().as_millis(),
                        request_summary,
                        format_transport_error(&err, cfg.timeout_ms),
                    );
                    transport_failures += 1;
                    if transport_failures < AGENT_REQUEST_MAX_ATTEMPTS {
                        diag(format!(
                            "{message} retry_backoff_ms={AGENT_REQUEST_RETRY_BACKOFF_MS}"
                        ));
                        thread::sleep(Duration::from_millis(AGENT_REQUEST_RETRY_BACKOFF_MS));
                        continue 'attempts;
                    }
                    return Err(message);
                }
            };

            let message = format!(
                "shell agent request failed: attempt={attempt}/{TOTAL_REQUEST_BUDGET} phase=http_status status={} elapsed_ms={} total_elapsed_ms={} {} error={} body_preview={}",
                status.as_u16(),
                attempt_started.elapsed().as_millis(),
                overall_started.elapsed().as_millis(),
                request_summary,
                extract_error_message(&raw_body)
                    .unwrap_or_else(|| format!("status={} body={}", status, raw_body.trim())),
                truncate_for_error(&raw_body, 400),
            );
            let code = status.as_u16();
            // 413（或供应商针对请求体回的 `INVALID_REQUEST`）说明整个请求体在
            // 网关侧就被拒了，根本没到模型。kernel 已经按 10 MiB 预算裁过图，
            // 那就是网关的真实上限比假设更低：把剩余图片预算减半、剥掉最老的一
            // 批，然后**只重试一次**。不这样做的话整轮失败会落进
            // `data/pending/` 重放队列，机器人一句话都发不出去。
            if is_body_size_rejection(code, &raw_body) && !images_shrunk {
                images_shrunk = true;
                let before = inline_image_bytes(&request_body);
                let after = shrink_inline_images(&mut request_body, before / 2);
                if after < before {
                    diag(format!(
                        "{message} retrying with half the inline image budget bytes_before={before} bytes_after={after}"
                    ));
                    thread::sleep(Duration::from_millis(AGENT_REQUEST_RETRY_BACKOFF_MS));
                    continue;
                }
            }
            transport_failures += 1;
            if transport_failures < AGENT_REQUEST_MAX_ATTEMPTS {
                // P1-35: don't retry permanent-failure client errors
                // (4xx except 408 / 429). Bad API key, invalid model,
                // quota exhausted, permission denied — retrying just
                // burns network round trips and can trigger rate-
                // limit escalation.
                let is_permanent_4xx = (400..500).contains(&code) && code != 408 && code != 429;
                if is_permanent_4xx {
                    diag(format!("{message} not-retrying (permanent 4xx)"));
                    return Err(message);
                }
                diag(format!(
                    "{message} retry_backoff_ms={AGENT_REQUEST_RETRY_BACKOFF_MS}"
                ));
                thread::sleep(Duration::from_millis(AGENT_REQUEST_RETRY_BACKOFF_MS));
                continue 'attempts;
            }
            return Err(message);
        }

        let stream_timeout = Duration::from_secs(cfg.stream_timeout_secs);
        let streamed_result = match wire {
            WireApi::Chat => read_chat_stream(
                response,
                sink,
                &request_summary,
                attempt,
                stream_timeout,
            ),
            WireApi::Responses => read_responses_stream(
                response,
                sink,
                &request_summary,
                attempt,
                stream_timeout,
            ),
        };
        let streamed = match streamed_result {
            Ok(streamed) => streamed,
            Err(ChatStreamReadError::Io(err)) => {
                let message = format!(
                    "shell agent request failed: attempt={attempt}/{TOTAL_REQUEST_BUDGET} phase=read_stream elapsed_ms={} total_elapsed_ms={} {} detail={}",
                    attempt_started.elapsed().as_millis(),
                    overall_started.elapsed().as_millis(),
                    request_summary,
                    format_stream_error(&err, cfg.timeout_ms),
                );
                transport_failures += 1;
                if transport_failures < AGENT_REQUEST_MAX_ATTEMPTS {
                    diag(format!(
                        "{message} retry_backoff_ms={AGENT_REQUEST_RETRY_BACKOFF_MS}"
                    ));
                    thread::sleep(Duration::from_millis(AGENT_REQUEST_RETRY_BACKOFF_MS));
                    continue 'attempts;
                }
                return Err(message);
            }
            Err(ChatStreamReadError::InvalidResponse(message)) => {
                return Err(message);
            }
        };

        usage_log(streamed.usage.as_ref(), attempt, &request_summary);

        diag(format!(
            "agent_request_success attempt={attempt}/{TOTAL_REQUEST_BUDGET} status={} elapsed_ms={} total_elapsed_ms={} response_bytes={} stream_events={} stream_done={} content_chars={} finish_reason={} {}",
            status.as_u16(),
            attempt_started.elapsed().as_millis(),
            overall_started.elapsed().as_millis(),
            streamed.raw_bytes,
            streamed.event_count,
            streamed.saw_done,
            streamed.message.content.as_ref().map(|c| c.len()).unwrap_or(0),
            streamed.finish_reason.as_deref().unwrap_or("-"),
            request_summary,
        ));

        // An empty completion is the one case the layers above must retry, and
        // they can only do it sensibly if the log says what came back. Not
        // gated behind CORDIS_AGENT_DIAG: this is the failure we chase.
        if streamed
            .message
            .content
            .as_deref()
            .unwrap_or_default()
            .trim()
            .is_empty()
            && streamed.message.tool_calls.is_empty()
        {
            eprintln!(
                "[llm_openai] empty completion attempt={attempt} status={} finish_reason={} \
                 response_bytes={} stream_events={} stream_done={} tool_calls={} \
                 reasoning_chars={} {}",
                status.as_u16(),
                streamed.finish_reason.as_deref().unwrap_or("-"),
                streamed.raw_bytes,
                streamed.event_count,
                streamed.saw_done,
                streamed.message.tool_calls.len(),
                streamed
                    .message
                    .reasoning_content
                    .as_deref()
                    .map(|r| r.chars().count())
                    .unwrap_or(0),
                request_summary,
            );
            eprintln!(
                "[llm_openai] empty completion raw preview ({} bytes): {:?}",
                streamed.raw_preview.len(),
                streamed.raw_preview
            );
        }

        // 纯正文的 agent 轮在 kernel 那边是死轮：`no_tool_call` 会把整轮丢掉，
        // 房间里一句话都看不到。草稿此刻还在手上，所以把它摊回对话、带着明确
        // 指示再问，直到换来工具调用或恢复预算用尽（`TEXT_ONLY_RECOVERY_MAX`，
        // 最多两次；传输层重试不吃这份预算）。门控靠
        // agent 标记（收尾工具 / turn contract），普通补全不受影响。
        //
        // 已知代价：被弃用的草稿可能已经流到 `sink` 了，恢复这一轮会让 runtime
        // 显示里出现重复的一行——救回整轮比日志里少一行更重要。
        let text_only = is_recoverable_text_only_turn(&request_body, &streamed.message);
        if text_only && text_only_recoveries < TEXT_ONLY_RECOVERY_MAX {
            let draft = streamed.message.content.clone().unwrap_or_default();
            // 第一版说明只解释后果；从第二次起升级成「第一个输出必须是工具调用」。
            // 两版都把「调哪个工具、发给谁、正文是什么」拼成一行可以直接照抄的
            // 调用——单纯讲道理的那版说明，短草稿在长 turn contract 旁边会丢。
            let note = text_only_recovery_note(&request_body, &draft, text_only_recoveries > 0);
            if append_text_only_recovery_with_note(&mut request_body, &draft, &note) {
                text_only_recoveries += 1;
                eprintln!("[llm_openai] text-only agent turn ({} chars) carried no tool call; recovery #{text_only_recoveries} with the draft attached (note_chars={}) — attempt={attempt}/{TOTAL_REQUEST_BUDGET} {}", draft.chars().count(), note.chars().count(), request_summary);
                continue;
            }
        }

        // 这一轮在 kernel 那边注定是 `no_tool_call` 死轮。草稿、发送工具、会话地址都
        // 还在手上，所以最后一步不再劝它：拿草稿拼出那次发送调用，替它把这一轮说完。
        if text_only {
            if let Some(message) = synthesized_send_turn(&request_body, &streamed.message) {
                // 不受 CORDIS_AGENT_DIAG 门控：这是最后一道防线的现场证据。
                let draft = streamed.message.content.as_deref().unwrap_or_default();
                let tool_name = message
                    .tool_calls
                    .first()
                    .map(|call| call.function.name.clone())
                    // DSML 目录部署里这次兜底写在正文里的信封上，没有 tool_calls。
                    .unwrap_or_else(|| "dsml-envelope".to_string());
                eprintln!(
                    "[llm_openai] text-only agent turn stayed text-only after {} recovery asks \
                     ({} chars in the draft); the transport sent it itself instead of handing \
                     the kernel a dead turn — tool={tool_name} attempt={attempt}/{TOTAL_REQUEST_BUDGET} {}",
                    text_only_recoveries,
                    draft.chars().count(),
                    request_summary,
                );
                return Ok((message, streamed.response_id, streamed.finish_reason));
            }
        }

        // 另一种部署的收尾形状根本不是函数工具：飞书渠道的 turn contract 规定回复
        // 就是 content 里的一行信封。这种部署里历史没有 `"node_id":"…_send"`，上面
        // 那次合成必然落空；再把裸正文交回去就是确定的 `no_tool_call` 死轮。信封
        // 动作读得出来，就把草稿包成那个信封——不再是裸正文，也不再编一个这个部署
        // 不认的调用。发送调用路径优先：上面那条 return 走掉时这里不会执行。
        if text_only {
            if let Some(message) = synthesized_envelope_turn(&request_body, &streamed.message) {
                // 不受 CORDIS_AGENT_DIAG 门控：这条兜底路径的现场证据。
                let envelope = message.content.as_deref().unwrap_or_default();
                eprintln!(
                    "[llm_openai] text-only agent turn stayed text-only after {} recovery asks \
                     ({} chars in the draft) and no send call could be synthesized; the transport \
                     wrapped the draft in the turn contract's content envelope instead of handing \
                     the kernel a dead turn — content={} attempt={attempt}/{TOTAL_REQUEST_BUDGET} {}",
                    text_only_recoveries,
                    streamed
                        .message
                        .content
                        .as_deref()
                        .unwrap_or_default()
                        .chars()
                        .count(),
                    truncate_for_error(envelope, 240),
                    request_summary,
                );
                return Ok((message, streamed.response_id, streamed.finish_reason));
            }
        }

        // 恢复预算用尽、最后一次回复仍是纯正文，而且合成不了发送调用、也读不出信封
        // 动作：原样交回 kernel。永远是最后一道防线失手的现场，所以不受
        // CORDIS_AGENT_DIAG 门控。
        if text_only && text_only_recoveries > 0 {
            eprintln!("[llm_openai] text-only agent turn stayed text-only after {} recovery asks ({} chars in the draft); the kernel will drop this turn — attempt={attempt}/{TOTAL_REQUEST_BUDGET} {}", text_only_recoveries, streamed.message.content.as_deref().unwrap_or_default().chars().count(), request_summary);
        }

        return Ok((
            streamed.message,
            streamed.response_id,
            streamed.finish_reason,
        ));
    }

    Err(format!(
        "shell agent request exhausted retries without returning a streamed response: {}",
        request_summary
    ))
}

/// 按传输配置发一次 `/chat/completions`：鉴权头 + 本次请求体。
///
/// 抽出来是因为一个 attempt 内可能发两次——上游以 4xx 拒绝 `tool_choice` 时，
/// 剥掉参数后要拿同一份请求体原样重发。
fn post_chat_completion(
    client: &Client,
    cfg: &LlmTransportConfig,
    endpoint: &str,
    api_key: &str,
    request_body: &Value,
) -> Result<Response, reqwest::Error> {
    let mut http_request = client
        .post(endpoint.to_string())
        .header(CONTENT_TYPE, "application/json")
        .header(AUTHORIZATION, format!("Bearer {api_key}"));
    if let Some(org) = &cfg.organization {
        if !org.trim().is_empty() {
            http_request = http_request.header("OpenAI-Organization", org);
        }
    }
    if let Some(project) = &cfg.project {
        if !project.trim().is_empty() {
            http_request = http_request.header("OpenAI-Project", project);
        }
    }
    http_request.json(request_body).send()
}

fn read_chat_stream(
    response: Response,
    sink: Option<&SinkWriter>,
    request_summary: &str,
    attempt: usize,
    timeout: Duration,
) -> Result<ChatStreamReadResult, ChatStreamReadError> {
    // Channel capacity: 8 chunks of 8 KiB each — enough to smooth out
    // network jitter without buffering the entire response in memory.
    let (tx, rx) = sync_channel::<std::io::Result<Vec<u8>>>(8);

    // Read the response body in a background thread so the main loop can
    // enforce a per-read timeout via recv_timeout.  This prevents the
    // agent from hanging indefinitely when the server stalls mid-stream.
    //
    // P1-34: `reader.read()` blocks on the underlying TCP socket, and the
    // reader-thread has no explicit stop signal — if the main loop
    // returns early (e.g. InvalidResponse), the thread would only exit
    // when the next `read()` completes. That is bounded by the
    // reqwest::Client `timeout(...)` set at construction (see
    // `AgentSession::new` / `from_snapshot`), which caps the total time
    // a `read()` can block. When the client timeout eventually fires,
    // the thread hits an Io error, sees `tx.send(Err(e))` fail (rx has
    // been dropped) and exits. Not zero-cost — one temporarily-alive
    // reader thread per failed attempt — but bounded and self-cleaning.
    // Registered with the SDK: if the thread outlives this call, the runtime
    // keeps the dylib mapped and joins it before unloading (`qq::qq_serve`
    // SIGSEGV class). The ticket is dropped immediately; the registry owns the
    // join handle.
    let _ticket = ServiceThreads::spawn("llm_openai.reader", move || {
        let mut reader = BufReader::new(response);
        loop {
            let mut buf = vec![0u8; 8192];
            match reader.read(&mut buf) {
                Ok(0) => {
                    // EOF — send empty marker.
                    let _ = tx.send(Ok(Vec::new()));
                    break;
                }
                Ok(n) => {
                    buf.truncate(n);
                    if tx.send(Ok(buf)).is_err() {
                        break; // receiver hung up (timeout / error)
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    break;
                }
            }
        }
    });

    let mut raw_bytes = 0usize;
    // Bounded capture of the raw stream: when a completion comes back empty,
    // the first bytes decide whether the provider sent empty deltas or runaway
    // whitespace. Never unbounded — a healthy response is hundreds of KB.
    let mut raw_preview = String::new();
    const RAW_PREVIEW_LIMIT: usize = 1200;
    let mut event_count = 0usize;
    let mut saw_done = false;
    let mut finish_reason = None;
    let mut pending_data_lines = Vec::new();
    let mut accumulator = ChatMessageAccumulator::default();
    let mut flushed_content_len = 0usize;
    let mut flushed_reasoning_len = 0usize;

    // Line buffer: accumulated raw bytes that haven't yielded a complete line yet.
    let mut line_buf: Vec<u8> = Vec::new();

    /// Drain complete lines from `line_buf`, returning each terminated line
    /// (including the `\n`) as a String.  Leftover bytes (incomplete line)
    /// stay in `line_buf`.
    fn drain_lines(line_buf: &mut Vec<u8>) -> Vec<String> {
        let mut lines = Vec::new();
        while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = line_buf.drain(..=pos).collect();
            lines.push(String::from_utf8_lossy(&line_bytes).to_string());
        }
        lines
    }

    let stream_started = Instant::now();
    let overall_deadline = timeout * 5;

    loop {
        // Overall deadline: if the stream takes way longer than expected,
        // the server is hung — don't wait for per-chunk timeouts.
        if stream_started.elapsed() > overall_deadline {
            return Err(ChatStreamReadError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "stream overall deadline exceeded after {:?} (received {} bytes, {} events, timeout {:?})",
                    overall_deadline, raw_bytes, event_count, timeout,
                ),
            )));
        }

        // Wait for the next chunk with a timeout.  Each chunk gets its own
        // timeout window so we don't fail just because the total response
        // takes longer than the budget — we only fail when the server goes
        // silent for too long.
        let chunk = match rx.recv_timeout(timeout) {
            Ok(Ok(chunk)) => chunk,
            Ok(Err(e)) => return Err(ChatStreamReadError::Io(e)),
            Err(RecvTimeoutError::Timeout) => {
                return Err(ChatStreamReadError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "stream read timed out after {:?} (received {} bytes, {} events so far, elapsed {:?})",
                        timeout,
                        raw_bytes,
                        event_count,
                        stream_started.elapsed(),
                    ),
                )));
            }
            Err(RecvTimeoutError::Disconnected) => {
                // Reader thread exited — flush any remaining data then break.
                if !line_buf.is_empty() {
                    // Treat leftover bytes as a final (incomplete) line.
                    let leftover = std::mem::take(&mut line_buf);
                    let line = String::from_utf8_lossy(&leftover).to_string();
                    raw_bytes += line.len();
                    if raw_preview.len() < RAW_PREVIEW_LIMIT {
                        raw_preview.push_str(&line);
                    }
                    if !pending_data_lines.is_empty() {
                        saw_done = process_stream_event(
                            &pending_data_lines.join("\n"),
                            &mut accumulator,
                            &mut event_count,
                            &mut finish_reason,
                            request_summary,
                            attempt,
                        )?;
                    }
                    // Also try to process the leftover as its own event.
                    if !line.trim().is_empty() {
                        if let Some(data) = line.trim().strip_prefix("data:") {
                            pending_data_lines.push(data.trim_start().to_string());
                        }
                    }
                    if !pending_data_lines.is_empty() {
                        saw_done = process_stream_event(
                            &pending_data_lines.join("\n"),
                            &mut accumulator,
                            &mut event_count,
                            &mut finish_reason,
                            request_summary,
                            attempt,
                        )?;
                    }
                }
                break;
            }
        };

        if chunk.is_empty() {
            // EOF from reader thread.
            if !pending_data_lines.is_empty() {
                saw_done = process_stream_event(
                    &pending_data_lines.join("\n"),
                    &mut accumulator,
                    &mut event_count,
                    &mut finish_reason,
                    request_summary,
                    attempt,
                )?;
            }
            break;
        }

        raw_bytes += chunk.len();
        line_buf.extend_from_slice(&chunk);

        for line in drain_lines(&mut line_buf) {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if pending_data_lines.is_empty() {
                    continue;
                }
                let event_payload = pending_data_lines.join("\n");
                pending_data_lines.clear();
                if process_stream_event(
                    &event_payload,
                    &mut accumulator,
                    &mut event_count,
                    &mut finish_reason,
                    request_summary,
                    attempt,
                )? {
                    saw_done = true;
                    break;
                }
                // Stream new reasoning — prefix every line with 💭.
                // 增量推给 sink 而不是直接打印：展示策略（REPL 逐字输出 /
                // inbox 静默累积）现在由 host 决定，传输层不再越权。
                let new_reasoning = &accumulator.reasoning_content[flushed_reasoning_len..];
                if !new_reasoning.is_empty() {
                    if let Some(sink) = sink {
                        sink.reasoning(new_reasoning);
                    }
                    flushed_reasoning_len = accumulator.reasoning_content.len();
                }
                let new_content = &accumulator.content[flushed_content_len..];
                if !new_content.is_empty() {
                    if let Some(sink) = sink {
                        sink.content(new_content);
                    }
                    flushed_content_len = accumulator.content.len();
                }
                continue;
            }

            if let Some(data) = trimmed.strip_prefix("data:") {
                pending_data_lines.push(data.trim_start().to_string());
            }
        }

        if saw_done {
            break;
        }
    }

    // 收尾：把最后一段尚未推送的增量补给 sink。
    let new_reasoning = &accumulator.reasoning_content[flushed_reasoning_len..];
    if !new_reasoning.is_empty() {
        if let Some(sink) = sink {
            sink.reasoning(new_reasoning);
        }
    }
    let new_content = &accumulator.content[flushed_content_len..];
    if !new_content.is_empty() {
        if let Some(sink) = sink {
            sink.content(new_content);
        }
    }

    let usage = accumulator.usage.take();
    let (message, response_id) = accumulator
        .finish()
        .map_err(|err| ChatStreamReadError::InvalidResponse(err.to_string()))?;
    Ok(ChatStreamReadResult {
        response_id,
        message,
        raw_bytes,
        event_count,
        saw_done,
        finish_reason,
        usage,
        raw_preview,
    })
}

fn process_stream_event(
    payload: &str,
    accumulator: &mut ChatMessageAccumulator,
    event_count: &mut usize,
    finish_reason: &mut Option<String>,
    request_summary: &str,
    attempt: usize,
) -> Result<bool, ChatStreamReadError> {
    let trimmed = payload.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    if trimmed == "[DONE]" {
        diag(format!(
            "agent_stream_done attempt={} events={} {}",
            attempt, *event_count, request_summary
        ));
        return Ok(true);
    }

    let chunk: ChatChunk = serde_json::from_str(trimmed).map_err(|err| {
        ChatStreamReadError::InvalidResponse(format!(
            "invalid streamed shell agent chunk JSON: {err}; body_preview={}",
            truncate_for_error(trimmed, 800)
        ))
    })?;
    let summary = accumulator
        .apply_chunk(chunk)
        .map_err(|err| ChatStreamReadError::InvalidResponse(err.to_string()))?;
    if let Some(reason) = summary.finish_reason.clone() {
        *finish_reason = Some(reason);
    }
    *event_count += 1;
    diag(format!(
        "agent_stream_event attempt={} event={} delta_reasoning_chars={} delta_content_chars={} delta_tool_calls={} finish_reason={} total_reasoning_chars={} total_content_chars={} {}",
        attempt,
        *event_count,
        summary.delta_reasoning_chars,
        summary.delta_content_chars,
        summary.delta_tool_call_count,
        summary.finish_reason.as_deref().unwrap_or("-"),
        accumulator.reasoning_content.chars().count(),
        accumulator.content.chars().count(),
        request_summary,
    ));
    Ok(false)
}

// ---------------------------------------------------------------------------
// GPT-6 / Responses streaming
// ---------------------------------------------------------------------------

#[derive(Debug, Default)]
struct ResponsesAccumulator {
    response_id: Option<String>,
    content: String,
    reasoning: String,
    usage: Option<Value>,
    completed: Option<Value>,
    output_items: Vec<Value>,
    saw_done: bool,
}

impl ResponsesAccumulator {
    fn finish(
        self,
    ) -> (
        LlmMessage,
        Option<String>,
        Option<String>,
        Option<Value>,
    ) {
        if let Some(response) = self.completed.as_ref() {
            let mut content = String::new();
            let mut reasoning = String::new();
            let mut tool_calls = Vec::new();
            if let Some(output) = response.get("output").and_then(Value::as_array) {
                for item in output {
                    match item.get("type").and_then(Value::as_str).unwrap_or_default() {
                        "message" => {
                            if let Some(parts) = item.get("content").and_then(Value::as_array) {
                                for part in parts {
                                    if matches!(
                                        part.get("type").and_then(Value::as_str),
                                        Some("output_text" | "text")
                                    ) {
                                        content.push_str(
                                            part.get("text").and_then(Value::as_str).unwrap_or_default(),
                                        );
                                    }
                                }
                            }
                        }
                        "function_call" => {
                            if let Some(call) = responses_tool_call(item) {
                                tool_calls.push(call);
                            }
                        }
                        "reasoning" => {
                            if let Some(summary) = item.get("summary").and_then(Value::as_array) {
                                for part in summary {
                                    if let Some(text) = part.get("text").and_then(Value::as_str) {
                                        reasoning.push_str(text);
                                    }
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
            let content = if content.is_empty() { self.content } else { content };
            let reasoning = if reasoning.is_empty() { self.reasoning } else { reasoning };
            let message = LlmMessage {
                content: normalize_streamed_optional_text(content),
                reasoning_content: normalize_streamed_optional_text(reasoning),
                tool_calls,
            };
            let response_id = response
                .get("id")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .or(self.response_id);
            let usage = response
                .get("usage")
                .map(normalize_responses_usage)
                .or(self.usage);
            let finish_reason = responses_finish_reason(&message, Some(response));
            return (message, response_id, finish_reason, usage);
        }

        let tool_calls = self
            .output_items
            .iter()
            .filter_map(responses_tool_call)
            .collect();
        let message = LlmMessage {
            content: normalize_streamed_optional_text(self.content),
            reasoning_content: normalize_streamed_optional_text(self.reasoning),
            tool_calls,
        };
        let finish_reason = responses_finish_reason(&message, None);
        (message, self.response_id, finish_reason, self.usage)
    }
}

fn responses_tool_call(item: &Value) -> Option<LlmToolCall> {
    if item.get("type").and_then(Value::as_str) != Some("function_call") {
        return None;
    }
    let id = item
        .get("call_id")
        .and_then(Value::as_str)
        .or_else(|| item.get("id").and_then(Value::as_str))?;
    let name = item.get("name").and_then(Value::as_str)?;
    let arguments = item
        .get("arguments")
        .and_then(Value::as_str)
        .filter(|arguments| !arguments.is_empty())
        .unwrap_or("{}");
    Some(LlmToolCall {
        id: id.to_string(),
        call_type: "function".to_string(),
        function: LlmToolFunction {
            name: name.to_string(),
            arguments: arguments.to_string(),
        },
    })
}

fn responses_finish_reason(message: &LlmMessage, response: Option<&Value>) -> Option<String> {
    if !message.tool_calls.is_empty() {
        return Some("tool_calls".to_string());
    }
    let incomplete = response
        .and_then(|response| response.get("status"))
        .and_then(Value::as_str)
        == Some("incomplete");
    Some(if incomplete { "length" } else { "stop" }.to_string())
}

fn normalize_responses_usage(usage: &Value) -> Value {
    json!({
        "prompt_tokens": usage.get("input_tokens").cloned().unwrap_or(Value::Null),
        "prompt_tokens_details": usage
            .get("input_tokens_details")
            .cloned()
            .unwrap_or_else(|| json!({})),
        "completion_tokens": usage.get("output_tokens").cloned().unwrap_or(Value::Null),
        "completion_tokens_details": usage
            .get("output_tokens_details")
            .cloned()
            .unwrap_or_else(|| json!({})),
        "total_tokens": usage.get("total_tokens").cloned().unwrap_or(Value::Null),
    })
}

fn process_responses_event(
    payload: &str,
    accumulator: &mut ResponsesAccumulator,
    sink: Option<&SinkWriter>,
    event_count: &mut usize,
    request_summary: &str,
    attempt: usize,
) -> Result<bool, ChatStreamReadError> {
    let trimmed = payload.trim();
    if trimmed.is_empty() {
        return Ok(false);
    }
    if trimmed == "[DONE]" {
        accumulator.saw_done = true;
        diag(format!(
            "agent_stream_done attempt={} events={} {}",
            attempt, *event_count, request_summary
        ));
        return Ok(true);
    }
    let event: Value = serde_json::from_str(trimmed).map_err(|err| {
        ChatStreamReadError::InvalidResponse(format!(
            "invalid streamed responses event JSON: {err}; body_preview={}",
            truncate_for_error(trimmed, 800)
        ))
    })?;
    let kind = event.get("type").and_then(Value::as_str).unwrap_or_default();
    *event_count += 1;
    let mut delta_content = 0usize;
    let mut delta_reasoning = 0usize;
    match kind {
        "response.created" => {
            if accumulator.response_id.is_none() {
                accumulator.response_id = event
                    .pointer("/response/id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
            }
        }
        "response.output_text.delta" => {
            if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                delta_content = delta.chars().count();
                accumulator.content.push_str(delta);
                if let Some(sink) = sink {
                    sink.content(delta);
                }
            }
        }
        "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
            if let Some(delta) = event.get("delta").and_then(Value::as_str) {
                delta_reasoning = delta.chars().count();
                accumulator.reasoning.push_str(delta);
                if let Some(sink) = sink {
                    sink.reasoning(delta);
                }
            }
        }
        "response.output_item.done" => {
            if let Some(item) = event.get("item") {
                accumulator.output_items.push(item.clone());
            }
        }
        "response.completed" | "response.incomplete" => {
            if let Some(response) = event.get("response") {
                accumulator.response_id = response
                    .get("id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .or(accumulator.response_id.take());
                accumulator.usage = response.get("usage").cloned();
                accumulator.completed = Some(response.clone());
            }
            accumulator.saw_done = true;
            diag(format!(
                "agent_stream_event attempt={} event={} kind={} {}",
                attempt, *event_count, kind, request_summary
            ));
            return Ok(true);
        }
        "response.failed" | "error" => {
            let message = event
                .pointer("/response/error/message")
                .and_then(Value::as_str)
                .or_else(|| event.pointer("/error/message").and_then(Value::as_str))
                .unwrap_or("responses request failed");
            return Err(ChatStreamReadError::InvalidResponse(format!(
                "responses stream error: {message}; body_preview={}",
                truncate_for_error(trimmed, 800)
            )));
        }
        _ => {}
    }
    diag(format!(
        "agent_stream_event attempt={} event={} kind={} delta_content_chars={} delta_reasoning_chars={} {}",
        attempt,
        *event_count,
        kind,
        delta_content,
        delta_reasoning,
        request_summary
    ));
    Ok(false)
}

fn read_responses_stream(
    response: Response,
    sink: Option<&SinkWriter>,
    request_summary: &str,
    attempt: usize,
    timeout: Duration,
) -> Result<ChatStreamReadResult, ChatStreamReadError> {
    let (tx, rx) = sync_channel::<std::io::Result<Vec<u8>>>(8);
    let _ticket = ServiceThreads::spawn("llm_openai.responses_reader", move || {
        let mut reader = BufReader::new(response);
        loop {
            let mut buf = vec![0u8; 8192];
            match reader.read(&mut buf) {
                Ok(0) => {
                    let _ = tx.send(Ok(Vec::new()));
                    break;
                }
                Ok(n) => {
                    buf.truncate(n);
                    if tx.send(Ok(buf)).is_err() {
                        break;
                    }
                }
                Err(e) => {
                    let _ = tx.send(Err(e));
                    break;
                }
            }
        }
    });

    let mut raw_bytes = 0usize;
    let mut raw_preview = String::new();
    const RAW_PREVIEW_LIMIT: usize = 1200;
    let mut event_count = 0usize;
    let mut pending_data_lines = Vec::new();
    let mut accumulator = ResponsesAccumulator::default();
    let mut line_buf: Vec<u8> = Vec::new();
    fn drain_lines(line_buf: &mut Vec<u8>) -> Vec<String> {
        let mut lines = Vec::new();
        while let Some(pos) = line_buf.iter().position(|&b| b == b'\n') {
            let line_bytes: Vec<u8> = line_buf.drain(..=pos).collect();
            lines.push(String::from_utf8_lossy(&line_bytes).to_string());
        }
        lines
    }

    let stream_started = Instant::now();
    let overall_deadline = timeout * 5;
    loop {
        if stream_started.elapsed() > overall_deadline {
            return Err(ChatStreamReadError::Io(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!(
                    "responses stream overall deadline exceeded after {:?} (received {} bytes, {} events, timeout {:?})",
                    overall_deadline, raw_bytes, event_count, timeout,
                ),
            )));
        }
        let chunk = match rx.recv_timeout(timeout) {
            Ok(Ok(chunk)) => chunk,
            Ok(Err(e)) => return Err(ChatStreamReadError::Io(e)),
            Err(RecvTimeoutError::Timeout) => {
                return Err(ChatStreamReadError::Io(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    format!(
                        "responses stream read timed out after {:?} (received {} bytes, {} events so far, elapsed {:?})",
                        timeout,
                        raw_bytes,
                        event_count,
                        stream_started.elapsed(),
                    ),
                )));
            }
            Err(RecvTimeoutError::Disconnected) => {
                if !line_buf.is_empty() {
                    let leftover = std::mem::take(&mut line_buf);
                    let line = String::from_utf8_lossy(&leftover).to_string();
                    raw_bytes += line.len();
                    if raw_preview.len() < RAW_PREVIEW_LIMIT {
                        raw_preview.push_str(&line);
                    }
                    if !line.trim().is_empty() {
                        if let Some(data) = line.trim().strip_prefix("data:") {
                            pending_data_lines.push(data.trim_start().to_string());
                        }
                    }
                    if !pending_data_lines.is_empty() {
                        let payload = pending_data_lines.join("\n");
                        pending_data_lines.clear();
                        if process_responses_event(
                            &payload,
                            &mut accumulator,
                            sink,
                            &mut event_count,
                            request_summary,
                            attempt,
                        )? {
                            break;
                        }
                    }
                }
                break;
            }
        };

        if chunk.is_empty() {
            if !pending_data_lines.is_empty() {
                let payload = pending_data_lines.join("\n");
                pending_data_lines.clear();
                process_responses_event(
                    &payload,
                    &mut accumulator,
                    sink,
                    &mut event_count,
                    request_summary,
                    attempt,
                )?;
            }
            break;
        }

        raw_bytes += chunk.len();
        line_buf.extend_from_slice(&chunk);
        for line in drain_lines(&mut line_buf) {
            let trimmed = line.trim_end_matches(['\r', '\n']);
            if trimmed.is_empty() {
                if pending_data_lines.is_empty() {
                    continue;
                }
                let payload = pending_data_lines.join("\n");
                pending_data_lines.clear();
                if process_responses_event(
                    &payload,
                    &mut accumulator,
                    sink,
                    &mut event_count,
                    request_summary,
                    attempt,
                )? {
                    break;
                }
                continue;
            }
            if let Some(data) = trimmed.strip_prefix("data:") {
                pending_data_lines.push(data.trim_start().to_string());
            }
        }
        if accumulator.saw_done {
            break;
        }
    }

    let saw_done = accumulator.saw_done;
    let (message, response_id, finish_reason, usage) = accumulator.finish();
    Ok(ChatStreamReadResult {
        response_id,
        message,
        raw_bytes,
        event_count,
        saw_done,
        finish_reason,
        usage,
        raw_preview,
    })
}

// ---------------------------------------------------------------------------
// 辅助
// ---------------------------------------------------------------------------

/// 从环境变量取 API key。
///
/// 契约类型 `LlmTransportConfig` **刻意不携带明文 key**——它会被序列化进
/// 插件调用的 payload，带上密钥等于把它写进日志与崩溃快照的风险面。因此
/// 这里只认环境变量名，key 在请求时才从进程环境读取。
fn effective_wire(cfg: &LlmTransportConfig, body: &Value) -> WireApi {
    if cfg.wire_api == WireApi::Responses && model_supports_responses(body) {
        WireApi::Responses
    } else {
        WireApi::Chat
    }
}

fn model_supports_responses(body: &Value) -> bool {
    body.get("model")
        .and_then(Value::as_str)
        .map(|model| {
            let model = model.trim().to_ascii_lowercase();
            model.starts_with("gpt-6") || model.starts_with("gpt-5.6")
        })
        .unwrap_or(false)
}

/// Convert the kernel's Chat-Completions-shaped body into a GPT-6/Astra
/// Responses request.
///
/// GPT-6 Astra only has history prompt caching when the system prompt is a
/// leading `developer` input item and the breakpoint sits on an input content
/// block. The last history user (not the current user batch) is the cache
/// boundary; the current user and tool results stay outside the cached prefix.
fn chat_to_responses(request_body: &Value, cfg: &LlmTransportConfig) -> Value {
    let mut input: Vec<Value> = Vec::new();
    if let Some(messages) = request_body.get("messages").and_then(Value::as_array) {
        for message in messages {
            match message.get("role").and_then(Value::as_str).unwrap_or_default() {
                "system" | "developer" => {
                    input.push(json!({
                        "role": "developer",
                        "content": chat_content_to_input_parts(message.get("content")),
                    }));
                }
                "user" => {
                    input.push(json!({
                        "role": "user",
                        "content": chat_content_to_input_parts(message.get("content")),
                    }));
                }
                "assistant" => {
                    let text = chat_content_text(message.get("content")).unwrap_or_default();
                    if !text.is_empty() {
                        input.push(json!({
                            "role": "assistant",
                            "content": [{"type": "output_text", "text": text}],
                        }));
                    }
                    if let Some(tool_calls) = message.get("tool_calls").and_then(Value::as_array) {
                        for call in tool_calls {
                            let id = call.get("id").and_then(Value::as_str).unwrap_or_default();
                            let function = call.get("function");
                            let name = function
                                .and_then(|f| f.get("name"))
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            let arguments = function
                                .and_then(|f| f.get("arguments"))
                                .and_then(Value::as_str)
                                .unwrap_or("{}");
                            if !id.is_empty() && !name.is_empty() {
                                input.push(json!({
                                    "type": "function_call",
                                    "call_id": id,
                                    "name": name,
                                    "arguments": arguments,
                                }));
                            }
                        }
                    }
                }
                "tool" => {
                    let call_id = message
                        .get("tool_call_id")
                        .and_then(Value::as_str)
                        .unwrap_or_default();
                    if !call_id.is_empty() {
                        let output = chat_content_text(message.get("content")).unwrap_or_default();
                        input.push(json!({
                            "type": "function_call_output",
                            "call_id": call_id,
                            "output": output,
                        }));
                    }
                }
                _ => {}
            }
        }
    }

    let user_indices: Vec<usize> = input
        .iter()
        .enumerate()
        .filter(|(_, item)| item.get("role").and_then(Value::as_str) == Some("user"))
        .map(|(index, _)| index)
        .collect();
    let cache_target = user_indices.last().copied().and_then(|last| {
        if last + 1 == input.len() {
            user_indices
                .len()
                .checked_sub(2)
                .and_then(|index| user_indices.get(index).copied())
        } else {
            Some(last)
        }
    });
    let mut cache_breakpoint = false;
    if cfg.prompt_cache_control {
        if let Some(index) = cache_target {
            if let Some(item) = input.get_mut(index) {
                cache_breakpoint = mark_responses_cache_breakpoint(item);
            }
        }
    }

    let mut body = json!({
        "model": request_body.get("model").cloned().unwrap_or(Value::Null),
        "input": input,
        "stream": true,
        "store": false,
    });
    if let Some(max_tokens) = request_body.get("max_tokens") {
        body["max_output_tokens"] = max_tokens.clone();
    }
    if let Some(temperature) = request_body.get("temperature") {
        body["temperature"] = temperature.clone();
    }
    if let Some(tools) = request_body.get("tools").and_then(Value::as_array) {
        body["tools"] = json!(responses_tools(tools));
    }
    if let Some(tool_choice) = request_body.get("tool_choice") {
        body["tool_choice"] = responses_tool_choice(tool_choice);
    }
    if cache_breakpoint {
        body["prompt_cache_options"] = json!({"mode": "explicit", "ttl": "30m"});
        if let Some(key) = &cfg.prompt_cache_key {
            body["prompt_cache_key"] = json!(key);
        }
    }
    body
}

fn chat_content_to_input_parts(content: Option<&Value>) -> Value {
    match content {
        Some(Value::String(text)) => {
            json!([{"type": "input_text", "text": text}])
        }
        Some(Value::Array(parts)) => {
            let mapped: Vec<Value> = parts
                .iter()
                .filter_map(|part| match part.get("type").and_then(Value::as_str) {
                    Some("text") => Some(json!({
                        "type": "input_text",
                        "text": part.get("text").and_then(Value::as_str).unwrap_or_default(),
                    })),
                    Some("image_url") => {
                        let image = part.get("image_url");
                        let url = image.and_then(Value::as_str).or_else(|| {
                            image.and_then(|image| image.get("url")).and_then(Value::as_str)
                        })?;
                        let detail = image
                            .and_then(|image| image.get("detail"))
                            .and_then(Value::as_str);
                        let mut out = json!({"type": "input_image", "image_url": url});
                        if let Some(detail) = detail {
                            out["detail"] = json!(detail);
                        }
                        Some(out)
                    }
                    _ => None,
                })
                .collect();
            Value::Array(mapped)
        }
        _ => json!([]),
    }
}

fn chat_content_text(content: Option<&Value>) -> Option<String> {
    match content {
        Some(Value::String(text)) => Some(text.clone()),
        Some(Value::Array(parts)) => {
            let text: String = parts
                .iter()
                .filter(|part| part.get("type").and_then(Value::as_str) == Some("text"))
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect();
            (!text.is_empty()).then_some(text)
        }
        _ => None,
    }
}

fn mark_responses_cache_breakpoint(item: &mut Value) -> bool {
    let Some(parts) = item.get_mut("content").and_then(Value::as_array_mut) else {
        return false;
    };
    let Some(part) = parts.iter_mut().rev().find(|part| {
        matches!(
            part.get("type").and_then(Value::as_str),
            Some("input_text" | "input_image" | "input_file")
        )
    }) else {
        return false;
    };
    part["prompt_cache_breakpoint"] = json!({"mode": "explicit"});
    true
}

fn responses_tools(tools: &[Value]) -> Vec<Value> {
    tools
        .iter()
        .filter_map(|tool| {
            if let Some(function) = tool.get("function") {
                let name = function.get("name")?.as_str()?;
                let mut out = json!({"type": "function", "name": name});
                if let Some(description) = function.get("description") {
                    out["description"] = description.clone();
                }
                if let Some(parameters) = function.get("parameters") {
                    out["parameters"] = parameters.clone();
                }
                Some(out)
            } else if tool.get("type").and_then(Value::as_str) == Some("function")
                && tool.get("name").is_some()
            {
                Some(tool.clone())
            } else {
                None
            }
        })
        .collect()
}

fn responses_tool_choice(tool_choice: &Value) -> Value {
    if tool_choice.is_string() {
        return tool_choice.clone();
    }
    if let Some(function) = tool_choice.get("function") {
        if let Some(name) = function.get("name").and_then(Value::as_str) {
            return json!({"type": "function", "name": name});
        }
    }
    tool_choice.clone()
}

fn resolve_api_key(config: &LlmTransportConfig) -> Result<String, String> {
    if api_key_env_looks_like_secret(&config.api_key_env) {
        return Err("api_key_env must be an environment variable NAME like OPENAI_API_KEY, not the key value itself".to_string());
    }
    std::env::var(&config.api_key_env).map_err(|_| {
        format!(
            "LLM API key missing: set {} in the environment",
            config.api_key_env
        )
    })
}

fn api_key_env_looks_like_secret(value: &str) -> bool {
    let trimmed = value.trim();
    trimmed.starts_with("sk-") || trimmed.starts_with("sk_")
}

fn summarize_request(endpoint: &str, request_body: &Value, timeout_ms: u64) -> String {
    let model = request_body
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let messages = request_body
        .get("messages")
        .or_else(|| request_body.get("input"))
        .and_then(Value::as_array)
        .map(|items| items.len())
        .unwrap_or(0);
    let tools = request_body
        .get("tools")
        .and_then(Value::as_array)
        .map(|items| items.len())
        .unwrap_or(0);
    let tool_choice = request_body
        .get("tool_choice")
        .and_then(Value::as_str)
        .unwrap_or("-");
    let stream = request_body
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    // DSML 目录部署里请求体没有 `tools` 数组，工具数量只在这层解析里看得到；
    // 线上那一串 `no_tool_call` 的诊断第一眼要看的就是这个数。
    let dsml_tools = dsml_tool_catalog(request_body).len();
    format!(
        "endpoint={} model={} timeout_ms={} messages={} tools={} dsml_tools={} tool_choice={} stream={}",
        endpoint, model, timeout_ms, messages, tools, dsml_tools, tool_choice, stream
    )
}

/// One concise cache/token line for the gateway's `usage` object.
fn usage_line(usage: &Value) -> String {
    let field = |path: &[&str]| -> String {
        path.iter()
            .try_fold(usage, |value, key| value.get(*key))
            .and_then(Value::as_u64)
            .map(|value| value.to_string())
            .unwrap_or_else(|| "-".to_string())
    };
    format!(
        "prompt_tokens={} cached_tokens={} cache_write_tokens={} completion_tokens={} reasoning_tokens={} total_tokens={}",
        field(&["prompt_tokens"]),
        field(&["prompt_tokens_details", "cached_tokens"]),
        field(&["prompt_tokens_details", "cache_write_tokens"]),
        field(&["completion_tokens"]),
        field(&["completion_tokens_details", "reasoning_tokens"]),
        field(&["total_tokens"]),
    )
}

/// Log the gateway's usage when the existing LLM debug switch is on.
///
/// The provider used to discard the final SSE usage chunk, so production could
/// not tell a cached prompt from a cold one. A cache miss on a 300k prompt is
/// several times slower than a hit, which made latency unreadable.
fn usage_log(usage: Option<&Value>, attempt: usize, request_summary: &str) {
    let Some(usage) = usage else {
        return;
    };
    if std::env::var("CORDIS_LLM_DEBUG").as_deref() != Ok("1") {
        return;
    }
    eprintln!(
        "[llm_openai] usage attempt={attempt} {} {request_summary}",
        usage_line(usage)
    );
}

fn format_transport_error(err: &reqwest::Error, timeout_ms: u64) -> String {
    if err.is_timeout() {
        format!("request timed out after timeout_ms={timeout_ms}: {err}")
    } else {
        err.to_string()
    }
}

fn format_stream_error(err: &std::io::Error, timeout_ms: u64) -> String {
    if err.kind() == std::io::ErrorKind::TimedOut {
        format!("stream read timed out after timeout_ms={timeout_ms}: {err}")
    } else {
        err.to_string()
    }
}

fn extract_error_message(raw_body: &str) -> Option<String> {
    let json: Value = serde_json::from_str(raw_body).ok()?;
    json.get("error")
        .and_then(|value| value.get("message"))
        .and_then(Value::as_str)
        .map(ToString::to_string)
        .or_else(|| {
            json.get("detail")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
}

/// 请求体里所有内联 `data:` 图片占的字节（base64 payload 长度，即真正写进
/// 请求体的那一串）。远程 URL 不占内联字节，不计。
fn inline_image_bytes(body: &Value) -> usize {
    body.get("messages")
        .and_then(Value::as_array)
        .map(|messages| {
            messages
                .iter()
                .map(|message| {
                    message
                        .get("content")
                        .and_then(Value::as_array)
                        .map(|parts| {
                            parts
                                .iter()
                                .filter_map(part_inline_uri)
                                .filter_map(inline_uri_bytes)
                                .sum()
                        })
                        .unwrap_or(0)
                })
                .sum()
        })
        .unwrap_or(0)
}

fn part_inline_uri(part: &Value) -> Option<&str> {
    match part.get("type").and_then(Value::as_str) {
        Some("image_url") => part.get("image_url")?.get("url")?.as_str(),
        _ => None,
    }
}

/// `data:<mime>;base64,<payload>` 的 payload 长度；不是内联图片就 `None`。
fn inline_uri_bytes(uri: &str) -> Option<usize> {
    let rest = uri.strip_prefix("data:")?;
    let (meta, payload) = rest.split_once(',')?;
    meta.ends_with(";base64").then_some(payload.len())
}

/// 把最老的内联图片换成文本占位符，直到剩下的内联字节 ≤ `budget`。
///
/// 返回剩下的内联字节。占位符只保留固定前缀：这条路径是网关拒收后的应急
/// 兜底（真正的历史占位符由 kernel 的 `image_budget` 生成，带 sha256 与尺寸），
/// 在这里为了一个字符串再解 base64 算哈希不值当。请求体本身不持久化，所以
/// 这里剥掉的图不会改变 history——kernel 下一轮仍按自己的预算决定留哪张。
fn shrink_inline_images(body: &mut Value, budget: usize) -> usize {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return 0;
    };
    let mut remaining: usize = messages
        .iter()
        .map(|message| {
            message
                .get("content")
                .and_then(Value::as_array)
                .map(|parts| {
                    parts
                        .iter()
                        .filter_map(part_inline_uri)
                        .filter_map(inline_uri_bytes)
                        .sum()
                })
                .unwrap_or(0)
        })
        .sum();
    for message in messages.iter_mut() {
        if remaining <= budget {
            break;
        }
        let Some(parts) = message.get_mut("content").and_then(Value::as_array_mut) else {
            continue;
        };
        for part in parts.iter_mut() {
            if remaining <= budget {
                break;
            }
            let Some(bytes) = part_inline_uri(part).and_then(inline_uri_bytes) else {
                continue;
            };
            remaining -= bytes;
            *part = json!({
                "type": "text",
                "text": "[image omitted to fit request byte budget]",
            });
        }
    }
    remaining
}

/// 这次失败是不是「请求体太大」：413 本身就是，400 + `INVALID_REQUEST` 也是
/// （DeepSeek 对超限请求体偶尔回这个码）。
fn is_body_size_rejection(status: u16, body: &str) -> bool {
    status == 413 || (status == 400 && body.contains("INVALID_REQUEST"))
}

fn truncate_for_error(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let truncated = chars.by_ref().take(max_chars).collect::<String>();
    if chars.next().is_some() {
        format!("{truncated}...")
    } else {
        truncated
    }
}

fn normalize_streamed_optional_text(value: String) -> Option<String> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn merge_stream_field(target: &mut String, delta: &str, append: bool) {
    if append || target.is_empty() {
        target.push_str(delta);
    }
}

// ---------------------------------------------------------------------------
// 纯正文 agent 轮的恢复判定
// ---------------------------------------------------------------------------

/// 工具名是不是「收尾工具」：`suspend` 本身，或带命名空间的
/// `<prefix>::suspend` / `<prefix>__suspend`。
fn is_end_tool_name(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed == "suspend" {
        return true;
    }
    if let Some((_, tail)) = trimmed.rsplit_once("::") {
        return tail.trim() == "suspend";
    }
    match trimmed.rsplit_once("__") {
        Some((prefix, tail)) => !prefix.is_empty() && tail == "suspend",
        None => false,
    }
}

// ---------------------------------------------------------------------------
// DSML 工具目录（kernel 的新协议：工具不再走请求体的 `tools` 数组）
// ---------------------------------------------------------------------------

/// 工具调用信封的两个 ASCII 标记。
///
/// kernel 改成「工具目录走消息文本、调用写在正文里」之后，模型的工具调用就是正文
/// 里的一段 `<|DSML|calls>{…}</|DSML|calls>`。竖线必须是半角 `|`（U+007C）：全角
/// `|`（U+FF5C）拼出来的信封 kernel 读不出来，整次调用被丢掉（`unparsed_dsml`）。
/// 这里把 `<` 写成 `\u{3C}`，让源文件里不出现一个裸的信封开头——工具不该把一个
/// 常量当成一次真调用。
const DSML_CALL_OPEN: &str = "\u{3C}|DSML|calls>";
const DSML_CALL_CLOSE: &str = "\u{3C}/|DSML|calls>";

/// 工具目录里的一行：`- \`<name>\` — <desc> (<params>)`。
///
/// kernel 不再在请求体里发 `tools` 数组：工具目录现在是消息文本里的一段
/// （`TOOL PROTOCOL — … AVAILABLE TOOLS — \`tool\` (parameters):`，每行
/// `- \`<name>\` — <desc> (<params>)`；收尾工具那行刻意没有括号）。没有这一层
/// 解析，agent 轮的判据（声明了工具吗 / 声明了收尾工具吗 / 发送节点叫什么）全部
/// 落空，纯正文恢复一次也不会发生，kernel 那边就是一个 `no_tool_call` 死轮。
#[derive(Debug, Clone, PartialEq, Eq)]
struct DsmlTool {
    /// 目录里写的名字，一般就是节点 id（`qq_send`）。
    name: String,
    /// 括号里的参数名；那行不带括号就是空（收尾工具没有参数）。
    params: Vec<String>,
}

impl DsmlTool {
    fn accepts_param(&self, name: &str) -> bool {
        self.params.iter().any(|param| param == name)
    }

    /// 名字的叶子段：`qq::qq_send` / `qq__qq_send` → `qq_send`。
    fn leaf_name(&self) -> &str {
        leaf_tool_name(&self.name)
    }
}

fn leaf_tool_name(name: &str) -> &str {
    let name = name.trim();
    let tail = name.rsplit("::").next().unwrap_or(name);
    tail.rsplit("__").next().unwrap_or(tail)
}

/// 请求体里有没有真正的 `tools` 数组（老协议）。
fn has_json_tools(body: &Value) -> bool {
    body.get("tools")
        .and_then(Value::as_array)
        .map(|tools| !tools.is_empty())
        .unwrap_or(false)
}

/// 本次请求是不是「DSML 目录部署」：请求体里没有 `tools` 数组，工具目录改由消息
/// 文本给出。调用的形状也随之变——从 `tool_calls` 变成正文里的那个信封。
fn dsml_deployment(body: &Value) -> bool {
    !has_json_tools(body) && !dsml_tool_catalog(body).is_empty()
}

/// 请求里 DSML 工具目录给出的工具，顺序就是目录里的顺序。
fn dsml_tool_catalog(body: &Value) -> Vec<DsmlTool> {
    let Some(messages) = body.get("messages").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut tools: Vec<DsmlTool> = Vec::new();
    for message in messages {
        let texts: Vec<&str> = match message.get("content") {
            Some(Value::String(text)) => vec![text.as_str()],
            Some(Value::Array(parts)) => parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect(),
            _ => continue,
        };
        for text in texts {
            for line in text.lines() {
                let Some(tool) = dsml_tool_line(line) else {
                    continue;
                };
                if !tools.iter().any(|seen| seen.name == tool.name) {
                    tools.push(tool);
                }
            }
        }
    }
    tools
}

/// 一行目录条目 → 一个工具。只认 `- \`<name>\` …` 这一种形状；头部那行
/// （`TOOL PROTOCOL — …`）、`END OF TURN` 段、普通项目符号都不是工具。
fn dsml_tool_line(line: &str) -> Option<DsmlTool> {
    let rest = line.trim_start().strip_prefix('-')?.trim_start();
    let rest = rest.strip_prefix('`')?;
    let (name, rest) = rest.split_once('`')?;
    let name = name.trim();
    if name.is_empty()
        || !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | ':' | '.'))
    {
        return None;
    }
    // 名字与说明之间的分隔符：目录里写作 ` — `（em dash）。手写或别的渲染器可能
    // 给半角横线、冒号，宽松到这几种；一个都没有就把后面整段当说明。
    let rest = rest.trim_start();
    let rest = rest
        .strip_prefix('—')
        .or_else(|| rest.strip_prefix('–'))
        .or_else(|| rest.strip_prefix('-'))
        .or_else(|| rest.strip_prefix(':'))
        .unwrap_or(rest)
        .trim();
    Some(DsmlTool {
        name: name.to_string(),
        params: dsml_params_in(rest),
    })
}

/// 说明末尾括号里的参数名：`(target, message)` → `["target", "message"]`。
///
/// 没有括号就是没有参数。括号里若要写类型标注（`message: string`），只看冒号/
/// 等号前面那一段——参数名才是这些判据要的东西。
fn dsml_params_in(description: &str) -> Vec<String> {
    let description = description.trim();
    let Some(inner) = description.strip_suffix(')') else {
        return Vec::new();
    };
    let Some(open) = inner.rfind('(') else {
        return Vec::new();
    };
    let mut params = Vec::new();
    for token in inner[open + 1..].split([',', ';', '|']) {
        let token = token.trim();
        if token.is_empty() {
            continue;
        }
        let candidates: Vec<&str> = match token.find([':', '=']) {
            Some(at) => vec![&token[..at]],
            None => token.split_whitespace().collect(),
        };
        for candidate in candidates {
            let name: String = candidate
                .trim()
                .trim_start_matches(['*', '`'])
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-'))
                .collect();
            let name = name.trim_end_matches('-').to_string();
            if !name.is_empty() {
                params.push(name);
            }
        }
    }
    params
}

/// 目录里那个负责「把正文发到房间里」的节点：名字点明 `_send`、参数里有 `message`。
///
/// 只凭「有个 `message` 参数」挑会挑中 `send_to_session` 这种会话中继节点（它的
/// `target` 是会话 id，不是房间地址）；DSML 目录里没有参数类型可读，判据就落在
/// 名字上：各渠道的发送节点都叫 `…_send`（`qq_send` / `feishu_send`）。挑不出来就
/// `None`——宁可不合成，也不能编一个这个部署不认的调用。
fn find_dsml_send_tool(body: &Value) -> Option<String> {
    dsml_tool_catalog(body).into_iter().find_map(|tool| {
        if is_end_tool_name(&tool.name) || !tool.leaf_name().ends_with("_send") {
            return None;
        }
        tool.accepts_param("message").then(|| tool.name.clone())
    })
}

/// 正文里有没有一个 kernel 读得出来的工具调用。
///
/// DSML 部署里，收尾的那次调用就写在正文里。正文带着一个**解析得开**的调用
/// 说明这一轮已经收尾了，不该再问一次（问就是在拿已经说过的话再发一遍）。
/// 当前方言直接复用 `cordis_plugin_sdk::dsml::parse`——就是 kernel 打捞时用的
/// 那份实现，避免两边的“什么算一个调用”再次分叉；旧的 JSON 信封继续兼容。
/// 真正解析不出来的（例如缺了 invoke 名字）**不算**收尾：kernel 会丢掉那次
/// 调用，正该被恢复再问一次，而恢复说明里给的是能照抄的那一整行。
fn content_has_dsml_call(content: &str) -> bool {
    // Current dialect: the same parser the kernel salvages with. If this sees
    // a call, the kernel will too, so re-asking would duplicate the reply.
    if !cordis_plugin_sdk::dsml::parse(content).is_empty() {
        return true;
    }
    // Legacy JSON envelope, kept for old histories and old models.
    let mut rest = content;
    while let Some(at) = rest.find(DSML_CALL_OPEN) {
        let after = &rest[at + DSML_CALL_OPEN.len()..];
        let Some(end) = after.find(DSML_CALL_CLOSE) else {
            return false;
        };
        if serde_json::from_str::<Value>(after[..end].trim()).is_ok() {
            return true;
        }
        rest = &after[end + DSML_CALL_CLOSE.len()..];
    }
    false
}

/// 一次调用写成正文里的那个信封：`<|DSML|calls>{…}</|DSML|calls>`。
///
/// 恢复说明里让模型照抄的那一行与最后兜底交回去的正文是**同一个拼法**
/// （[`concrete_send_call_shape`] 的 `arguments` 原样进去），不维护两套。
fn dsml_call_line(arguments: &str) -> String {
    format!("{DSML_CALL_OPEN}{arguments}{DSML_CALL_CLOSE}")
}

/// 请求是否声明了收尾工具——这是「agent 轮」最硬的标记。
///
/// 两种声明方式都认：请求体里的 `tools` 数组，以及 DSML 工具目录里那行收尾工具
/// （`- \`suspend\` — End this turn. …`，没有括号）。
fn declares_end_tool(body: &Value) -> bool {
    let from_tools = body
        .get("tools")
        .and_then(Value::as_array)
        .map(|tools| {
            tools.iter().any(|tool| {
                tool.pointer("/function/name")
                    .and_then(Value::as_str)
                    .map(is_end_tool_name)
                    .unwrap_or(false)
            })
        })
        .unwrap_or(false);
    from_tools
        || dsml_tool_catalog(body)
            .iter()
            .any(|tool| is_end_tool_name(&tool.name))
}

/// 一条消息的 content 是否提到 `turn contract`（字符串，或多模态 parts 里的
/// `text`）。
fn content_mentions_turn_contract(content: Option<&Value>) -> bool {
    match content {
        Some(Value::String(text)) => text.contains("turn contract"),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .any(|text| text.contains("turn contract")),
        _ => false,
    }
}

/// 历史里是否带着 kernel 每轮追加的 `[turn contract: …]` 提醒。
fn mentions_turn_contract(body: &Value) -> bool {
    body.get("messages")
        .and_then(Value::as_array)
        .map(|messages| {
            messages
                .iter()
                .any(|message| content_mentions_turn_contract(message.get("content")))
        })
        .unwrap_or(false)
}

/// 这次回复该不该被当成「纯正文的 agent 轮」再问一次。
///
/// 只有带工具、且明显是 agent 轮（声明了收尾工具，或历史里有 turn contract
/// 提醒）、且正文非空却没有工具调用时才算。普通补全的正文本身就是答案，绝不多问。
/// 命中也只是**允许**恢复，能恢复几次由 [`TEXT_ONLY_RECOVERY_MAX`] 决定。
///
/// 「带工具」两种协议都认：请求体里的 `tools` 数组，或 DSML 目录（消息文本里那几
/// 行）。DSML 部署里正文带着一个解析得开的调用信封时，这一轮已经收尾了。
fn is_recoverable_text_only_turn(body: &Value, message: &LlmMessage) -> bool {
    let has_tools = has_json_tools(body) || !dsml_tool_catalog(body).is_empty();
    if !has_tools {
        return false;
    }
    if !(declares_end_tool(body) || mentions_turn_contract(body)) {
        return false;
    }
    if !message.tool_calls.is_empty() {
        return false;
    }
    let Some(content) = message.content.as_deref() else {
        return false;
    };
    if content.trim().is_empty() {
        return false;
    }
    !content_has_dsml_call(content)
}

/// 把被丢弃的草稿 + 指定那一版恢复提示追加到本次请求的私有副本上。
///
/// 返回是否追加成功（`messages` 缺失或不是数组就失败）。只动这次调用自己的
/// `request_body`，调用方的历史永远不被改写。`note` 由调用方按第几次恢复选定。
fn append_text_only_recovery_with_note(body: &mut Value, draft: &str, note: &str) -> bool {
    let Some(messages) = body.get_mut("messages").and_then(Value::as_array_mut) else {
        return false;
    };
    messages.push(json!({ "role": "assistant", "content": draft }));
    messages.push(json!({ "role": "user", "content": note }));
    true
}

/// 第一次恢复的固定版本：草稿 + [`TEXT_ONLY_TURN_NOTE`]。
///
/// 留着这个两参数签名，因为既有单元测试
/// `append_text_only_recovery_attaches_the_draft_and_the_note` 是第一条说明的
/// 契约，它不该为「恢复可以重复」被动过。生产代码走
/// [`append_text_only_recovery_with_note`]，从第二次恢复起换成
/// [`TEXT_ONLY_TURN_NOTE_FINAL`]。
#[allow(dead_code)]
fn append_text_only_recovery(body: &mut Value, draft: &str) -> bool {
    append_text_only_recovery_with_note(body, draft, TEXT_ONLY_TURN_NOTE)
}

/// 各渠道现成的会话地址形状。
///
/// 这些前缀不是自己发明的：qq 群里是 `group:<id>`、**qq 私聊是 `private:<uid>`**
/// （qq 插件把 OneBot 的 `message_type`（`group` / `private`）与 `sender_id`
/// 直接拼成 reply_target），飞书的单聊/点对点是 `chat:<id>` / `user:<id>`。
/// 少认一种就会读不出目标，恢复说明与最后兜底一起失效。
const REPLY_TARGET_PREFIXES: [&str; 4] = ["group:", "chat:", "user:", "private:"];

/// 本次请求里第一个「发送工具」的名字。
///
/// 判定只看请求体，不硬编码工具名：`message` 是各端发送工具的共同参数
/// （`qq_send` / `feishu_send` / `respond`），声明成字符串就说明它收正文；
/// 收尾工具 `suspend` 按名字排除（见 [`is_end_tool_name`]）。挑不出来就返回
/// `None`——宁可不给例子，也不能编一个不存在的工具。
fn find_send_tool(body: &Value) -> Option<String> {
    let tools = body.get("tools").and_then(Value::as_array)?;
    tools.iter().find_map(|tool| {
        if let Some(kind) = tool.get("type").and_then(Value::as_str) {
            if kind != "function" {
                return None;
            }
        }
        let function = tool.get("function")?;
        let name = function.get("name").and_then(Value::as_str)?.trim();
        if name.is_empty() || is_end_tool_name(name) {
            return None;
        }
        let message_kind = function
            .pointer("/parameters/properties/message/type")
            .and_then(Value::as_str)?;
        if message_kind != "string" {
            return None;
        }
        Some(name.to_string())
    })
}

/// 历史消息里第一个 `group:<id>` / `chat:<id>` / `user:<id>` / `private:<uid>` 地址。
///
/// 这几种形状都是各渠道**现成的**会话地址：qq 群里是 `group:<id>`、qq 私聊是
/// `private:<uid>`（qq 插件的 reply_target 直接把 OneBot 的 `message_type` 与
/// `sender_id` 拼起来），飞书的单聊/点对点是 `chat:<id>` / `user:<id>`。
///
/// 目标不是恢复说明自己编的：它就在这轮对话里（turn contract 或用户消息
/// 通常都带着会话地址），读出来照抄比让模型从上下文里再找一遍稳。
fn find_reply_target(body: &Value) -> Option<String> {
    let messages = body.get("messages").and_then(Value::as_array)?;
    messages.iter().find_map(|message| match message.get("content") {
        Some(Value::String(text)) => reply_target_in(text),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .find_map(reply_target_in),
        _ => None,
    })
}

fn reply_target_in(text: &str) -> Option<String> {
    let mut earliest: Option<(usize, String)> = None;
    for prefix in REPLY_TARGET_PREFIXES {
        for (start, _) in text.match_indices(prefix) {
            let id: String = text[start + prefix.len()..]
                .chars()
                .take_while(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.'))
                .collect();
            if id.is_empty() {
                continue;
            }
            if earliest
                .as_ref()
                .map(|(at, _)| start < *at)
                .unwrap_or(true)
            {
                earliest = Some((start, format!("{prefix}{id}")));
            }
        }
    }
    earliest.map(|(_, target)| target)
}

/// 一次「把草稿发出去」的完整调用：调哪个工具 + 参数原文。
///
/// 参数原文既是恢复说明里让模型照抄的那一行，也是最后兜底时交回 kernel 的
/// `arguments`——两种用途共用一份，不维护两套形状。
#[derive(Debug, Clone, PartialEq, Eq)]
struct ConcreteSendCall {
    tool: String,
    arguments: String,
}

/// 请求里的委派工具（`invoke_plugin` 那种）。
///
/// 判定只看参数声明：`plugin_path` + `node_id` + `payload_json`（或 `payload`）。
/// 工具名不硬编码——各部署可以叫 `invoke_plugin`、`call_node` 或别的名字。
#[derive(Debug, Clone, PartialEq, Eq)]
struct DelegationTool {
    name: String,
    /// 装着节点 payload 的那一层参数名：`payload_json` 或 `payload`。
    payload_key: &'static str,
}

fn find_delegation_tool(body: &Value) -> Option<DelegationTool> {
    let tools = body.get("tools").and_then(Value::as_array)?;
    tools.iter().find_map(|tool| {
        if let Some(kind) = tool.get("type").and_then(Value::as_str) {
            if kind != "function" {
                return None;
            }
        }
        let function = tool.get("function")?;
        let name = function.get("name").and_then(Value::as_str)?.trim();
        if name.is_empty() || is_end_tool_name(name) {
            return None;
        }
        let properties = function.pointer("/parameters/properties")?;
        if properties.get("plugin_path").is_none() || properties.get("node_id").is_none() {
            return None;
        }
        let payload_key = if properties.get("payload_json").is_some() {
            "payload_json"
        } else if properties.get("payload").is_some() {
            "payload"
        } else {
            return None;
        };
        Some(DelegationTool {
            name: name.to_string(),
            payload_key,
        })
    })
}

/// `tools` 里名叫 `node_id` 的**直接**工具（含 `qq::qq_send` / `qq__qq_send`
/// 这类命名空间形式）。
///
/// 有它就不套委派：那是部署自己给的捷径，比再绕一层更不容易出错。
fn find_direct_tool_named(body: &Value, node_id: &str) -> Option<String> {
    if let Some(tools) = body.get("tools").and_then(Value::as_array) {
        let found = tools.iter().find_map(|tool| {
            let name = tool
                .pointer("/function/name")
                .and_then(Value::as_str)?
                .trim();
            let matches = name == node_id
                || name.rsplit("::").next() == Some(node_id)
                || name.rsplit("__").next() == Some(node_id);
            matches.then(|| name.to_string())
        });
        if found.is_some() {
            return found;
        }
    }
    dsml_tool_catalog(body)
        .into_iter()
        .find_map(|tool| (tool.leaf_name() == node_id).then(|| tool.name.clone()))
}

/// 历史里的 turn contract 示例给出的发送节点 id：`("qq", "qq_send")`。
///
/// kernel 的 turn contract 会把一次真实的委派调用当例子写进提示
/// （`"node_id":"qq_send"`）。只认 `_send` 结尾的节点——那才是「把正文发出去」
/// 的那个节点，`suspend`、`web_fetch` 之流一律跳过。插件名取节点 id 去掉
/// `_send` 的前缀（`qq_send` → `qq`），正是委派工具 `plugin_path` 要的那一段。
fn find_contract_send_node(body: &Value) -> Option<(String, String)> {
    let messages = body.get("messages").and_then(Value::as_array)?;
    messages.iter().find_map(|message| match message.get("content") {
        Some(Value::String(text)) => send_node_in(text),
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|part| part.get("text").and_then(Value::as_str))
            .find_map(send_node_in),
        _ => None,
    })
}

/// 一段正文里第一个 `"node_id":"<…>_send"`，返回 `(插件名, 节点 id)`。
///
/// 手写扫描而不是先解析 JSON：契约示例散落在两千字的提示中间，整段不是 JSON。
fn send_node_in(text: &str) -> Option<(String, String)> {
    const KEY: &str = "\"node_id\"";
    let mut rest = text;
    while let Some(at) = rest.find(KEY) {
        let after = &rest[at + KEY.len()..];
        rest = after;
        let Some(after) = after.trim_start().strip_prefix(':') else {
            continue;
        };
        let Some(after) = after.trim_start().strip_prefix('"') else {
            continue;
        };
        let Some(end) = after.find('"') else {
            continue;
        };
        let node_id = &after[..end];
        let Some(plugin) = node_id.strip_suffix("_send") else {
            continue;
        };
        if plugin.is_empty()
            || !plugin
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            continue;
        }
        return Some((plugin.to_string(), node_id.to_string()));
    }
    None
}

/// 一段正文里第一个 `"action":"<动作>"`，返回动作名。
///
/// 手写扫描的理由与 [`send_node_in`] 相同：契约示例夹在两千字的提示中间，整段不是
/// JSON。只认带引号的 JSON 拼法；动作名限定成标识符形状，免得把散文里的引号吃进来。
fn envelope_action_in(text: &str) -> Option<String> {
    const KEY: &str = "\"action\"";
    let mut rest = text;
    while let Some(at) = rest.find(KEY) {
        let after = &rest[at + KEY.len()..];
        rest = after;
        let Some(after) = after.trim_start().strip_prefix(':') else {
            continue;
        };
        let Some(after) = after.trim_start().strip_prefix('"') else {
            continue;
        };
        let Some(end) = after.find('"') else {
            continue;
        };
        let action = &after[..end];
        if action.is_empty()
            || !action
                .chars()
                .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-')
        {
            continue;
        }
        return Some(action.to_string());
    }
    None
}

/// 历史里 turn contract 规定的**内容信封**动作（飞书渠道的 `respond`）。
///
/// 只读带 `turn contract` 的那条消息，而且要求同一段正文里出现 `"message"`——信封是
/// 「动作 + 正文」两件套，这个门槛让无关的 `"action":"…"` 不会被误读成本轮该用的
/// 信封。读不出来就返回 `None`，调用方据此**一个字都不改**。
fn find_envelope_action(body: &Value) -> Option<String> {
    let messages = body.get("messages").and_then(Value::as_array)?;
    messages.iter().find_map(|message| {
        let content = message.get("content")?;
        let texts: Vec<&str> = match content {
            Value::String(text) => vec![text.as_str()],
            Value::Array(parts) => parts
                .iter()
                .filter_map(|part| part.get("text").and_then(Value::as_str))
                .collect(),
            _ => return None,
        };
        if !texts.iter().any(|text| text.contains("turn contract")) {
            return None;
        }
        texts.iter().find_map(|text| {
            if !text.contains("\"message\"") {
                return None;
            }
            envelope_action_in(text)
        })
    })
}

/// 一行信封正文：`{"action":"<动作>","message":<草稿原文>}`。
///
/// 草稿经 JSON 转义后原样进去，换行、引号都不会把这一行拆坏。这既是恢复说明里让
/// 模型照抄的那一行，也是最后兜底时返回消息的 content——同一份拼法，不维护两套。
fn content_envelope_line(body: &Value, draft: &str) -> Option<String> {
    let action = find_envelope_action(body)?;
    serde_json::to_string(&json!({ "action": action, "message": draft })).ok()
}

/// 委派形状的那次发送调用。
///
/// 三样硬前提缺一不可：请求里有委派工具、历史里读得出 `_send` 节点 id、历史里
/// 读得出会话地址；另外如果部署同时给了同名直接工具，就交回旧形状（`None`）。
fn delegated_send_call(body: &Value, draft: &str) -> Option<ConcreteSendCall> {
    let delegation = find_delegation_tool(body)?;
    let (plugin_path, node_id) = find_contract_send_node(body)?;
    if find_direct_tool_named(body, &node_id).is_some() {
        return None;
    }
    let target = find_reply_target(body)?;
    let payload = json!({
        "node_id": node_id.clone(),
        "target": target,
        "message": draft,
    });
    let mut arguments = serde_json::Map::new();
    arguments.insert("plugin_path".to_string(), json!(plugin_path));
    arguments.insert("node_id".to_string(), json!(node_id));
    arguments.insert(delegation.payload_key.to_string(), payload);
    Some(ConcreteSendCall {
        tool: delegation.name,
        arguments: Value::Object(arguments).to_string(),
    })
}

/// 一行可以直接照抄的工具调用：工具 + 目标 + 草稿原样。
///
/// 草稿经 [`serde_json::to_string`] 转义，换行、引号、反斜杠都不会把这一行
/// 拆坏——模型要做的事情退化成「复制这行」（而不是「理解这个工具怎么调」）。
///
/// 委派部署（请求里有 `invoke_plugin` 那种工具）走 [`delegated_send_call`]；
/// 否则还是「挑第一个声明了 `message` 字符串的工具」的老形状。委派部署里既读不
/// 出 `_send` 节点 id 又没有同名直接工具时返回 `None`——这种部署的发送形状无从
/// 推断，此时挑中 `send_to_session` 这类会话中继工具只会把整轮换成另一次失败。
fn concrete_send_call_shape(body: &Value, draft: &str) -> Option<ConcreteSendCall> {
    // DSML 目录部署：请求里没有函数工具可调，kernel 从正文字里解析
    // `<|DSML|calls>{…}</|DSML|calls>`。节点就是目录里那个 `…_send`，信封里的
    // JSON 与直接从函数工具搬来的老形状一致：node_id + target + message。
    if dsml_deployment(body) {
        let tool = find_dsml_send_tool(body)?;
        let node = leaf_tool_name(&tool).to_string();
        let target = find_reply_target(body)?;
        let node_json = serde_json::to_string(&node).ok()?;
        let target_json = serde_json::to_string(&target).ok()?;
        let message = serde_json::to_string(draft).ok()?;
        return Some(ConcreteSendCall {
            tool: node,
            arguments: format!(
                "{{\"node_id\":{node_json},\"target\":{target_json},\"message\":{message}}}"
            ),
        });
    }
    if let Some(call) = delegated_send_call(body, draft) {
        return Some(call);
    }
    let tool = if find_delegation_tool(body).is_some() {
        let (_, node_id) = find_contract_send_node(body)?;
        find_direct_tool_named(body, &node_id)?
    } else {
        find_send_tool(body)?
    };
    let target = find_reply_target(body)?;
    let tool_json = serde_json::to_string(&tool).ok()?;
    let target_json = serde_json::to_string(&target).ok()?;
    let message = serde_json::to_string(draft).ok()?;
    Some(ConcreteSendCall {
        tool,
        arguments: format!(
            "{{\"node_id\":{tool_json},\"target\":{target_json},\"message\":{message}}}"
        ),
    })
}

/// 老形状的参数原文。
///
/// 只有「要参数串、不关心工具名」的调用方需要它；生产路径一律走
/// [`concrete_send_call_shape`]（委派部署里工具名不是 `node_id` 能推出来的）。
#[allow(dead_code)]
fn concrete_send_call(body: &Value, draft: &str) -> Option<String> {
    concrete_send_call_shape(body, draft).map(|call| call.arguments)
}

/// 这次恢复要追加的那条说明：第几次决定用哪一版语气，能不能拼出调用（或信封）
/// 决定要不要附上那行可以直接照抄的东西。
///
/// 拼不出调用、也读不出信封动作时**只**返回原来的话术——编一个工具名或一个这个
/// 部署不认的信封只会换来另一次失败。
fn text_only_recovery_note(body: &Value, draft: &str, escalated: bool) -> String {
    let base = if escalated {
        TEXT_ONLY_TURN_NOTE_FINAL
    } else {
        TEXT_ONLY_TURN_NOTE
    };
    if let Some(call) = concrete_send_call_shape(body, draft) {
        if dsml_deployment(body) {
            // DSML 目录部署：没有函数工具可调，调用就写在正文里（整个信封）。
            return format!(
                "{base}\n这次不用你自己判断调哪个节点、发给谁：这个部署的工具调用写在正文里，就是你上面工具目录里那套信封写法。把下面这一整行原样当成这一轮的正文输出，信封前后都不要写任何别的字——\n{}",
                dsml_call_line(&call.arguments)
            );
        }
        // 工具名要点名说清楚：委派部署里那一行参数里的 `node_id` 是**节点** id，
        // 不是要调的工具名，让模型自己从 `tools` 里再推一遍正是它刚才没做的事。
        return format!(
            "{base}\n这次不用你自己判断调哪个工具、发给谁：调用工具 `{}`，把下面这一整行原样复制成它的参数，一个字都不要改——\n{}",
            call.tool, call.arguments
        );
    }
    // 另一种部署根本不发函数工具：回复就是 content 里的一行信封。能拼出调用时
    // 永远优先调用（上面那条 return），这里只在拼不出调用时给信封。
    let Some(envelope) = content_envelope_line(body, draft) else {
        return base.to_string();
    };
    format!(
        "{base}\n这个部署的回复不是函数工具，而是正文里的一行信封：不要调用发送工具，也不要在信封前后写任何别的字，把下面这一整行原样当成这一轮的正文输出——\n{envelope}"
    )
}

/// 合成调用的进程内序号。
///
/// 只为了让同一轮里多次合成的调用 `id` 不撞车——契约要求 `id` 非空且每次调用
/// 唯一，具体数值没人读。
static SYNTHESIZED_CALL_SEQ: AtomicU64 = AtomicU64::new(1);

fn next_synthesized_call_id() -> u64 {
    SYNTHESIZED_CALL_SEQ.fetch_add(1, Ordering::Relaxed)
}

/// 恢复预算用尽、回复仍是纯正文时的最后一步：用草稿替模型拼出那次发送调用。
///
/// 走到这里说明已经问过 [`TEXT_ONLY_RECOVERY_MAX`] 次，上游每一次都只回正文。
/// 这一轮在 kernel 那边于是是**确定**的 `no_tool_call` 死轮。而草稿、发送工具、
/// 会话地址三样都还握在传输层手里，没有再把它当纯正文交回去的理由：拿草稿拼出
/// 那次它本来该做的发送调用，替它把这一轮说完。
///
/// 拼法与恢复说明里让它照抄的那一行**同一个拼法**
/// （[`concrete_send_call_shape`]），不能有两套形状——否则模型在第二次恢复里
/// 照抄的、与最后兜底发出去的会是两种不同的参数。挑不出发送工具或读不到会话
/// 地址时返回 `None`：宁可不调用，也不能编一个不存在的工具或地址。
///
/// DSML 目录部署里这一步交回去的是**正文里的那个信封**（工具调用保持为空）：
/// kernel 已经从 content 里解析调用了，`tool_calls` 里塞一个函数调用只会被无视——
/// 那一轮照样是 `no_tool_call` 死轮。
fn synthesized_send_turn(body: &Value, message: &LlmMessage) -> Option<LlmMessage> {
    let draft = message.content.as_deref().unwrap_or_default();
    if draft.trim().is_empty() {
        return None;
    }
    let call = concrete_send_call_shape(body, draft)?;
    if dsml_deployment(body) {
        return Some(LlmMessage {
            content: Some(dsml_call_line(&call.arguments)),
            reasoning_content: message.reasoning_content.clone(),
            tool_calls: Vec::new(),
        });
    }
    Some(LlmMessage {
        content: None,
        reasoning_content: message.reasoning_content.clone(),
        tool_calls: vec![LlmToolCall {
            id: format!("call-synthesized-{}", next_synthesized_call_id()),
            call_type: "function".to_string(),
            function: LlmToolFunction {
                name: call.tool,
                arguments: call.arguments,
            },
        }],
    })
}

/// 恢复预算用尽、回复仍是纯正文、又拼不出发送调用时的信封兜底：把草稿包成 turn
/// contract 那一行信封，作为**正文**交回去。
///
/// 飞书渠道的部署没有函数发送工具，回复就是 content 里的
/// `{"action":"respond","message":"<正文>"}`。这种部署里 [`synthesized_send_turn`]
/// 必然拼不出调用，而裸正文交回 kernel 就是确定的 `no_tool_call` 死轮——那就把同一份
/// 草稿放进它认的信封里，工具调用保持为空。
///
/// 发送调用路径优先：调用方先试 [`synthesized_send_turn`]，这条只在它落空时参与。
/// 读不出信封动作（或草稿是空白）时返回 `None`：那种情况下行为与从前逐字节一致，
/// 正文原样交回 kernel。
fn synthesized_envelope_turn(body: &Value, message: &LlmMessage) -> Option<LlmMessage> {
    let draft = message.content.as_deref().unwrap_or_default();
    if draft.trim().is_empty() {
        return None;
    }
    let content = content_envelope_line(body, draft)?;
    Some(LlmMessage {
        content: Some(content),
        reasoning_content: message.reasoning_content.clone(),
        tool_calls: Vec::new(),
    })
}

// ---------------------------------------------------------------------------
// 节点分派
// ---------------------------------------------------------------------------

#[derive(Debug, Deserialize)]
struct NodeRequest {
    #[serde(default)]
    node_id: Option<String>,
    #[serde(flatten)]
    completion: Option<LlmCompletionRequest>,
}

fn handle_llm_complete(req: LlmCompletionRequest) -> Result<Value, String> {
    let wire = effective_wire(&req.transport, &req.body);
    let endpoint = match wire {
        WireApi::Chat => format!(
            "{}/chat/completions",
            req.transport.base_url.trim_end_matches('/')
        ),
        WireApi::Responses => format!(
            "{}/responses",
            req.transport.base_url.trim_end_matches('/')
        ),
    };
    let client = Client::builder()
        .timeout(Duration::from_millis(req.transport.timeout_ms))
        .build()
        .map_err(|err| format!("failed to build http client: {err}"))?;

    let sink = match (req.sink_addr.as_deref(), req.sink_key.as_deref()) {
        (Some(addr), Some(key)) => SinkWriter::connect(addr, key),
        _ => None,
    };

    let (message, response_id, finish_reason) = send_chat_request(
        &client,
        &req.transport,
        endpoint,
        req.body,
        sink.as_ref(),
        wire,
    )?;

    Ok(json!({
        "ok": true,
        "node_id": "llm_complete",
        "message": message,
        "response_id": response_id,
        "finish_reason": finish_reason,
    }))
}

fn handle(req: NodeRequest) -> Result<Value, String> {
    match req.node_id.as_deref() {
        Some("llm_complete") => {
            let completion = req
                .completion
                .ok_or_else(|| "llm_complete requires body/transport fields".to_string())?;
            handle_llm_complete(completion)
        }
        other => Err(format!("unknown llm_openai node_id: {other:?}")),
    }
}

fn api_handle(request: PluginRequest) -> PluginResponse {
    let result = match serde_json::from_str::<NodeRequest>(&request.payload) {
        Ok(req) => handle(req),
        Err(err) => Err(format!("invalid llm_openai request payload: {err}")),
    };
    match result {
        Ok(value) => json_response(&value),
        Err(error) => json_response(&json!({"ok": false, "error": error})),
    }
}

/// 集成测试入口：直接喂 payload 字符串、拿回复字符串，绕过 dylib 加载。
///
/// 传输测试关心的是 HTTP/SSE 行为，不该为此走一遍 dlopen 与工件索引。
/// 导出 docs 供生成 docs/agent/interfaces.json —— 该文件必须与 dylib 内嵌
/// docs 逐字段一致（loader 交叉校验并在漂移时 auto-heal），故由 docs_value()
/// 单一来源导出，不手写。见 examples/dump_docs.rs。
#[doc(hidden)]
pub fn __test_docs() -> PluginDocs {
    docs_value()
}

#[doc(hidden)]
pub fn __test_handle(payload: String) -> String {
    api_handle(PluginRequest { payload }).payload
}

fn abi_fingerprint_value() -> AbiFingerprint {
    AbiFingerprint::current_build("crate_llm_openai_v1", "api_v2")
}

fn docs_value() -> PluginDocs {
    plugin_docs(
        "llm_openai",
        "llm_openai",
        "0.1.0",
        None,
        vec![task_node_doc(
            "llm_complete",
            "Execute one chat completion against an OpenAI-compatible endpoint.",
            json!({
                "type": "object",
                "required": ["node_id", "body", "transport"],
                "properties": {
                    "node_id": {"const": "llm_complete"},
                    "body": {"type": "object"},
                    "transport": {"type": "object"},
                    "sink_addr": {"type": "string"},
                    "sink_key": {"type": "string"}
                }
            }),
            json!({
                "type": "object",
                "required": ["ok"],
                "properties": {
                    "ok": {"type": "boolean"},
                    "message": {"type": "object"},
                    "response_id": {"type": ["string", "null"]},
                    "finish_reason": {"type": ["string", "null"]},
                    "error": {"type": "string"}
                }
            }),
            &["performs an outbound HTTPS request to the configured endpoint"],
            &[
                "upstream 5xx or timeout after retries",
                "missing or empty API key env var",
                "malformed SSE stream",
            ],
        )],
        None,
    )
}

export_plugin_api! {
    abi_fingerprint = abi_fingerprint_value(),
    docs = docs_value(),
    handle = api_handle,
}

// Every background thread in this plugin is spawned through
// `ServiceThreads::spawn`, so joining them makes `dlclose` safe.
cordis_plugin_sdk::allow_plugin_unload!();

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::BufRead;
    use std::net::{TcpListener, TcpStream};
    use std::sync::mpsc::Receiver;

    /// 读一个完整的 HTTP 请求，返回 body 字符串（Content-Length 定长）。
    fn read_request_body(stream: &mut TcpStream) -> String {
        let mut reader = BufReader::new(stream.try_clone().expect("clone stream"));
        let mut content_length = 0usize;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).expect("read header line");
            if line == "\r\n" || line.is_empty() {
                break;
            }
            let lower = line.to_ascii_lowercase();
            if let Some(value) = lower.strip_prefix("content-length:") {
                content_length = value.trim().parse().expect("content-length");
            }
        }
        let mut body = vec![0u8; content_length];
        reader.read_exact(&mut body).expect("read body");
        String::from_utf8(body).expect("utf8 body")
    }

    fn respond(stream: &mut TcpStream, status: &str, body: &str) {
        let response = format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        );
        stream
            .write_all(response.as_bytes())
            .expect("write response");
        stream.flush().expect("flush response");
    }

    /// 只服务两轮的最小 HTTP 服务：第一轮 413，第二轮一段 SSE。
    /// 返回 base_url 与「收到的请求体」通道（断言第二次请求变小了用）。
    fn serve_413_then_sse() -> (String, Receiver<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock server");
        let base_url = format!("http://{}", listener.local_addr().expect("local addr"));
        let (sender, receiver) = std::sync::mpsc::channel();
        thread::spawn(move || {
            for (index, stream) in listener.incoming().enumerate() {
                let Ok(mut stream) = stream else { break };
                let body = read_request_body(&mut stream);
                if index == 0 {
                    respond(
                        &mut stream,
                        "413 Payload Too Large",
                        r#"{"error":{"code":"INVALID_REQUEST","message":"Failed to buffer the request body: length limit exceeded"}}"#,
                    );
                } else {
                    respond(
                        &mut stream,
                        "200 OK",
                        "data: {\"id\":\"r1\",\"choices\":[{\"delta\":{\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    );
                }
                sender.send(body).expect("capture request body");
                if index >= 1 {
                    break;
                }
            }
        });
        (base_url, receiver)
    }

    /// 一张内联图片的 user 消息。
    fn inline_image_payload(base_url: &str, payload_chars: usize) -> String {
        json!({
            "node_id": "llm_complete",
            "body": {
                "model": "deepseek-chat",
                "messages": [
                    { "role": "system", "content": "sys" },
                    {
                        "role": "user",
                        "content": [
                            { "type": "text", "text": "看图" },
                            {
                                "type": "image_url",
                                "image_url": {
                                    "url": format!("data:image/png;base64,{}", "A".repeat(payload_chars)),
                                },
                            },
                        ],
                    },
                ],
            },
            "transport": {
                "base_url": base_url,
                "api_key_env": "LLM_OPENAI_TEST_API_KEY",
                "timeout_ms": 10_000,
                "stream_timeout_secs": 10,
            },
        })
        .to_string()
    }

    #[test]
    fn inline_image_bytes_only_counts_data_uris_in_message_parts() {
        let body = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "hi" },
                        { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
                        { "type": "image_url", "image_url": { "url": "https://x/y.png" } },
                    ],
                },
                { "role": "user", "content": "plain" },
                { "role": "user", "content": [] },
            ],
        });
        assert_eq!(inline_image_bytes(&body), 4);
        // 没有 messages / messages 不是数组。
        assert_eq!(inline_image_bytes(&json!({})), 0);
        assert_eq!(inline_image_bytes(&json!({ "messages": 7 })), 0);
    }

    #[test]
    fn part_inline_uri_needs_the_multimodal_shape() {
        let inline =
            json!({ "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } });
        assert_eq!(part_inline_uri(&inline), Some("data:image/png;base64,AAAA"));
        assert_eq!(
            part_inline_uri(&json!({ "type": "text", "text": "hi" })),
            None
        );
        assert_eq!(part_inline_uri(&json!({ "type": "image_url" })), None);
        assert_eq!(
            part_inline_uri(&json!({ "type": "image_url", "image_url": {} })),
            None
        );
        assert_eq!(
            part_inline_uri(&json!({ "type": "image_url", "image_url": { "url": 7 } })),
            None
        );
    }

    #[test]
    fn inline_uri_bytes_needs_a_base64_data_uri() {
        assert_eq!(inline_uri_bytes("data:image/png;base64,AAAA"), Some(4));
        assert_eq!(inline_uri_bytes("data:image/png,AAAA"), None);
        assert_eq!(inline_uri_bytes("data:image/png;base64"), None);
        assert_eq!(inline_uri_bytes("https://x/y.png"), None);
    }

    #[test]
    fn shrink_inline_images_drops_the_oldest_until_the_budget_fits() {
        let mut body = json!({
            "messages": [
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "old" },
                        { "type": "image_url", "image_url": { "url": "data:image/png;base64,AAAA" } },
                    ],
                },
                { "role": "assistant", "content": "收到" },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "new" },
                        { "type": "image_url", "image_url": { "url": "data:image/png;base64,BBBB" } },
                    ],
                },
            ],
        });
        // 总 8 字节，预算 4：只剥最老的那张。
        assert_eq!(shrink_inline_images(&mut body, 4), 4);
        let text = body.to_string();
        assert_eq!(text.matches("data:image/png;base64,").count(), 1);
        assert_eq!(text.matches("image omitted to fit").count(), 1);
        // 预算 0：把剩下那张也剥掉。
        assert_eq!(shrink_inline_images(&mut body, 0), 0);
        assert!(!body.to_string().contains("data:image"));
        // 幂等：已经没有图了。
        assert_eq!(shrink_inline_images(&mut body, 0), 0);
    }

    #[test]
    fn shrink_inline_images_preserves_a_cache_control_text_block() {
        let mut body = json!({
            "messages": [{
                "role": "assistant",
                "content": [
                    {
                        "type": "text",
                        "text": "history",
                        "cache_control": {"type": "ephemeral"}
                    },
                    {
                        "type": "image_url",
                        "image_url": {"url": "data:image/png;base64,AAAA"}
                    }
                ]
            }]
        });
        assert_eq!(shrink_inline_images(&mut body, 0), 0);
        let parts = body["messages"][0]["content"]
            .as_array()
            .expect("content parts");
        assert_eq!(parts[0]["text"], json!("history"));
        assert_eq!(parts[0]["cache_control"]["type"], json!("ephemeral"));
        assert_eq!(parts[1]["type"], json!("text"));
    }

    #[test]
    fn shrink_inline_images_ignores_bodies_without_messages() {
        let mut body = json!({ "model": "deepseek-chat" });
        assert_eq!(shrink_inline_images(&mut body, 0), 0);
        let mut body = json!({ "messages": "not an array" });
        assert_eq!(shrink_inline_images(&mut body, 0), 0);
    }

    #[test]
    fn body_size_rejections_are_413_and_invalid_request() {
        assert!(is_body_size_rejection(413, ""));
        assert!(is_body_size_rejection(
            400,
            r#"{"error":{"code":"INVALID_REQUEST"}}"#
        ));
        assert!(!is_body_size_rejection(400, "bad api key"));
        assert!(!is_body_size_rejection(429, "rate limited"));
        assert!(!is_body_size_rejection(500, "upstream"));
    }

    #[test]
    fn end_tool_names_accept_the_namespaced_spellings() {
        assert!(is_end_tool_name("suspend"));
        assert!(is_end_tool_name("  suspend \n"));
        assert!(is_end_tool_name("qq::suspend"));
        assert!(is_end_tool_name("feishu__suspend"));
        assert!(!is_end_tool_name("suspend_now"));
        assert!(!is_end_tool_name("__suspend"));
        assert!(!is_end_tool_name("qq_send"));
        assert!(!is_end_tool_name(""));
    }

    #[test]
    fn declares_end_tool_reads_function_names_only() {
        let body = json!({
            "tools": [
                { "type": "function", "function": { "name": "qq_send" } },
                { "type": "function", "function": { "name": "qq::suspend" } },
            ],
        });
        assert!(declares_end_tool(&body));
        assert!(!declares_end_tool(&json!({
            "tools": [{ "type": "function", "function": { "name": "qq_send" } }],
        })));
        assert!(!declares_end_tool(&json!({ "tools": "suspend" })));
        assert!(!declares_end_tool(&json!({})));
    }

    #[test]
    fn mentions_turn_contract_handles_text_and_multimodal_parts() {
        let plain = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                { "role": "user", "content": "[turn contract: 收尾只有两种…]" },
            ],
        });
        assert!(mentions_turn_contract(&plain));
        let parts = json!({
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "hi" },
                    { "type": "text", "text": "[turn contract: x]" },
                ],
            }],
        });
        assert!(mentions_turn_contract(&parts));
        assert!(!mentions_turn_contract(&json!({
            "messages": [{ "role": "user", "content": "hi" }],
        })));
        assert!(!mentions_turn_contract(&json!({ "messages": 7 })));
        assert!(!mentions_turn_contract(&json!({})));
    }

    #[test]
    fn a_text_only_turn_is_recoverable_only_with_agent_markers() {
        let text_only = LlmMessage {
            content: Some("学我说话呢".to_string()),
            reasoning_content: None,
            tool_calls: Vec::new(),
        };
        let agent_body = json!({
            "messages": [{ "role": "user", "content": "[turn contract: x]" }],
            "tools": [{ "type": "function", "function": { "name": "qq_send" } }],
        });
        assert!(is_recoverable_text_only_turn(&agent_body, &text_only));
        // 没有 agent 标记：普通补全的正文就是答案。
        assert!(!is_recoverable_text_only_turn(
            &json!({
                "messages": [{ "role": "user", "content": "hi" }],
                "tools": [{ "type": "function", "function": { "name": "qq_send" } }],
            }),
            &text_only,
        ));
        // 没有工具。
        assert!(!is_recoverable_text_only_turn(&json!({ "messages": [] }), &text_only));
        // 已经有工具调用。
        let with_call = LlmMessage {
            content: text_only.content.clone(),
            reasoning_content: None,
            tool_calls: vec![LlmToolCall {
                id: "call-1".to_string(),
                call_type: "function".to_string(),
                function: LlmToolFunction {
                    name: "qq_send".to_string(),
                    arguments: "{}".to_string(),
                },
            }],
        };
        assert!(!is_recoverable_text_only_turn(&agent_body, &with_call));
        // 正文是空白。
        let blank = LlmMessage {
            content: Some("   ".to_string()),
            reasoning_content: None,
            tool_calls: Vec::new(),
        };
        assert!(!is_recoverable_text_only_turn(&agent_body, &blank));
        let none = LlmMessage {
            content: None,
            reasoning_content: None,
            tool_calls: Vec::new(),
        };
        assert!(!is_recoverable_text_only_turn(&agent_body, &none));
    }

    #[test]
    fn append_text_only_recovery_attaches_the_draft_and_the_note() {
        let mut body = json!({
            "messages": [{ "role": "user", "content": "hi" }],
        });
        assert!(append_text_only_recovery(&mut body, "学我说话呢"));
        let messages = body["messages"].as_array().expect("messages");
        assert_eq!(messages.len(), 3);
        assert_eq!(
            messages[1],
            json!({ "role": "assistant", "content": "学我说话呢" })
        );
        assert_eq!(messages[2]["role"], json!("user"));
        assert!(TEXT_ONLY_TURN_NOTE.contains("没有任何工具调用"));
        assert!(messages[2]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("suspend"));
        // messages 缺失或不是数组时不编造历史。
        let mut broken = json!({ "messages": 7 });
        assert!(!append_text_only_recovery(&mut broken, "x"));
        let mut missing = json!({});
        assert!(!append_text_only_recovery(&mut missing, "x"));
    }

    /// 网关 413 时把内联图片预算减半、重试一次，而不是整轮失败进 pending。
    /// 这条用例走真实 HTTP：客户端 → 本地 mock 服务（413 → SSE）。
    #[test]
    fn a_413_is_retried_once_after_halving_the_inline_image_budget() {
        std::env::set_var("LLM_OPENAI_TEST_API_KEY", "sk-test-value");
        let (base_url, captured) = serve_413_then_sse();
        let payload = inline_image_payload(&base_url, 4096);
        let response: Value = serde_json::from_str(&__test_handle(payload)).expect("json response");
        assert_eq!(response["ok"], true);
        assert_eq!(response["message"]["content"], "hi");

        let first: Value = serde_json::from_str(
            &captured
                .recv_timeout(Duration::from_secs(10))
                .expect("first request"),
        )
        .expect("first body json");
        let second: Value = serde_json::from_str(
            &captured
                .recv_timeout(Duration::from_secs(10))
                .expect("second request"),
        )
        .expect("second body json");
        assert_eq!(inline_image_bytes(&first), 4096);
        // 4096 的一半是 2048，一张图就 4096，所以整张被剥掉。
        assert_eq!(inline_image_bytes(&second), 0);
        assert_eq!(
            second.to_string().matches("image omitted to fit").count(),
            1
        );
        // 只重试一次：服务端不应该再收到第三个请求。
        assert!(captured.try_recv().is_err());
    }
}

/// Cache/token usage from the gateway's final SSE chunk.
#[cfg(test)]
mod usage_tests {
    use super::*;

    #[test]
    fn final_usage_chunk_is_captured_and_formatted() {
        let chunk: ChatChunk = serde_json::from_str(
            r#"{
                "id": "resp-1",
                "choices": [],
                "usage": {
                    "prompt_tokens": 20035,
                    "completion_tokens": 5,
                    "total_tokens": 20040,
                    "prompt_tokens_details": {
                        "cached_tokens": 20023,
                        "cache_write_tokens": 9
                    },
                    "completion_tokens_details": { "reasoning_tokens": 0 }
                }
            }"#,
        )
        .expect("usage chunk");
        let mut accumulator = ChatMessageAccumulator::default();
        accumulator.apply_chunk(chunk).expect("usage chunk applies");

        let line = usage_line(accumulator.usage.as_ref().expect("usage captured"));
        assert_eq!(
            line,
            "prompt_tokens=20035 cached_tokens=20023 cache_write_tokens=9 completion_tokens=5 reasoning_tokens=0 total_tokens=20040"
        );
    }

    #[test]
    fn missing_usage_fields_do_not_invent_numbers() {
        let line = usage_line(&json!({
            "prompt_tokens": 123,
            "prompt_tokens_details": {}
        }));
        assert_eq!(
            line,
            "prompt_tokens=123 cached_tokens=- cache_write_tokens=- completion_tokens=- reasoning_tokens=- total_tokens=-"
        );
    }
}

/// GPT-6 Astra / Responses wire shaping and SSE parsing.
#[cfg(test)]
mod responses_tests {
    use super::*;

    fn transport(cache: bool, key: Option<&str>) -> LlmTransportConfig {
        LlmTransportConfig {
            wire_api: WireApi::Responses,
            prompt_cache_control: cache,
            prompt_cache_key: key.map(str::to_string),
            ..Default::default()
        }
    }

    fn process(events: &[Value]) -> (ResponsesAccumulator, usize) {
        let mut accumulator = ResponsesAccumulator::default();
        let mut event_count = 0usize;
        for event in events {
            if process_responses_event(
                &event.to_string(),
                &mut accumulator,
                None,
                &mut event_count,
                "responses-test",
                1,
            )
            .expect("event")
            {
                break;
            }
        }
        (accumulator, event_count)
    }

    #[test]
    fn chat_to_responses_uses_developer_breakpoint_and_flat_tools() {
        let body = json!({
            "model": "gpt-6.3-astra",
            "max_tokens": 384_000,
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "history-user"},
                {"role": "assistant", "content": "history-answer"},
                {"role": "user", "content": "current-user"}
            ],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "noop",
                    "description": "No-op.",
                    "parameters": {"type": "object", "properties": {}}
                }
            }],
            "tool_choice": {"type": "function", "function": {"name": "noop"}}
        });
        let converted = chat_to_responses(&body, &transport(true, Some("session-1")));
        let input = converted["input"].as_array().expect("input");
        assert_eq!(input[0]["role"], json!("developer"));
        assert_eq!(input[0]["content"][0]["type"], json!("input_text"));
        assert_eq!(input[0]["content"][0]["text"], json!("sys"));
        assert_eq!(input[1]["role"], json!("user"));
        assert_eq!(input[1]["content"][0]["prompt_cache_breakpoint"]["mode"], json!("explicit"));
        assert!(input[3]["content"][0]
            .get("prompt_cache_breakpoint")
            .is_none());
        assert_eq!(converted["prompt_cache_options"]["mode"], json!("explicit"));
        assert_eq!(converted["prompt_cache_options"]["ttl"], json!("30m"));
        assert_eq!(converted["prompt_cache_key"], json!("session-1"));
        assert_eq!(converted["tools"][0]["name"], json!("noop"));
        assert!(converted["tools"][0].get("function").is_none());
        assert_eq!(converted["tool_choice"], json!({"type": "function", "name": "noop"}));
        assert_eq!(converted["max_output_tokens"], json!(384_000));
        assert_eq!(converted["store"], json!(false));
        assert_eq!(converted["stream"], json!(true));
        assert!(converted.get("messages").is_none());
    }

    #[test]
    fn chat_to_responses_marks_current_user_on_tool_follow_up() {
        let body = json!({
            "model": "gpt-6.3-astra",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "current-user"},
                {
                    "role": "assistant",
                    "content": "",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "noop", "arguments": "{\"value\":\"x\"}"}
                    }]
                },
                {"role": "tool", "tool_call_id": "call_1", "content": "ok"}
            ]
        });
        let converted = chat_to_responses(&body, &transport(true, Some("session-1")));
        let input = converted["input"].as_array().expect("input");
        assert_eq!(input[1]["role"], json!("user"));
        assert_eq!(input[1]["content"][0]["prompt_cache_breakpoint"]["mode"], json!("explicit"));
        assert_eq!(input[2]["type"], json!("function_call"));
        assert_eq!(input[2]["call_id"], json!("call_1"));
        assert_eq!(input[2]["name"], json!("noop"));
        assert_eq!(input[2]["arguments"], json!("{\"value\":\"x\"}"));
        assert_eq!(input[3]["type"], json!("function_call_output"));
        assert_eq!(input[3]["call_id"], json!("call_1"));
        assert_eq!(input[3]["output"], json!("ok"));
    }

    #[test]
    fn chat_to_responses_first_request_has_no_cache_breakpoint() {
        let body = json!({
            "model": "gpt-6.3-astra",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "first"}
            ]
        });
        let converted = chat_to_responses(&body, &transport(true, Some("session-1")));
        assert!(converted["input"][1]["content"][0]
            .get("prompt_cache_breakpoint")
            .is_none());
        assert!(converted.get("prompt_cache_options").is_none());
        assert!(converted.get("prompt_cache_key").is_none());
    }

    #[test]
    fn chat_to_responses_maps_images_to_input_image() {
        let body = json!({
            "model": "gpt-6.3-astra",
            "messages": [{
                "role": "user",
                "content": [
                    {"type": "text", "text": "look"},
                    {"type": "image_url", "image_url": {"url": "data:image/png;base64,AAAA"}}
                ]
            }]
        });
        let converted = chat_to_responses(&body, &transport(true, Some("session-1")));
        let parts = converted["input"][0]["content"].as_array().expect("parts");
        assert_eq!(parts[0]["type"], json!("input_text"));
        assert_eq!(parts[1]["type"], json!("input_image"));
        assert_eq!(parts[1]["image_url"], json!("data:image/png;base64,AAAA"));
    }

    #[test]
    fn chat_to_responses_cache_off_leaves_no_cache_fields() {
        let body = json!({
            "model": "gpt-6.3-astra",
            "messages": [
                {"role": "system", "content": "sys"},
                {"role": "user", "content": "history"},
                {"role": "user", "content": "current"}
            ]
        });
        let converted = chat_to_responses(&body, &transport(false, Some("session-1")));
        assert!(converted.get("prompt_cache_options").is_none());
        assert!(converted.get("prompt_cache_key").is_none());
        assert!(converted["input"][1]["content"][0]
            .get("prompt_cache_breakpoint")
            .is_none());
    }

    #[test]
    fn effective_wire_uses_responses_only_for_gpt6_models() {
        let cfg = transport(true, None);
        assert_eq!(
            effective_wire(&cfg, &json!({"model": "gpt-6.3-astra"})),
            WireApi::Responses
        );
        assert_eq!(
            effective_wire(&cfg, &json!({"model": "deepseek-flash"})),
            WireApi::Chat
        );
        let mut chat_cfg = cfg.clone();
        chat_cfg.wire_api = WireApi::Chat;
        assert_eq!(
            effective_wire(&chat_cfg, &json!({"model": "gpt-6.3-astra"})),
            WireApi::Chat
        );
    }

    #[test]
    fn responses_text_events_finish_with_message_and_usage() {
        let (accumulator, count) = process(&[
            json!({"type": "response.created", "response": {"id": "resp_1"}}),
            json!({"type": "response.output_text.delta", "delta": "Hel"}),
            json!({"type": "response.output_text.delta", "delta": "lo"}),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_1",
                    "status": "completed",
                    "output": [{
                        "type": "message",
                        "role": "assistant",
                        "content": [{"type": "output_text", "text": "Hello"}]
                    }],
                    "usage": {
                        "input_tokens": 10,
                        "input_tokens_details": {"cached_tokens": 8, "cache_write_tokens": 2},
                        "output_tokens": 2,
                        "output_tokens_details": {"reasoning_tokens": 0},
                        "total_tokens": 12
                    }
                }
            }),
        ]);
        assert_eq!(count, 4);
        let (message, response_id, finish_reason, usage) = accumulator.finish();
        assert_eq!(message.content.as_deref(), Some("Hello"));
        assert_eq!(response_id.as_deref(), Some("resp_1"));
        assert_eq!(finish_reason.as_deref(), Some("stop"));
        let usage = usage.expect("usage");
        assert_eq!(usage["prompt_tokens"], json!(10));
        assert_eq!(usage["prompt_tokens_details"]["cached_tokens"], json!(8));
        assert!(usage_line(&usage).contains("cached_tokens=8"));
    }

    #[test]
    fn responses_tool_events_finish_with_function_call() {
        let (accumulator, _) = process(&[
            json!({"type": "response.created", "response": {"id": "resp_2"}}),
            json!({
                "type": "response.completed",
                "response": {
                    "id": "resp_2",
                    "status": "completed",
                    "output": [{
                        "type": "function_call",
                        "id": "fc_1",
                        "call_id": "call_1",
                        "name": "noop",
                        "arguments": "{\"value\":\"x\"}"
                    }]
                }
            }),
        ]);
        let (message, response_id, finish_reason, _) = accumulator.finish();
        assert_eq!(response_id.as_deref(), Some("resp_2"));
        assert_eq!(finish_reason.as_deref(), Some("tool_calls"));
        assert_eq!(message.tool_calls.len(), 1);
        assert_eq!(message.tool_calls[0].id, "call_1");
        assert_eq!(message.tool_calls[0].function.name, "noop");
        assert_eq!(message.tool_calls[0].function.arguments, "{\"value\":\"x\"}");
    }

    #[test]
    fn responses_fallback_output_items_and_reasoning_are_handled() {
        let (accumulator, _) = process(&[
            json!({"type": "response.output_text.delta", "delta": "draft"}),
            json!({
                "type": "response.output_item.done",
                "item": {"type": "function_call", "call_id": "call_2", "name": "noop", "arguments": ""}
            }),
        ]);
        let (message, _, finish_reason, _) = accumulator.finish();
        assert_eq!(message.content.as_deref(), Some("draft"));
        assert_eq!(message.tool_calls[0].id, "call_2");
        assert_eq!(message.tool_calls[0].function.arguments, "{}");
        assert_eq!(finish_reason.as_deref(), Some("tool_calls"));

        let (accumulator, _) = process(&[json!({
            "type": "response.completed",
            "response": {
                "id": "resp_3",
                "status": "incomplete",
                "output": [{
                    "type": "reasoning",
                    "summary": [{"type": "summary_text", "text": "thinking"}]
                }]
            }
        })]);
        let (message, _, finish_reason, _) = accumulator.finish();
        assert_eq!(message.reasoning_content.as_deref(), Some("thinking"));
        assert_eq!(finish_reason.as_deref(), Some("length"));
    }

    #[test]
    fn responses_failed_event_is_an_error() {
        let mut accumulator = ResponsesAccumulator::default();
        let mut event_count = 0usize;
        let error = process_responses_event(
            &json!({"type": "response.failed", "response": {"error": {"message": "boom"}}}).to_string(),
            &mut accumulator,
            None,
            &mut event_count,
            "responses-test",
            1,
        )
        .expect_err("failed event must error");
        let message = match error {
            ChatStreamReadError::InvalidResponse(message) => message,
            ChatStreamReadError::Io(error) => error.to_string(),
        };
        assert!(message.contains("boom"));
    }
}

/// 恢复说明里那行「可以直接照抄的调用」涉及的三块：挑发送工具、读会话目标、
/// 拼出具体调用。单独成模块，只读真实的请求体 JSON 形状。
#[cfg(test)]
mod concrete_call_tests {
    use super::*;

    /// 恢复说明要具体到「调哪个工具」：`message` 字符串参数是各端发送工具的
    /// 共同字段，收尾工具按名字排除，参数类型不是字符串的也不是。
    #[test]
    fn find_send_tool_picks_the_first_function_tool_with_a_message_string() {
        let body = json!({
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "suspend",
                        "parameters": {
                            "type": "object",
                            "properties": { "message": { "type": "string" } },
                        },
                    },
                },
                {
                    "type": "function",
                    "function": {
                        "name": "web_fetch",
                        "parameters": {
                            "type": "object",
                            "properties": { "url": { "type": "string" } },
                        },
                    },
                },
                {
                    "type": "function",
                    "function": {
                        "name": "feishu_send",
                        "parameters": {
                            "type": "object",
                            "properties": { "message": { "type": "number" } },
                        },
                    },
                },
                {
                    "type": "function",
                    "function": {
                        "name": "qq_send",
                        "parameters": {
                            "type": "object",
                            "properties": { "message": { "type": "string" } },
                        },
                    },
                },
            ],
        });
        assert_eq!(find_send_tool(&body).as_deref(), Some("qq_send"));
        // 生产里 agent 轮自己的形状：裸 `parameters: { "type": "object" }` 不算
        // 发送工具（没声明 `message`）。
        assert_eq!(
            find_send_tool(&json!({
                "tools": [{
                    "type": "function",
                    "function": { "name": "qq_send", "parameters": { "type": "object" } },
                }],
            })),
            None
        );
        assert_eq!(find_send_tool(&json!({ "tools": 7 })), None);
        assert_eq!(find_send_tool(&json!({})), None);
    }

    #[test]
    fn find_reply_target_reads_group_chat_and_user_tokens() {
        let parts = json!({
            "messages": [
                { "role": "system", "content": "sys" },
                {
                    "role": "user",
                    "content": [
                        { "type": "text", "text": "有人在吗" },
                        { "type": "text", "text": "[turn contract: 回复到 chat:c-42]" },
                    ],
                },
            ],
        });
        assert_eq!(find_reply_target(&parts).as_deref(), Some("chat:c-42"));
        assert_eq!(
            find_reply_target(&json!({
                "messages": [{ "role": "user", "content": "发给 user:9 就行" }],
            }))
            .as_deref(),
            Some("user:9")
        );
        assert_eq!(
            find_reply_target(&json!({
                "messages": [{ "role": "user", "content": "group:1 群里说" }],
            }))
            .as_deref(),
            Some("group:1")
        );
        // 前缀后面没 ID、没有消息、messages 不是数组：都不编目标。
        assert_eq!(
            find_reply_target(&json!({
                "messages": [{ "role": "user", "content": "group: 没写 id" }],
            })),
            None
        );
        assert_eq!(find_reply_target(&json!({ "messages": 7 })), None);
        assert_eq!(find_reply_target(&json!({})), None);
    }

    /// qq 的私聊地址是 `private:<uid>`（reply_target 由 `message_type` +
    /// `sender_id` 拼成）。少认这个前缀，私聊轮的恢复说明与最后兜底会一起失效：
    /// 读不出目标就拼不出调用，纯正文交回 kernel 后整轮 `no_tool_call`。
    #[test]
    fn find_reply_target_reads_the_qq_private_chat_address() {
        let body = json!({
            "messages": [{
                "role": "user",
                "content": "[reply policy: enabled] [reply target: private:789012]",
            }],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "qq_send",
                    "parameters": {
                        "type": "object",
                        "properties": { "message": { "type": "string" } },
                    },
                },
            }],
        });
        assert_eq!(find_reply_target(&body).as_deref(), Some("private:789012"));
        let call = concrete_send_call(&body, "刚回过了，在呢").expect("a concrete call");
        assert!(call.contains("\"target\":\"private:789012\""), "got: {call}");
    }

    #[test]
    fn concrete_send_call_is_a_copy_paste_ready_json_call() {
        let body = json!({
            "messages": [{ "role": "user", "content": "[turn contract: x] 在？ group:42" }],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "qq_send",
                    "parameters": {
                        "type": "object",
                        "properties": { "message": { "type": "string" } },
                    },
                },
            }],
        });
        let call = concrete_send_call(&body, "刚回过了，在呢").expect("a concrete call");
        let parsed: Value = serde_json::from_str(&call).expect("the call is valid json");
        assert_eq!(
            parsed,
            json!({
                "node_id": "qq_send",
                "target": "group:42",
                "message": "刚回过了，在呢",
            })
        );
        // 缺少工具或目标就不编。
        let no_tool = json!({
            "messages": [{ "role": "user", "content": "group:42" }],
        });
        assert_eq!(concrete_send_call(&no_tool, "刚回过了，在呢"), None);
        let no_target = json!({
            "messages": [{ "role": "user", "content": "hi" }],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "qq_send",
                    "parameters": {
                        "type": "object",
                        "properties": { "message": { "type": "string" } },
                    },
                },
            }],
        });
        assert_eq!(concrete_send_call(&no_target, "刚回过了，在呢"), None);
    }

    #[test]
    fn text_only_recovery_note_carries_the_concrete_call_on_both_versions() {
        let body = json!({
            "messages": [{ "role": "user", "content": "[turn contract: x] 在？ group:7" }],
            "tools": [{
                "type": "function",
                "function": {
                    "name": "qq_send",
                    "parameters": {
                        "type": "object",
                        "properties": { "message": { "type": "string" } },
                    },
                },
            }],
        });
        let first = text_only_recovery_note(&body, "刚回过了，在呢", false);
        assert!(first.contains(TEXT_ONLY_TURN_NOTE));
        assert!(first.contains("没有任何工具调用"));
        assert!(first.contains(
            "{\"node_id\":\"qq_send\",\"target\":\"group:7\",\"message\":\"刚回过了，在呢\"}"
        ));

        let last = text_only_recovery_note(&body, "刚回过了，在呢", true);
        assert!(last.contains(TEXT_ONLY_TURN_NOTE_FINAL));
        assert!(last.contains("第一个输出"));
        assert!(last.contains("group:7"));
        assert!(last.contains("刚回过了，在呢"));

        // 找不出发送工具时退回原来的话术，不编造调用。
        let bare = json!({ "messages": [{ "role": "user", "content": "group:7" }] });
        assert_eq!(
            text_only_recovery_note(&bare, "刚回过了，在呢", false),
            TEXT_ONLY_TURN_NOTE
        );
        assert_eq!(
            text_only_recovery_note(&bare, "刚回过了，在呢", true),
            TEXT_ONLY_TURN_NOTE_FINAL
        );
    }

    /// 委派部署的发送工具不是「声明了 `message` 的工具」，而是一个参数里带
    /// `plugin_path` + `node_id` + payload 的委派工具（`payload_json` / `payload`
    /// 两种拼法都认）。
    #[test]
    fn find_delegation_tool_reads_the_invoke_plugin_shape() {
        let body = json!({
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "send_to_session",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "target": { "type": "string" },
                                "message": { "type": "string" },
                            },
                        },
                    },
                },
                {
                    "type": "function",
                    "function": {
                        "name": "invoke_plugin",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "plugin_path": { "type": "string" },
                                "node_id": { "type": "string" },
                                "payload": { "type": "object" },
                            },
                        },
                    },
                },
            ],
        });
        let tool = find_delegation_tool(&body).expect("the delegation tool");
        assert_eq!(tool.name, "invoke_plugin");
        assert_eq!(tool.payload_key, "payload");
        // 少一样参数、不是 function、没有 tools：都不算委派工具。
        assert_eq!(find_delegation_tool(&json!({ "tools": [] })), None);
        assert_eq!(find_delegation_tool(&json!({ "tools": 7 })), None);
        assert_eq!(find_delegation_tool(&json!({})), None);
        assert_eq!(
            find_delegation_tool(&json!({
                "tools": [{
                    "type": "function",
                    "function": {
                        "name": "invoke_plugin",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "plugin_path": { "type": "string" },
                                "node_id": { "type": "string" },
                            },
                        },
                    },
                }],
            })),
            None
        );
        assert_eq!(
            find_delegation_tool(&json!({
                "tools": [{
                    "function": {
                        "name": "invoke_plugin",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "plugin_path": { "type": "string" },
                                "node_id": { "type": "string" },
                                "payload_json": { "type": "object" },
                            },
                        },
                    },
                }],
            }))
            .map(|tool| (tool.name, tool.payload_key)),
            Some(("invoke_plugin".to_string(), "payload_json"))
        );
    }

    /// 节点 id 只从 turn contract 的示例里读，且只认 `_send` 结尾；插件名取
    /// 去掉 `_send` 的前缀。
    #[test]
    fn send_node_in_only_accepts_send_suffixed_node_ids() {
        assert_eq!(
            send_node_in(r#"{"plugin_path":"qq","node_id":"qq_send"}"#),
            Some(("qq".to_string(), "qq_send".to_string()))
        );
        assert_eq!(
            send_node_in(r#"{ "node_id" : "feishu_send" }"#),
            Some(("feishu".to_string(), "feishu_send".to_string()))
        );
        // 不是 `_send` 结尾的节点（示例里常混着 suspend）跳过，继续往后找。
        assert_eq!(
            send_node_in(r#"{"node_id":"suspend"} … {"node_id":"qq_send"}"#),
            Some(("qq".to_string(), "qq_send".to_string()))
        );
        assert_eq!(send_node_in(r#"{"node_id":"suspend"}"#), None);
        assert_eq!(send_node_in(r#"{"node_id":"_send"}"#), None);
        assert_eq!(send_node_in("node_id: qq_send"), None);
        assert_eq!(send_node_in("group:42"), None);
    }

    /// 委派形状：插件名取节点 id 的前缀，草稿原样进 `payload_json`，目标仍旧从
    /// 历史里的会话地址读。恢复说明里的那一行也换成这个形状。
    #[test]
    fn a_delegated_send_call_wraps_the_draft_in_payload_json() {
        let body = json!({
            "messages": [{
                "role": "user",
                "content": "[reply target: group:42] [turn contract: 收尾只有两种——用 invoke_plugin 委派一次，或调用 suspend] 发送示例：{\"plugin_path\":\"qq\",\"node_id\":\"qq_send\",\"target\":\"group:42\",\"message\":\"<正文>\"}",
            }],
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "send_to_session",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "target": { "type": "string" },
                                "message": { "type": "string" },
                            },
                        },
                    },
                },
                {
                    "type": "function",
                    "function": {
                        "name": "invoke_plugin",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "plugin_path": { "type": "string" },
                                "node_id": { "type": "string" },
                                "payload_json": { "type": "object" },
                            },
                        },
                    },
                },
                {
                    "type": "function",
                    "function": { "name": "suspend", "parameters": { "type": "object" } },
                },
            ],
        });
        let call = concrete_send_call_shape(&body, "一点见，明天败者组好好打")
            .expect("a delegated call");
        assert_eq!(call.tool, "invoke_plugin");
        let parsed: Value = serde_json::from_str(&call.arguments).expect("the call is valid json");
        assert_eq!(
            parsed,
            json!({
                "plugin_path": "qq",
                "node_id": "qq_send",
                "payload_json": {
                    "node_id": "qq_send",
                    "target": "group:42",
                    "message": "一点见，明天败者组好好打",
                },
            })
        );

        // 恢复说明必须点名那个委派工具，并带上委派形状的那一行。
        let note = text_only_recovery_note(&body, "一点见，明天败者组好好打", false);
        assert!(note.contains("invoke_plugin"), "got: {note}");
        assert!(note.contains("\"plugin_path\":\"qq\""), "got: {note}");
        assert!(note.contains("\"payload_json\""), "got: {note}");
        assert!(note.contains("group:42"), "got: {note}");

        // `payload` 拼法的委派工具也能用。
        let mut snake = body.clone();
        snake["tools"][1]["function"]["parameters"]["properties"] = json!({
            "plugin_path": { "type": "string" },
            "node_id": { "type": "string" },
            "payload": { "type": "object" },
        });
        let call = concrete_send_call_shape(&snake, "在").expect("a delegated call");
        let parsed: Value = serde_json::from_str(&call.arguments).expect("json");
        assert_eq!(parsed["payload"]["message"], json!("在"));
    }

    /// 部署同时给了同名直接工具（真的一个 `qq_send` 函数工具）：保持旧形状，
    /// 不要再套一层委派。
    #[test]
    fn a_same_name_direct_tool_wins_over_the_delegation() {
        let body = json!({
            "messages": [{
                "role": "user",
                "content": "[turn contract: qq_send 或 suspend] 示例：{\"node_id\":\"qq_send\"} group:42",
            }],
            "tools": [
                {
                    "type": "function",
                    "function": {
                        "name": "qq_send",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "target": { "type": "string" },
                                "message": { "type": "string" },
                            },
                        },
                    },
                },
                {
                    "type": "function",
                    "function": {
                        "name": "invoke_plugin",
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "plugin_path": { "type": "string" },
                                "node_id": { "type": "string" },
                                "payload_json": { "type": "object" },
                            },
                        },
                    },
                },
            ],
        });
        let call = concrete_send_call_shape(&body, "在").expect("the direct call");
        assert_eq!(call.tool, "qq_send");
        let parsed: Value = serde_json::from_str(&call.arguments).expect("json");
        assert_eq!(
            parsed,
            json!({ "node_id": "qq_send", "target": "group:42", "message": "在" })
        );
    }

    /// 委派部署里读不出 `_send` 节点、又没有同名直接工具：宁可不合成，也不能拿
    /// `send_to_session` 这类会话中继工具顶上（它的 `target` 是会话 id）。没有委派
    /// 工具时老形状照旧，一个字不改。
    #[test]
    fn a_delegated_deployment_without_a_readable_send_node_fabricates_nothing() {
        let relay = json!({
            "type": "function",
            "function": {
                "name": "send_to_session",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "target": { "type": "string" },
                        "message": { "type": "string" },
                    },
                },
            },
        });
        let delegation = json!({
            "type": "function",
            "function": {
                "name": "invoke_plugin",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "plugin_path": { "type": "string" },
                        "node_id": { "type": "string" },
                        "payload_json": { "type": "object" },
                    },
                },
            },
        });
        let suspend = json!({
            "type": "function",
            "function": { "name": "suspend", "parameters": { "type": "object" } },
        });

        let no_node = json!({
            "messages": [{ "role": "user", "content": "[turn contract: 调用一个工具，或调用 suspend] group:42" }],
            "tools": [relay.clone(), delegation.clone(), suspend.clone()],
        });
        assert_eq!(concrete_send_call_shape(&no_node, "在"), None);
        assert!(synthesized_send_turn(
            &no_node,
            &LlmMessage {
                content: Some("在".to_string()),
                reasoning_content: None,
                tool_calls: Vec::new(),
            },
        )
        .is_none());

        // 没有委派工具：老形状照旧（挑第一个声明了 `message` 字符串的工具）。
        let old_shape = json!({
            "messages": [{ "role": "user", "content": "group:42" }],
            "tools": [relay, suspend],
        });
        let call = concrete_send_call_shape(&old_shape, "在").expect("the old shape");
        assert_eq!(call.tool, "send_to_session");
        assert_eq!(
            serde_json::from_str::<Value>(&call.arguments).expect("json"),
            json!({ "node_id": "send_to_session", "target": "group:42", "message": "在" })
        );
    }

    /// 生产现场那句短话：模型每轮都只回它，一次都不包进工具调用。
    const ENVELOPE_DRAFT: &str = "一下亏500m，这是打输了还是手滑点错";

    fn delegation_tool_json() -> Value {
        json!({
            "type": "function",
            "function": {
                "name": "invoke_plugin",
                "parameters": {
                    "type": "object",
                    "properties": {
                        "plugin_path": { "type": "string" },
                        "node_id": { "type": "string" },
                        "payload_json": { "type": "object" },
                    },
                },
            },
        })
    }

    fn suspend_tool_json() -> Value {
        json!({
            "type": "function",
            "function": { "name": "suspend", "parameters": { "type": "object" } },
        })
    }

    /// 飞书渠道那种部署的请求体：回复是 content 里的信封，历史里没有
    /// `"node_id":"…_send"` 示例（只有散文里的 `feishu_send`）。
    fn envelope_deployment_body() -> Value {
        json!({
            "messages": [{
                "role": "user",
                "content": "[reply policy: enabled] [reply target: chat:oc_7] [turn contract: 收尾只有两种——在正文里写一行 {\"action\":\"respond\",\"message\":\"<正文>\"}，或调用 suspend] 发送接口是 feishu_send（就在那一行信封里给出）",
            }],
            "tools": [delegation_tool_json(), suspend_tool_json()],
        })
    }

    /// 信封动作只认 JSON 拼法（`"action":"respond"`），动作名还必须是标识符形状。
    #[test]
    fn envelope_action_in_only_reads_a_json_action_string() {
        assert_eq!(
            envelope_action_in(r#"{"action":"respond","message":"x"}"#).as_deref(),
            Some("respond")
        );
        assert_eq!(
            envelope_action_in(r#"{ "action" : "respond" }"#).as_deref(),
            Some("respond")
        );
        // 多个候选取第一个，顺序就是契约示例的顺序。
        assert_eq!(
            envelope_action_in(r#"{"action":"respond"} … {"action":"other"}"#).as_deref(),
            Some("respond")
        );
        assert_eq!(envelope_action_in("action: respond"), None);
        assert_eq!(envelope_action_in(r#"{"action":""}"#), None);
        assert_eq!(envelope_action_in(r#"{"action":"respond now"}"#), None);
        assert_eq!(envelope_action_in("没有信封"), None);
    }

    /// 信封动作只从带 `turn contract` 的那条消息里读，而且信封要带着 `"message"`
    /// 那一半：无关的 `"action":"…"` 不该被当成本轮该用的信封。
    #[test]
    fn find_envelope_action_reads_the_turn_contract_envelope() {
        let body = envelope_deployment_body();
        assert_eq!(find_envelope_action(&body).as_deref(), Some("respond"));

        // 多模态 parts 里出现也一样。
        let parts = json!({
            "messages": [{
                "role": "user",
                "content": [
                    { "type": "text", "text": "[turn contract: 写 {\"action\":\"respond\",\"message\":\"<正文>\"}]" },
                ],
            }],
        });
        assert_eq!(find_envelope_action(&parts).as_deref(), Some("respond"));

        // 没有 turn contract 的历史不读：普通散文里的 `"action"` 不是本轮的收尾约定。
        assert_eq!(
            find_envelope_action(&json!({
                "messages": [{
                    "role": "user",
                    "content": "示例：{\"action\":\"respond\",\"message\":\"hi\"}",
                }],
            })),
            None
        );
        // 信封缺 `"message"` 那一半：不认。
        assert_eq!(
            find_envelope_action(&json!({
                "messages": [{
                    "role": "user",
                    "content": "[turn contract: 用 {\"action\":\"respond\"} 回复]",
                }],
            })),
            None
        );
        assert_eq!(find_envelope_action(&json!({ "messages": 7 })), None);
        assert_eq!(find_envelope_action(&json!({})), None);
    }

    /// 信封部署的恢复说明必须给出一整行可照抄的信封；读不出动作时退回原来的
    /// 话术，一个字都不变。
    #[test]
    fn the_recovery_note_carries_the_content_envelope_when_the_contract_defines_one() {
        let body = envelope_deployment_body();
        let first = text_only_recovery_note(&body, ENVELOPE_DRAFT, false);
        assert!(first.contains(TEXT_ONLY_TURN_NOTE));
        assert!(first.contains("没有任何工具调用"));
        assert!(first.contains("不是函数工具"), "got: {first}");
        assert!(
            first.contains(&format!(
                "{{\"action\":\"respond\",\"message\":{}}}",
                json!(ENVELOPE_DRAFT)
            )),
            "got: {first}"
        );

        let last = text_only_recovery_note(&body, ENVELOPE_DRAFT, true);
        assert!(last.contains(TEXT_ONLY_TURN_NOTE_FINAL));
        assert!(last.contains("\"action\":\"respond\""), "got: {last}");

        // 读不出信封动作：行为与从前逐字节一致。
        let no_envelope = json!({
            "messages": [{
                "role": "user",
                "content": "[reply policy: enabled] [reply target: chat:oc_7] [turn contract: 收尾只有两种——调用 invoke_plugin 委派一次，或调用 suspend]",
            }],
            "tools": [delegation_tool_json(), suspend_tool_json()],
        });
        assert_eq!(
            text_only_recovery_note(&no_envelope, ENVELOPE_DRAFT, false),
            TEXT_ONLY_TURN_NOTE
        );
        assert_eq!(
            text_only_recovery_note(&no_envelope, ENVELOPE_DRAFT, true),
            TEXT_ONLY_TURN_NOTE_FINAL
        );
    }

    /// 兜底：读得出信封动作就把草稿包成那个信封（工具调用保持为空）；草稿空白或
    /// 读不出动作时不合成，正文原样交回。
    #[test]
    fn synthesized_envelope_turn_wraps_the_draft_and_needs_a_readable_action() {
        let body = envelope_deployment_body();
        let message = LlmMessage {
            content: Some(ENVELOPE_DRAFT.to_string()),
            reasoning_content: Some("thinking".to_string()),
            tool_calls: Vec::new(),
        };
        let synthesized = synthesized_envelope_turn(&body, &message).expect("the envelope");
        assert!(
            synthesized.tool_calls.is_empty(),
            "the envelope is content, not a function call"
        );
        assert_eq!(synthesized.reasoning_content.as_deref(), Some("thinking"));
        let content = synthesized.content.expect("content");
        let parsed: Value = serde_json::from_str(&content).expect("the envelope is json");
        assert_eq!(
            parsed,
            json!({ "action": "respond", "message": ENVELOPE_DRAFT })
        );

        for blank in [
            LlmMessage {
                content: Some("   ".to_string()),
                reasoning_content: None,
                tool_calls: Vec::new(),
            },
            LlmMessage {
                content: None,
                reasoning_content: None,
                tool_calls: Vec::new(),
            },
        ] {
            assert!(synthesized_envelope_turn(&body, &blank).is_none());
        }

        let no_envelope = json!({
            "messages": [{
                "role": "user",
                "content": "[turn contract: 调用 invoke_plugin 委派一次，或调用 suspend]",
            }],
            "tools": [delegation_tool_json(), suspend_tool_json()],
        });
        assert!(synthesized_envelope_turn(&no_envelope, &message).is_none());
    }

    /// 发送调用路径优先：同一个请求里既有可合成的委派调用、又写明了信封，走调用。
    #[test]
    fn a_synthesizable_send_call_wins_over_the_content_envelope() {
        let body = json!({
            "messages": [{
                "role": "user",
                "content": "[reply target: group:7] [turn contract: 收尾只有两种——用 invoke_plugin 委派一次 {\"plugin_path\":\"qq\",\"node_id\":\"qq_send\"}，或在正文里写一行 {\"action\":\"respond\",\"message\":\"<正文>\"}]",
            }],
            "tools": [delegation_tool_json(), suspend_tool_json()],
        });
        assert!(
            find_envelope_action(&body).is_some(),
            "the envelope is readable here, it just must not win"
        );
        let call = concrete_send_call_shape(&body, "在").expect("the delegated call");
        assert_eq!(call.tool, "invoke_plugin");
        let note = text_only_recovery_note(&body, "在", false);
        assert!(note.contains("invoke_plugin"), "got: {note}");
        assert!(!note.contains("\"action\""), "the send call must win: {note}");
        let synthesized = synthesized_send_turn(
            &body,
            &LlmMessage {
                content: Some("在".to_string()),
                reasoning_content: None,
                tool_calls: Vec::new(),
            },
        )
        .expect("the send call");
        assert!(!synthesized.tool_calls.is_empty());
    }

    /// 一次 DSML 工具目录（kernel 的新协议：工具目录走消息文本，没有 `tools` 数组）。
    fn dsml_catalog_body() -> Value {
        json!({
            "messages": [
                {
                    "role": "system",
                    "content": "TOOL PROTOCOL — 每轮的最后一条消息是一个工具调用信封。\nAVAILABLE TOOLS — `tool` (parameters):\n- `qq_send` — Send a message to a QQ group or private chat. (target, message)\n- `send_to_session` — Relay a message to another session. (target, message)\n- `web_fetch` — Fetch a URL. (url)\n- `suspend` — End this turn. Call it after your last message; text alone never ends a turn.\nEND OF TURN — call `suspend` after your last send."
                },
                {
                    "role": "user",
                    "content": "[reply target: group:42] [turn contract: 收尾只有两种：qq_send 或 suspend] 在？"
                }
            ]
        })
    }

    /// 目录里那一行：`- \`<name>\` — <desc> (<params>)`；收尾工具那行没有括号。
    #[test]
    fn dsml_tool_line_reads_the_catalog_shape() {
        let tool = dsml_tool_line(
            "- `qq_send` — Send a message to a QQ group or private chat. (target, message)",
        )
        .expect("a tool line");
        assert_eq!(tool.name, "qq_send");
        assert_eq!(
            tool.params,
            vec!["target".to_string(), "message".to_string()]
        );

        // 写了类型标注时只取名字那一段。
        let typed = dsml_tool_line("- `qq_send` — Send. (target: string, message: string)")
            .expect("a typed tool line");
        assert_eq!(
            typed.params,
            vec!["target".to_string(), "message".to_string()]
        );

        // 收尾工具那行没有括号：没有参数。
        let end = dsml_tool_line(
            "- `suspend` — End this turn. Call it after your last message; text alone never ends a turn.",
        )
        .expect("the end tool line");
        assert_eq!(end.name, "suspend");
        assert!(end.params.is_empty());
        assert!(is_end_tool_name(&end.name));

        // 不是目录条目的行：头部那行、END OF TURN 段、普通项目符号。
        assert!(dsml_tool_line("AVAILABLE TOOLS — `tool` (parameters):").is_none());
        assert!(dsml_tool_line("END OF TURN — call `suspend` when you are done.").is_none());
        assert!(dsml_tool_line("- 普通的一条").is_none());
        assert!(dsml_tool_line("- `bad name` — x").is_none());
        assert!(dsml_tool_line("").is_none());
    }

    /// `tools` 数组不在、目录改成文本之后，agent 轮的所有判据必须照样成立：
    /// 否则纯正文恢复一次都不会发生，kernel 那边就是一个 `no_tool_call` 死轮。
    #[test]
    fn the_dsml_catalog_replaces_the_tools_array() {
        let body = dsml_catalog_body();
        assert!(dsml_deployment(&body));
        assert!(declares_end_tool(&body));
        // 老读法读不到（`tools` 数组真的不在）。
        assert!(find_send_tool(&body).is_none());
        // 发送节点是目录里那个 `…_send`，不是会话中继。
        assert_eq!(find_dsml_send_tool(&body).as_deref(), Some("qq_send"));
        let call = concrete_send_call_shape(&body, "在呢").expect("a dsml call");
        assert_eq!(call.tool, "qq_send");
        assert_eq!(
            serde_json::from_str::<Value>(&call.arguments).expect("json"),
            json!({ "node_id": "qq_send", "target": "group:42", "message": "在呢" })
        );

        // 纯正文的一轮要能被判成可恢复。
        let text_only = LlmMessage {
            content: Some("在呢".to_string()),
            reasoning_content: None,
            tool_calls: Vec::new(),
        };
        assert!(is_recoverable_text_only_turn(&body, &text_only));

        // 当前方言（shared parser）带着一个调用：这一轮已经收尾了，不许再问一次。
        let closed = LlmMessage {
            content: Some(
                "<|DSML|calls>\n\
                 <|DSML|invoke name=\"qq_send\">\n\
                 <|DSML|parameter name=\"target\" string=\"true\">group:42</|DSML|parameter>\n\
                 <|DSML|parameter name=\"message\" string=\"true\">在呢</|DSML|parameter>\n\
                 </|DSML|invoke>\n\
                 </|DSML|calls>"
                    .to_string(),
            ),
            reasoning_content: None,
            tool_calls: Vec::new(),
        };
        assert!(!is_recoverable_text_only_turn(&body, &closed));

        // 旧 JSON 信封也要继续兼容。
        let legacy = LlmMessage {
            content: Some(dsml_call_line("{\"node_id\":\"qq_send\"}")),
            reasoning_content: None,
            tool_calls: Vec::new(),
        };
        assert!(!is_recoverable_text_only_turn(&body, &legacy));

        // 全角/双管道是 parser 接受的写法，provider 不能又判成“纯正文”。
        let fullwidth = LlmMessage {
            content: Some(
                "<｜｜DSML｜｜ calls>\n\
                 <｜｜DSML｜｜ invoke name=\"qq_send\">\n\
                 <｜｜DSML｜｜ parameter name=\"target\" string=\"true\">group:42</｜｜DSML｜｜ parameter>\n\
                 </｜｜DSML｜｜ invoke>\n\
                 </｜｜DSML｜｜ calls>"
                    .to_string(),
            ),
            reasoning_content: None,
            tool_calls: Vec::new(),
        };
        assert!(!is_recoverable_text_only_turn(&body, &fullwidth));

        // 真正解析不出来的（没有 invoke 名字）：kernel 会丢掉它，正好该被恢复。
        let mangled = LlmMessage {
            content: Some(
                "<|DSML|invoke><|DSML|parameter name=\"a\">b</|DSML|parameter></|DSML|invoke>"
                    .to_string(),
            ),
            reasoning_content: None,
            tool_calls: Vec::new(),
        };
        assert!(is_recoverable_text_only_turn(&body, &mangled));
    }

    /// DSML 部署的恢复说明与最后兜底都换成正文里的那个信封，而且拼法跟
    /// [`concrete_send_call_shape`] 一模一样。
    #[test]
    fn the_dsml_recovery_note_and_last_resort_use_the_content_envelope() {
        let body = dsml_catalog_body();
        let line = dsml_call_line(
            "{\"node_id\":\"qq_send\",\"target\":\"group:42\",\"message\":\"在呢\"}",
        );
        let note = text_only_recovery_note(&body, "在呢", false);
        assert!(note.contains(TEXT_ONLY_TURN_NOTE));
        assert!(note.contains(&line), "got: {note}");
        let escalated = text_only_recovery_note(&body, "在呢", true);
        assert!(escalated.contains(&line), "got: {escalated}");

        let message = LlmMessage {
            content: Some("在呢".to_string()),
            reasoning_content: Some("thinking".to_string()),
            tool_calls: Vec::new(),
        };
        let synthesized = synthesized_send_turn(&body, &message).expect("the dsml envelope");
        assert!(
            synthesized.tool_calls.is_empty(),
            "the kernel parses calls out of content now; a tool_calls entry would be ignored"
        );
        assert_eq!(synthesized.content.as_deref(), Some(line.as_str()));
        assert_eq!(synthesized.reasoning_content.as_deref(), Some("thinking"));

        // 目录里没一个 `…_send`（或读不出会话地址）：什么也不合成。
        let no_send_tool = json!({
            "messages": [{
                "role": "system",
                "content": "- `send_to_session` — Relay. (target, message)\n- `suspend` — End this turn."
            }, {
                "role": "user",
                "content": "[reply target: group:42]"
            }],
        });
        assert_eq!(concrete_send_call_shape(&no_send_tool, "在呢"), None);
        assert!(synthesized_send_turn(&no_send_tool, &message).is_none());
        assert_eq!(
            text_only_recovery_note(&no_send_tool, "在呢", false),
            TEXT_ONLY_TURN_NOTE
        );
    }
}
