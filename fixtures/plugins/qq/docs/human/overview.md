# QQ Plugin (OneBot v11)

QQ adapter using the NoneBot (OneBot v11) protocol.

## Nodes

### `qq_entry`
Legacy multi-action node: configure, send, status, call.

### `qq_serve`
Start an HTTP server (and the message poller) to receive OneBot v11 message events.
Configure your OneBot client to POST events to `http://<host>:<port>/onebot/event`.

Supports grayscale testing via `allow_groups` whitelist (`block_groups` wins over it).
`{"node_id":"qq_serve","action":"stop"}` stops the server and the poller.

`qq_serve` / `qq_ws_serve` 是**真实节点**（`handle()` 分发、`list_nodes` 可见），
所以文档里必须写成 `node_doc(...)`：`task_node_doc(...)` 落的是任务节点区，
kernel 不算进「已文档节点」，于是 `declared_nodes` 有 16 个、产物只有 14 个，
reload 直接被 `ABI mismatch … docs mismatch: expected 16 nodes, got 14` 拒绝。
`mod declared_node_docs_tests::docs_value_documents_every_declared_node` 就是这条
约束的回归测试（declared_nodes 从 `Cargo.toml` 原地读）。

### `qq_ws_serve`
Start a WebSocket server for the OneBot v11 reverse WS connection.
Configure your OneBot client (e.g. Napcat) to connect as a WebSocket client to `ws://<host>:<port>/` (default port 8002).
Inbound WS event frames go through the same dedup / grayscale whitelist / envelope path as `qq_serve`.
Send `{"node_id":"qq_ws_serve","action":"stop"}` to stop the server and release the port; repeated start is idempotent.

### 消息泵线程（poller）

`qq_serve` / `qq_ws_serve` 启动时会拉起一条 poller 线程（`start_agent_poller`）：每 5 秒 drain 一次
`MESSAGE_QUEUE`，把消息包成 envelope 后 `agent_trigger` 给 kernel。它只起一条（`POLLER_STARTED`）。

**stop 必须把它 join 掉**：两个 Task 节点的 `stop` 分支都会调 `stop_agent_poller()`（置
`POLLER_SHUTDOWN` → join → 复位 `POLLER_STARTED`）。2026-10-27 之前这条线程没有退出路径，
`reload /qq` 会 `dlclose` 掉它正在执行的 `qq.so`，导致 SIGSEGV；顺便也会让新旧两个 poller
同时 drain。睡眠是 100ms 分片，所以 stop 最多等一个分片就返回。

### `qq_fetch_messages`
Fetch queued incoming messages. The agent polls this node to check for new messages.
Returns all queued messages and drains the queue.

`messages` keeps its old shape (the bare `IncomingMessage` list, byte-for-byte
unchanged for existing callers), and **every** message also comes back in
`data.items` with the same per-turn context the live poller sends — the items are
built by the very same `build_envelope` that `start_agent_poller` uses, so the
two paths cannot drift:

```json
{
  "node_id": "qq_fetch_messages",
  "data": {
    "items": [
      {
        "index": 0,
        "display": "[QQ group from 123456 (user 789 msg=1)]: hello",
        "reply_target": "group:123456",
        "notes": "[reply policy: …] [reply target: group:123456] [now: 11-29 11:02] [turn contract: …]",
        "policy_enabled": false
      }
    ]
  },
  "messages": [{ "message_type": "group", "sender_id": "123456", "message": "hello", "…": "…" }]
}
```

**为什么要有它**：裸消息只有正文和发送者。模型拿不到字面量 `reply_target`，
就照消息头的裸 uid 抄 `target`，`qq_send` 直接报 `invalid target '…'`；也拿不到
「这一轮必须以工具调用收尾」的契约，于是把一句吐槽写成正文交上去——runtime 判
`no_tool_call`，整轮丢弃，群里一个字也看不到。`notes` 正是每轮都在场、又不写进
history 的那个槽位：`[reply policy: …]` + `[reply target: …]` +
`[now: MM-DD HH:MM]`（本地时间，回答"现在几点 / 这条几点发的"用）+
`[turn contract: …]`（含可照抄的 `qq_send` / `suspend` 调用形状，点名事实回答
也必须走 message，并写明只写正文不会被转发、也不会补发）。`display` 是可直接当
用户消息用的渲染结果，
`policy_enabled` 是渠道侧的机器事实（本群是否允许发言）。

### `qq_send`
Send a message to a QQ group or private chat.

**出站 @（2026-10-27）**：`message` 里写 `@[id=<qq>]`（或 `@[id=<qq>,name=…]`）会被转成 OneBot 的
`[CQ:at,qq=<qq>]` at 段，也就是真正圈人。发送者的 QQ 号就在消息头 `(user <uid>)` 里，所以
「圈一下刚才说话的人」= ``@[id=<uid>] 收到``。没有 id 的裸 `@昵称` 原样当文字发出；`@[id=abc]`
这类畸形标记同样原样保留，不会吞字。`reply_to` 仍然排在 at 段之前（`[CQ:reply,…][CQ:at,…]`）。

### `qq_get_sent`
读回 bot 自己发出去的消息。

每次 `qq_send` **成功**发送后追加一行到 `data/qq_sent/<群号>.jsonl`（私聊写
`private-<uid>.jsonl`），内容是 `{target, message, at_ms, msg_id}`。写盘失败只打
一行日志，不影响发送结果——记录是旁路，已经发出去的消息不能因此被报成失败。

```json
{ "node_id": "qq_get_sent", "group": "<群号>" }
```

返回最近 `limit` 条（缺省 50，上限 500）的 `{ok, data:{group, limit, count, items}}`，
`items` 按时间升序（最旧在前），每条 `{target, message, at_ms, msg_id}`（`msg_id` 渠道
没给就是 `null`）。文件不存在时是空数组而不是报错。

只读 `qq_send` 自己写的那条路径：文件名永远由群号（清洗后）拼出来，节点没有 path
参数，所以既不接受任意文件路径，也不会目录穿越。

### `qq_count_messages`
数某个会话桶里有多少条入站消息（可选时间区间）。

每条**去重之后**的入站消息都会追加一行到 `data/qq_events/<bucket>.jsonl`
（群用群号，私聊用 `private-<uid>`），内容是
`{bucket, group, user_id, msg_id, at_ms}`；写盘失败只打一行日志，不影响收消息
（和 `data/qq_sent/` 的约定一致，记录是旁路）。

```json
{ "node_id": "qq_count_messages", "group": "<群号>", "since": "2023-11-14", "until": 1700000200000 }
```

- `group` 必填：群号（`group:<id>` 也认），私聊传 `private-<uid>`。
- `since` / `until` 可选，两端都含：可以是 unix ms（数字或数字字符串），也可以是
  `YYYY-MM-DD` 或 `YYYY-MM-DD HH:MM:SS`——日期字符串一律按 **UTC** 解析。
- 返回 `{ok, data:{group, count, first_ms, last_ms}}`，`first_ms` / `last_ms` 是区间内
  最早 / 最晚那一条的 `at_ms`（0 条时为 `null`）。
- **文件不存在 = 0 条，不是错误**；坏行跳过，一条坏记录不会让整份日志读不出来。
  只读 `qq_events/` 下那一条固定路径，不触网，也不接受任意文件名。

### `qq_recall`
按 `message_id` 撤回 bot **自己发的**消息（OneBot v11 `delete_msg`）。

```json
{ "node_id": "qq_recall", "message_id": 4242 }
```

`message_id` 是必填项，**字符串和数字都接受**；消息头里的 `msg=<id>` 整串抄过来
也行（`"msg=4242"`）。同一个 id 有三个出处：入站消息头的 `msg=<id>`、
`qq_send` 返回的 `data.message_id`、`qq_get_sent` 的 `items[].msg_id`。

- 成功 → `{ok: true, message: "recalled message 4242", data: <delete_msg 原始响应>}`。
- 失败 → `{ok: false, message: "failed to recall message 4242", data: {message_id: 4242},
  error: "<上游原文>"}`。不是自己发的、消息已不存在、上游超时都走这一条，`error`
  里是上游原话（`OneBot API error (retcode=…): <wording>` 或 `HTTP POST <url>: …`），
  调用方据此判断是放弃还是换个 id——所以失败仍然是**回答**，不是本地 `Err`。
- 能当整数就发整数（go-cqhttp / NapCat 按 int 解析 `message_id`），非数字 id 原样
  发字符串。

不经过回复策略闸门：撤回是自己的清理动作，不是在本群发言。

### `qq_get_msg`
按 `message_id` 反查一条消息的完整消息体（OneBot v11 `get_msg`）——**引用段（reply）
里那条原消息**的正文与图片。

```json
{ "node_id": "qq_get_msg", "message_id": 4242 }
```

为什么要有它：入站消息里的引用只渲染成 `[reply to msg_id=<id>]`，被引用那条消息说了
什么、图是什么，模型一律看不到，只能猜；而被引用的往往正是“这张图是啥”。

`message_id` 必填，**字符串和数字都接受**，消息头里的 `msg=<id>` 整串也认（与
`qq_recall` 共用同一套归一化）。

- 成功 → `{ok: true, message: "message 4242: 12 chars, 1 image(s)",
  data: {message_id, text, images}}`。`text` 用与入站消息**同一套**渲染器（
  `extract_message_info`）：图片是 `[image: <url>]`、引用段是 `[reply to msg_id=<id>]`；
  `images` 复用 `collect_image_urls`，就是正文里那些 URL——kernel 据此下载并内联成
  多模态 content part，所以**被引用的图片也看得见**。
- 失败 → `{ok: false, message: "failed to read message 4242", data: {message_id: 4242},
  error: "<上游原文>"}`。三种都走这一条：消息已不存在 / 被撤回、上游 `retcode` 非 0
  （有些后端 `status: ok` 但 `retcode` 非 0）、传输失败或超时。`error` 里是上游原话
  （`OneBot API error (retcode=…): <wording>` 或 `HTTP POST <url>: …`），调用方据此
  判断是放弃还是换个 id——失败仍然是**回答**，不是本地 `Err`。

只读操作：不经过回复策略闸门，也不发任何消息。

## LunaBot 消息中转

LunaBot 作为 OneBot 消息的主处理器，CordisClaw 作为 fallback：

```
QQ消息 → OneBot客户端
              │
              ▼
         LunaBot (主处理器)
              │
         ┌────┴────┐
         │ 匹配成功  │ 匹配失败
         ▼         ▼
     LunaBot    CordisClaw
     直接回复    qq_serve
                (:8080/onebot/event)
                     │
                     ▼
              Agent 判断意图
              (是否对机器人说话)
                     │
              ┌──────┴──────┐
              │ 是          │ 否
              ▼             ▼
         qq_send 回复    返回 suspend
                        (会话挂起)
```

LunaBot 以 OneBot 消息流原样转发，隐藏自身中转身份。
CordisClaw 不知道消息经过了 LunaBot — 它看到的就是普通 QQ 群消息。

## 配置示例

```json
{
  "node_id": "qq_serve",
  "payload": {
    "port": 8080,
    "onebot_url": "http://127.0.0.1:5700",
    "allow_groups": ["123456789"]
  }
}
```

### `qq_get_group_members`
Raw `get_group_member_list` passthrough for `target: group:<id>`. Agent-accessible
since 5.2.40 — before that the node had no node_doc at all, so the tool firewall
answered `Agent is not allowed to call qq::qq_get_group_members` and the model
used to report it as "this API is closed to me".

### `qq_get_group_roles`
Compact role summary for `target: group:<id>`: `{owner, admins, member_count,
source}`. Aggregates `get_group_member_list` (`role` = `owner`/`admin`/`member`);
when the member list carries no owner it falls back to `get_group_info_ex`
(`extInfo.groupOwnerId.memberUin`).

### `qq_get_forward_msg`
读合并转发（合并聊天记录）正文。入站事件里只有一个 `[chat history: id=<id>]`，把那个 id 传进来
就得到可读文本：每个节点一行 `<昵称>: <正文>`，昵称取群名片 → 昵称 → `未知`，图片 / 表情 /
@ / 语音 / 视频 / 文件 / 引用渲染成 `[图片] [表情] [@<qq>] [语音] [视频] [文件: <name>] [引用]`。

节点正文按 `content` → `message` → `raw_message` 顺序取第一个非空结果。NapCat 经常把正文放在
`message`（段数组）或 `raw_message`（CQ 码字符串）里，只读 `content` 会让每条都变成
`昵称: ` 后面一片空。字符串正文直接 trim 后返回。

### `qq_fetch_image_url`
把入站消息里的**裸图片链接**落盘成本地文件，好让随后的 `view_image` 有东西可看。

```json
{ "node_id": "qq_fetch_image_url", "url": "https://multimedia.nt.qq.com.cn/download?appid=1407&fileid=abc&rkey=xyz" }
```

用途：QQ 图片只能拿到 URL 时（被引用消息的 `[image: <url>]`、`qq_get_msg` 的
`data.images`、旧消息里的裸链接），先落盘再看——kernel 只把**本轮**内联的图变成多模态
content part，这一轮过去，那条 URL 再也换不回一张能看的图。

- 出参：`{ok, path, sha256, bytes, mime, error}`；`path` 是 `data/media/<sha256>.<ext>`，
  `mime` 按文件头嗅探（png/jpeg/gif/webp/bmp，认不出是 `application/octet-stream` → `.bin`）。
- 内容寻址：先算 sha256。同一份字节只会存在一个文件（文件名就是 sha256），二次调用
  复用同一路径；写入走「临时文件 + rename」，半截文件不会被当成已缓存复用。
- 只接受 http/https 的 QQ 图床：`*.qq.com`、`*.qq.com.cn`（`multimedia.nt.qq.com.cn`）、
  `*.qpic.cn`（`gchat.qpic.cn` / `c2cpicdw.qpic.cn`）、`*.ugcimg.cn`（`pic.ugcimg.cn` /
  `qq.ugcimg.cn`，QQ 小程序卡片封面用的腾讯 UGC 图床）。其它域名一律拒绝，`error` 以
  `outside:` 开头——这个节点不能变成任意 SSRF 出口。
- 20 秒超时；超过 12MB 直接拒绝（先看 `Content-Length`，再按上限截断读）。
- 401/403 = `rkey expired or forbidden`（QQ 图床链接带时效）：重试同一个链接没有意义，
  请对方重发；404 与其它状态码各有自己的文案。
- 下载失败（域名不对 / 链接过期 / 图太大 / 传输错误）都是 **`ok:false` + `error`**，不是
  本地异常：调用方要的是事实，好决定是放弃还是请人重发。

### `qq_get_reply_policy` / `qq_set_reply_policy`
Read/persist the **reply gate** used for every inbound message. The policy lives
in `data/qq_reply_policy.json` (explicit `data_dir` payload →
`$CORDIS_FIXTURES_ROOT/../data` → cwd-relative `data/`) and is shipped to the
model as a `[reply policy: …]` first line on every message. Changing it takes
effect on the next message — no rebuild, no restart. An empty policy is rejected.

### `qq_group_requests`
List / approve / reject OneBot v11 **group requests** — 加群申请（`sub_type: add`）与
邀请入群（`sub_type: invite`）。

`handle_onebot_event` 以前对 `post_type != "message"` 直接 `return`，邀请/加群请求被整个
丢掉：bot 既看不到也答不了。现在 `post_type == "request"` 且 `request_type == "group"`
的事件会被收进进程内的待处理队列（按 `flag` 去重，最多保留最近 32 条，最旧的先淘汰），
然后照旧 `return` —— message 路径逐字节不变，请求也不进 `MESSAGE_QUEUE`。

```json
{ "node_id": "qq_group_requests", "action": "list" }
{ "node_id": "qq_group_requests", "action": "approve", "flag": "<flag>" }
{ "node_id": "qq_group_requests", "action": "reject", "flag": "<flag>", "reason": "不认识" }
```

- `list`（缺省）：`{count, requests:[{flag, sub_type, group_id, user_id, comment, time_ms}]}`。
  `comment` 是清洗过的验证消息（控制字符变空格、空白折叠、截断到 200 字符）。
- `approve` / `reject`：调 OneBot `set_group_add_request`（`flag` / `sub_type` / `approve`
  / 可选 `reason`），**只有成功才**把请求从队列移除；API 报错时请求留在队列里可重试。
- `flag` 不存在或缺失 → 明确报错（`no pending group request with flag '…'` /
  `flag is required to …`），不触网。

队列是进程内状态：插件 reload 后要等 OneBot 重投（重复投递只刷新同一条，不会刷屏）。

## Agent 意图判断规则

门控规则的**唯一权威**是每条入站消息首行的 `[reply policy: …]`（5.2.40 之前是
插件 `system_hint` 里硬编码的 `IS directed at it ONLY if …`）。没有该行时退回
保守默认：显式 @ / 点名 "bot"、"Bot"、"机器人" 才响应；其余一律 suspend。

### 自 @ 标记（2026-10-27）

模型不能凭 QQ 号判断「这条 @ 的是不是我」——以前 prompt 里根本没有 bot 自己的号，
于是它会把 `@[id=3832224285,name=3832224285]` 当成别人，答「@ 的不是我」。

现在 `OneBotEvent.self_id`（OneBot v11 每个事件都带，NapCat 用
`selfInfo.uin` 填）进到 ingest，@ 到 bot 自己的那条渲染成
`@[id=<qq>,self,name=<n>]`（裸形式 `@[id=<qq>]` → `@[id=<qq>,self]`）。
`system_hint` 里有一条静态规则说明 `self` 标记 = 你。

代价：**没有 @ 的消息逐字节不变**，只有 @ 到 bot 的消息在每个 `@[id=…` 上多
5 个字符；`self_id` 常驻事件、不需要配置，所以每轮 prompt 没有新增行，
prefix cache 行为不变。事件里缺 `self_id`（非标准 adapter）时不加标记，
退化成改之前的行为。

默认策略（可在群里让 bot 用 `qq_set_reply_policy` 改）：

> Decide for yourself, from the conversation context, whether this message needs an
> answer from you. Answer when it is addressed to you ("bot"/"Bot"/"机器人", or an
> @mention carrying the `self` marker — that marker means the mention is you),
> AND ALSO when the context makes it clear the sender is talking to you:
> it continues a thread you are part of, asks you to do or explain something, or
> someone in the group explicitly wants your answer — even without naming you. Stay
> silent for conversation between other people, memes/stickers, and statements that
> do not involve you; do not hijack someone else's thread. If it is genuinely
> ambiguous, prefer silence.

以下情况默认返回 suspend（会话挂起）：
- 群友之间的闲聊
- 表情、贴纸、单字回复
- 不涉及机器人的陈述

## 谁能改策略 / 记忆

改某个群的策略或记忆，要求发起人是**该群的群主或管理员**（角色取自 `get_group_member_list`，10 分钟缓存）；改全局默认策略只认 `data/qq_operators.json` 白名单。角色查不到（bot 没权限、接口失败）一律拒绝。

"谁在要求"不是模型自己说的：kernel 会把本轮的 `actor` 注入每次 `invoke_plugin` 的 `payload.__meta`（模型传入的同名字段会被覆盖），插件据此判权。CLI / 运维直接 invoke 没有 `__meta`，视为操作员并记审计。

## 每群策略 + 每群记忆

两件事都落在 `data/`，由 agent 自己写，**下一条消息即生效**（不改 Rust、不重建、不重启）：

| 文件 | 内容 |
|---|---|
| `data/qq_reply_policies.json` | `{default, groups{gid}}`，每项 `{enabled, policy, …}`；老的 `qq_reply_policy.json` 仍当 default 读 |
| `data/qq_group_memory.json` | `{gid: {memory, …}}`，每群备忘无长度上限（只建议写长期的） |

四种 mode：`quiet`（只 @/点名）· `balanced`（语境判断，默认）· `chatty`（主动参与，不抢别人的话头）· `one_on_one`（当私聊，必答）。节点：`qq_set_reply_policy {group?, mode?, policy?}` / `qq_get_reply_policy {group?}`（返回实际生效的 `source`）/ `qq_get_group_memory` / `qq_set_group_memory`。

每条消息首行 `[reply policy: <enabled|disabled> — <text>]`，写过记忆的群再加一条
`[group memory: <N> 字已保存, …]` 指针（正文由模型自己调 `qq_get_group_memory` 读，
不随每条消息下发）。末尾还会附上本轮的工具契约（必须调 `qq_send` 或 `suspend` 收尾），
契约里带**可照抄的调用形状** `{"node_id":"qq_send","target":"group:123456","message":"<你要说的话>"}`
——那个 target 是**字面量** `group:<群号>` / `private:<QQ号>`（就是 `data.items[].reply_target`
的那个值），不是 `<上面的 reply target>` 这类占位符：写占位符，模型只能原样抄去调 `qq_send`，
换回 `expected 'group:<id>' or 'private:<id>'`，一次失败的发送白烧一轮，而发不出去正是把它推回
裸正文、整轮判 `no_tool_call` 的那条路。
（不说话 / 不许发言 / 被禁言用 `{"node_id":"suspend"}` 收尾），并写明只写正文时运行时不转发、
不补发，整轮按 `no_tool_call` 丢弃。长会话（卡片离生成点几百轮）靠这一段才记得住参数名。

契约之前还有一条 `[now: MM-DD HH:MM]`（本地时间，`format_sent_at(now_ms())` 生成）：
消息头里的时间是**那条消息**的发送时间，从来没有"现在几点"。所以"这条几点发的 / 现在几点 /
是谁说的 / 消息 id 是多少"这类事实题以前只能靠猜——线上第 68 轮模型猜成"现在系统时间差不多
北京时间11点"，然后把答案写成正文、一次工具都没调，整轮按 `no_tool_call` 丢弃。现在这些事实
都有出处：发送时间在消息头、`now` 在 notes、发言人名字与 `msg=<id>` 也在消息头；答案照样算
发言，必须走 `qq_send` 的 message（契约里点名了这一类）。`now` 排在契约**之前**，契约仍然是
notes 的最后一段，且契约里没有 `[`。

还有一类更隐蔽的 `no_tool_call`：模型判断"这条不该我答"时，把这个**判断本身**写成了
旁白（"我在""我插不上嘴""你们聊你们的""我只是在旁听"）。旁白也是正文——运行时一样
不转发、也不会补发，整轮同样按 `no_tool_call` 丢弃；失败样例的原句就是
`我在啊，就是你们聊跑刀吃包我插不上嘴`。所以契约点名"沉默就直接 suspend，不要写旁白"：
该沉默的那一轮，收尾动作是 `{"node_id":"suspend"}`，不是一句解释自己为什么没出声的正文。

和旁白同源的还有一类**推脱 / 交还问题**：模型判断"这不该我答"，于是把这句话本身当成结论交上去，
原句比如 `我又不在学校，问他们呗`。它看着像"我没说话"，其实已经发言了——运行时一样不转发、不补发，
整轮同样按 `no_tool_call` 丢弃。以前契约只枚举了旁白、一行玩笑、事实回答这几类，从没说过收尾**只有两种**，
所以模型以为还有第三种"把问题推回去"的收尾方式。现在契约里写明：收尾只有两种，`qq_send` 或 `suspend`，
没有第三种——把问题推回给对方、顺口评一句、声明自己不掺和（"这得问他""我不清楚"）一样算发言，照样要
放进 `qq_send` 的 message；不想出声就直接 suspend。

还有一类和推脱同源、但更隐蔽的 `no_tool_call`：**对别人那条消息本身的反应**——附和、共鸣、
评价它说得太少（"我也想知道""扔俩字就没下文了""同问""是啊"）。这类最容易被漏掉，
因为它读起来像"我没在跟谁说话"：话不是对着我说的，也没人要求我答什么，于是模型就以为
"那就不用发消息"——可这句话本来就是对群里说的。跟旁白、推脱一样，运行时不会转发、
也不会补发，整轮照样按 `no_tool_call` 丢弃。失败样例的原句就是
`我也想知道，扔俩字就没下文了`。所以契约现在把这一类单独点名：反应也是发言，
照样要放进 `qq_send` 的 message；不想出声就直接 suspend。

最要紧的一课是**枚举本身**失灵（线上第 450 轮）：模型对一句故事回了一句接梗
`开车一回头人没了，这画面太熟了`，写成裸正文交上去，整轮被判 `no_tool_call` 丢掉。
它不属于旁白、推脱、附和任何一类的**原句**——它是新的味道：接别人的梗、把对方那句
复述一遍再补一句画面感的玩笑。而契约以前是**按类枚举**的（每一类都写"这一类也算发言"，
只有末尾一句"以上只是例子，不是清单"），模型读到的其实是"单子上的才要放进 message"。
每补一类都是打地鼠：下一轮总有一种新的味道落在单子外面。

所以契约的**顺序现在反过来**：先给唯一判据（收尾只有两种：`qq_send` 或 `suspend`；
判据只有一条——这一轮你打算写出任何一个字吗？写了，那几个字就是给这个群说的话，必须
放进 `qq_send` 的 message；真的不想出声就直接调 `suspend`，而且 `suspend` 不带正文），
再列例子，并且明说例子服从判据、不是清单。`turn_contract_note_covers_riffing_replies`
断言的就是这件事：判据（"任何一个字"）必须排在第一个枚举例子（"只接一句"）**之前**，
否则整段又退化成一张可以漏项的清单。

接着第 450 轮之后，线上第 444 轮又露了一次同样的底：模型回了一句
`开包先吃包，这优先度排得明明白白`，然后把这一轮当成结束了，`qq_send` 一次都没调。
这一句落在判据里毫无争议（它当然算发言），所以**问题不在分类，在停下来**：模型先把
这句话当作助手正文写出来，写完之后那个草稿自己读起来就像一句已经交出去的话，于是它
停在那里。判据和枚举都是在正文写完之后才会被想起来的——任何「哪一类算发言」的清单都
管不到已经写完的那句草稿，这就是按类枚举永远在打地鼠的原因。

所以契约除了「什么算发言」还得多约束一件**生成顺序**：决定要说那句话时，那句话直接
写进 `message`，不要在工具调用外面先把这句话写一遍，也不要拆成"正文 + 调用"两段。
正文里写下第一个字，这一轮在模型看来就结束了，运行时看到的却是一个字都没发出去的
整轮（`no_tool_call`）。这条规则写在判据块里、并且排在第一个枚举例子（"只接一句"）
**之前**，否则它读起来就是又一类可以漏掉的例子；
`turn_contract_note_forbids_drafting_prose_before_the_call` 断言的就是位置（草稿规则
先于枚举）、内容（草稿 / 不要在工具调用外面 / 两个收尾节点）和形状（仍是一行、仍不
进 history）。

第 154 轮又把这条打回原形：群里正在兴奋，模型回了一句
`开了开了，看看这波能打成啥样`，写成裸正文，然后这一轮就结束了——`qq_send` 一次都
没调，runtime 判 `no_tool_call` 丢掉。上面所有条款都在管**收尾**（“收尾只有两种”、
“收尾前先低头看一眼末尾有没有 qq_send 或 suspend”、“别先打草稿”），可这一句写在
**回合开头**：写完它，这一轮在模型看来就已经完事了，根本走不到收尾那一步——管收尾
的规则再多，也管不到一个还没走到收尾就结束的回合。唯一判据（“这一轮你打算写出任何
一个字吗”）同样够不着：判据要求模型先把自己要做的事分类一次，而一声起哄不是“我决定
对群里说句话”的结果，它就是条件反射，没有分类的那一步，也就没有判据可落。所以问题
不在“哪一类味道漏了”，再补第七类反应只会漏掉下一类反应。

结构上的改法是把规则从收尾挪到**生成时刻**：这一轮的**第一个输出必须是工具调用**，
不是正文。想说话就直接调 `qq_send`（那句话只出现在 `message` 里），不想出声就直接调
`suspend`；跟着群里喊一声、捧个场、起哄（“开了开了”这种）也算发言，也只能出现在
`message` 里；正文里没有任何一格是留给 bot 的字的。于是裸正文回合从结构上就不存在
了——开头压根没有放正文的槽位。这条头锚规则排在草稿规则之后、第一个枚举例子
（“只接一句”）之前，仍在同一个 `[turn contract: …]` 字符串里（一行、不含 `[`、仍是
notes 最后一段、不进 display）；`reply_policy_tests::turn_contract_note_anchors_the_head_of_the_turn`
断言的就是位置（先于枚举）、内容（“第一个输出必须是工具调用” / 起哄 / 开了开了）、
形状（仍是一条 note、一行、尾巴没有 `[`）和隔离（不进 display）。

线上第 264 轮的方向反过来：有人叫了它一声，模型回了 `在呢，说吧`，写成裸正文就收尾了——`qq_send` 一次都没调，整轮按 `no_tool_call` 丢掉。它和旁白同源、方向却相反：契约把「我在」列进「不打算出声时不许写的旁白」清单，却从没说过**应答那一声本身就是要发出去的一句话**，模型于是把 `在呢，说吧` 当成握手/自我状态说明写成了正文。修法是在生成时刻那段判据里单独点名「应答也是发言」：被人叫到（`在吗` / @你 / 点你的名），回的那句 `在呢` / `说吧` 只能出现在 `qq_send` 的 message 里，它不是握手协议；旁白那一条同时加了条件——只有**不打算出声**时才不许写 `我在` 这类自我状态说明。回归测试是 `turn_contract_note_counts_answering_a_summons_as_speaking`。

线上第 13 轮又是一个方向的漏：有人问「嘉豪是谁」，模型回了 `嘉豪是谁，没听说过`，写成裸正文收尾——`qq_send` 一次都没调，整轮按 `no_tool_call` 丢掉。问题不是这句话落在哪一类，而是**契约从没给这一类问题点过出处**：`qq_get_group_members` 早就 agent-accessible（target 就是那个 `group:<id>`），但契约从不提它，「X 是谁」这种问题在模型手里没有任何可查的路径，只能凭印象答，答完把答案写成正文。修法是契约点名这条路：在群里先用 `qq_get_group_members` 翻这个群的名片和昵称，拿到名单再用 `qq_send` 把答案说出来；私聊没有名单就直接说「不知道」；查不到就说群里没这个名片——「没听说过」这四个字也一样，只能出现在 `qq_send` 的 message 里，写成正文同样是整轮丢弃。回归测试是 `turn_contract_note_looks_up_a_name_before_saying_never_heard_of_it`（先查后答，两者都排在第一个枚举例子之前，契约仍是一行、不含 `[`、不进 display）。

还有一类**推理的形状**（判据挂对了地方，模型却把这一句归档成 thinking 而不是 speaking）：它对别人讲的一件事往下推了一步、替人算了一笔得失，得出
`反正带不出来，那飞了也不亏` 这种结论，然后把这句话当成"已经想清楚了"写成裸正文，
这一轮就结束了——`qq_send` 一次都没调，整轮按 `no_tool_call` 丢掉。它落在判据里其实
毫无争议（字当然落了地），但契约只说了"判据看的是写出来的字"，从没点名**推演 / 算账**
这种读起来像自己脑子里的句子；不点名，模型就以为推理是旁白、不是发言。修法是在
"写出来的字"那一段里补一句：推演和算账也一样——在心里把一件事往下推一步、替谁算
一笔得失、得出「反正带不出来，那飞了也不亏」这种结论，也算发言；推理不是旁白，字落了地
就照样走 `qq_send`。它排在"写出来的字"之后（同一段里）、第一个枚举例子之前，契约仍是
一行、不含 `[`、不进 display。回归测试是
`turn_contract_note_counts_weighing_the_outcome_as_speaking`（四种上下文都断言位置、内容与隔离）。

和推演同源、形状却是**计划**的一类：模型替群里某个人排下一步、给别人支招、叮嘱他一句
（「卡完战备直接进，别又是进去先吃包」这种祈使句）。它写出来像自己脑子里的下一步，其实
是对群里那个人说的话——模型把它归成"我打算这么干"的旁白，写成裸正文就收尾，`qq_send`
一次都没调，整轮按 `no_tool_call` 丢掉。判据落在"写出来的字"上本来已经覆盖它，可契约
从没点名这种**祈使句 / 支招**的形状，点名之后模型才认得出这也是发言。修法是在「推演和
算账」那句之后补一句：排下一步、给别人支招、叮嘱他一句也是同一个形状——它读起来像你自己
的计划，其实是对群里某个人说的话，只能出现在 `qq_send` 的 message 里。它排在「推演和算账」
之后、第一个枚举例子（"只接一句"）之前，契约仍是一行、不含 `[`、不进 display。回归测试是
`turn_contract_note_counts_coaching_the_next_move_as_speaking`（四种上下文都断言位置、内容与隔离）。

还有一类同样是"判据挂对了地方、模型却把它归档成 thinking"的 `no_tool_call`：群里有人说这顿饭多少钱，模型回了 `十七就对了，八块六加税加小费翻一倍，美国这套账是真狠`，写成裸正文收尾，`qq_send` 一次都没调，整轮按 `no_tool_call` 丢掉。它的形状不是旁白、附和，也不是推演算账或支招：它拿**别人给的数字**验算了一遍、核对了一个数对不对、又给那个说法下了一个判断——读起来像"我在心里核对过的事实"，模型于是把整段归到 thinking 里，从不觉得那是一句发言。修法是在「支招」那句之后、枚举例子之前补一句：替别人的话做加工也一样：拿他给的数字验算一遍、核对一个数对不对、给那个说法下一个判断（「十七就对了」这种确认），写出来的那行同样是给群里说的话，只能出现在 `qq_send` 的 message 里——加工别人那句话不是旁白，算完、核对完，字落了地就照样走 `qq_send`。它排在「支招」之后、第一个枚举例子（"只接一句"）之前——否则读起来就只是又一个可以漏掉的例子——契约仍是一行、不含 `[`、不进 display。回归测试是 `turn_contract_note_counts_checking_someone_elses_numbers_as_speaking`（四种上下文都断言位置、内容与隔离）。

接着又是同一个坑，这次的形状是**玩笑**：有人顺着话头说「加石油」，模型回了一句 `加石油可还行，这碗炒饭开起来能跑高速`，写成裸正文收尾——`qq_send` 一次都没调，整轮按 `no_tool_call` 丢掉，群里一个字也看不到。这句的形状就是玩笑：顺着别人的话往下玩、接一句夸张的画面、把对方的说法往荒唐里推一步。契约只在**例子清单**里提过「接梗」，模型把它当成"清单上的又一个条目"，于是清单之外的玩笑被归档成"我心里乐一句 / 幽默不是消息"——旁白不是发言，玩笑当然也不是。修法是在判据块里补一句：`开玩笑也一样：顺着别人的话开个玩笑、接一句夸张的画面、把他的说法往荒唐里推一步（「加石油可还行，这碗炒饭开起来能跑高速」这种），同样是给群里说的话，只能出现在 qq_send 的 message 里——玩笑不是旁白，也不是心里乐一句，想让群里看见就只能走 qq_send。` 它的位置是判据块里**「加工别人的话」之后、「应答也是发言」之前**，也就是排在第一个枚举例子（"只接一句"）**之前**——否则它读起来就只是又一个可以漏掉的例子；契约仍是一行、不含 `[`、仍是 notes 最后一段、不进 display。回归测试是 `turn_contract_note_counts_a_joke_as_speaking`（四种上下文都断言位置、内容与隔离）。

线上第 206 轮又是同一个坑，形状却是**评论这场对话本身**：群里正往上猜，模型接了一句 `再往上猜我都怀疑这盘炒饭是空运来的了`，写成裸正文就收尾了——`qq_send` 一次都没调，整轮按 `no_tool_call` 丢掉。这句话不评论谁的某句话，它盯的是群里正在发生的事：把场面当热闹看，给这轮讨论的走向配一句旁白或评语（「再往上猜就……」）。契约里唯一点到「旁观」的地方是禁止旁白那条（`我只是在旁听` / `我插不上嘴`），它教给模型的恰恰是相反的东西——对场上这些事的评语就是旁白，于是模型把「看戏」也归档成旁白，从不觉得那是发言。可那句话只要被读出来，就说明它是说给这个群的：看戏不是旁白，字一落地，它就是接给群里所有人的。修法是在判据块里补一句：`评论这场对话本身也一样：把群里正在发生的事当热闹看、给这轮讨论的走向配一句旁白或评语（「再往上猜我都怀疑这盘炒饭是空运来的了」这种——大家在往上猜，你接一句「再往上猜就……」），读起来像站在旁边看戏、像自言自语，其实那句话是接给群里所有人的，只能出现在 qq_send 的 message 里；看戏不是旁白，字落了地就照样走 qq_send。` 它补在「猜一个数、押一手」之后、「应答也是发言」之前，仍排在第一个枚举例子（"只接一句"）之前，契约仍是一行、不含 `[`、仍是 notes 最后一段、不进 display。回归测试是 `turn_contract_note_counts_commenting_on_the_scene_as_speaking`（四种上下文都断言位置、内容与隔离）。

线上第 180 轮还是同一个坑，形状却是**问句**：群里在猜一盘炒饭多少钱，模型写了一句 `八十都还低，这炒饭是镶金边了？那我认输，到底多少`，写成裸正文就收尾了——`qq_send` 一次都没调，整轮按 `no_tool_call` 丢掉。这句话读起来不像对群里说的什么新消息，倒像一句自我消遣的反问、认输之后顺手的一句追问（「反正谁也不一定答」）：判据块已经点名了推演/算账、支招、核对别人的数、玩笑、自我更正、交代查证、猜一个数、评论这场对话本身、应答、名字这些形状，却从没提过**认输 / 掉头把问题问回去 / 顺手来一句反问**这一种，模型于是把问句归档成「自言自语、心里犯嘀咕」，字就落在了正文里。可问句要问给谁、有没有人答，都不是它算不算发言的条件：字一落地，它就是问给群里（或私聊对面）的。修法是在判据块里补一句：`认输、掉头把问题问回去、或者顺手来一句反问/追问也一样：认输之后再问一句「八十都还低，这炒饭是镶金边了？那我认输，到底多少」这种，读起来像自言自语、像反正谁也不一定答的一句反问，其实那就是给群里（或私聊对面）说的话，只能出现在 qq_send 的 message 里；问不是旁白，也不是心里犯嘀咕，字落了地就照样走 qq_send。` 它补在「评论这场对话本身」之后、「应答也是发言」之前，仍排在第一个枚举例子（"只接一句"）之前，契约仍是一行、不含 `[`、仍是 notes 最后一段、不进 display。回归测试是 `turn_contract_note_counts_asking_after_giving_up_as_speaking`（四种上下文都断言位置、内容、单行、不含 `[`、不进 display）。

最新一轮又是同一个坑，形状却是**给别人的做法下判断**：模型听完别人讲的一件事，先把他说的复述一遍、再给那个人甩一句评语——`五套满改才敢带，那这队友是真费装备`（他说他队友带五套满改，模型接一句谁费谁省）——写成裸正文就收尾了，`qq_send` 一次都没调，整轮按 `no_tool_call` 丢掉。这句话读起来像自己在心里过了一遍账、下了一个结论，于是模型把「附和别人的话 / 给别人的做法下判断」归档成 thinking，或者归档成例子清单里「对别人那条消息本身的反应」那一条（附和、共鸣、评价），从不觉得那也是一句要说出去的话；可那句评语本来就是接给群里所有人的。修法是在判据块里补一句：`给别人的做法下判断也一样：听完别人讲的一件事，先把他说的复述一遍、再给那个人或那件事甩一句评语（「五套满改才敢带，那这队友是真费装备」这种——他说他队友带五套满改，你接一句谁费谁省），读起来像自己在心里过了一遍账、下了一个结论，其实那句话就是接给群里所有人的，只能出现在 qq_send 的 message 里；附和、共鸣、给个判断都不是旁白，字落了地就照样走 qq_send。` 它补在「评论这场对话本身」之后、「认输…」之前，仍排在第一个枚举例子（"只接一句"）之前，契约仍是一行、不含 `[`、仍是 notes 最后一段、不进 display。回归测试是 `turn_contract_note_counts_judging_someone_elses_behaviour_as_speaking`（四种上下文都断言位置、内容、单行、不含 `[`、不进 display）。

又一个同源 `no_tool_call`，形状是**拿别人报的数调侃他一句**：有人刚说完自己亏了多少、花了多少、砸了多少钱，回头却嘴硬说还行，模型接了一句 `亏这么多还能说还行，看来家底厚`，写成裸正文就收尾了——`qq_send` 一次都没调，整轮按 `no_tool_call` 丢掉。这句话读起来像心里乐一句、像随口嘀咕一句（拿他报的那个数拆他一句台、顺口损他一下），于是模型把它归档成旁白或自我吐槽，从不觉得那是接给群里（或私聊对面）那个人的话。可调侃、打趣、损一句都不是旁白：那句话能被读出来，就说明它是接给那个人的。修法是在判据块里补一句：`拿别人报的数调侃他一句也一样：听完他说亏了多少、花了多少、砸了多少钱，回过头拿这个数拆他一句台、顺口损他一下（「亏这么多还能说还行，看来家底厚」这种——他都亏了还嘴硬说还行，你接一句他家底厚），读起来像心里乐一句、像随口嘀咕，其实那句话就是接给群里（或私聊对面）那个人的，只能出现在 qq_send 的 message 里；调侃、打趣、损一句都不是旁白，字落了地就照样走 qq_send。` 它补在「给别人的做法下判断」之后、「认输…」之前，仍排在第一个枚举例子（"只接一句"）之前，契约仍是一行、不含 `[`、仍是 notes 最后一段、不进 display。回归测试是 `turn_contract_note_counts_needling_someone_about_their_number_as_speaking`（四种上下文都断言位置、内容、单行、不含 `[`、不进 display）。

又一个同源 `no_tool_call`，形状是**拒绝 / 把已经说过的拒绝重申一遍**（agent-session-1793381492493-1 第 17 轮）：群里有人反复要一个根本没有的东西、催它、甚至骂它，模型回了一句 `上面说过了，没这功能，也不会因为被骂就变出来`——把早就说过的拒绝再重申一遍、再顶他一句骂不骂都一样——写成裸正文就收尾了，`qq_send` 一次都没调，整轮按 `no_tool_call` 丢掉，群里一个字也看不到。这句话读起来像在守底线、像在自言自语地重申立场，于是模型把它归档成旁白，从不觉得那是给群里（或私聊对面）那个人说的话；可拒绝、顶回去、重申立场都不是旁白：那句话能被读出来，就说明它是说给那个人的。修法是在判据块里补一句：`拒绝、被反复催/被骂后的回嘴也一样：别人反复要一个根本没有的东西、催你、甚至骂你，你回的那句「上面说过了，没这功能，也不会因为被骂就变出来」（把早就说过的拒绝再重申一遍，再顶他一句骂不骂都一样），读起来像在守底线、像在自言自语地重申立场，其实那就是给群里（或私聊对面）那个人说的话，只能出现在 qq_send 的 message 里；拒绝、顶回去、重申立场都不是旁白，字落了地就照样走 qq_send。` 它插在「**应答也是发言**」之后、「**名字问题**」之前，也就是仍排在第一个枚举例子（"只接一句"）之前——否则它读起来就只是又一个可以漏掉的例子；契约仍是一行、不含 `[`、仍是 notes 最后一段、不进 display。回归测试是 `turn_contract_note_counts_refusing_a_request_as_speaking`（四种上下文都断言位置、内容、单行、不含 `[`、不进 display）。

## 沉默不是默认

门控的唯一权威是每条消息首行的 `[reply policy: …]`。hint 里显式写明：图片、表情、
闲聊**不是**"立即挂起"的理由——这类消息只是不许调用内核自省工具，是否回复仍按策略判断。
（2026-10-23 之前 hint 里有一条 `… suspend immediately …`，模型据此把沉默当默认，连 @ 都会漏答。）

## 别的渠道的规矩在这里不算（按渠道分界）

kernel 把**每个**插件的 `system_hint` 注入到**每一个**会话，不分渠道。飞书的卡片因此
带着一条「最后一轮必须只输出一个 JSON 对象，运行时会自动把你的 `respond` 转发回飞书
聊天，不要自己调 `feishu_send`」。QQ 群会话里模型照做了：写一行聊天正文、一次工具都不
调，整轮被判 `no_tool_call` 丢掉。

QQ 插件改不了别人的卡片，runtime 也不归它管，所以 QQ 卡片**先认渠道、再讲规矩**：

1. 【先看是哪个渠道】消息前缀是 `[Feishu ...]`、或这一轮要用的发送工具是 `feishu_send`，
   那就是**飞书会话** —— 按飞书卡片走，收尾只发一个 JSON 对象
   `{"action":"respond","message":"..."}`（或 `{"action":"suspend"}`），也可以自己调
   `feishu_send`；本卡片的 QQ 规矩对飞书会话**不适用**，飞书会话绝不能只写正文、一次
   工具都不调。没有飞书前缀、发言就是 `qq_send`，才是 **QQ 会话**，本卡片才对它生效。
2. 【别的渠道的规矩在这里不算】（**最后一段**，hint 里最强势的位置）上下文里可能还有
   别的渠道的卡片，那是飞书会话那边的约定：**QQ 会话里**不要输出 JSON、也不要只写正文等
   转发，照上面的 `qq_send` / `suspend` 走；**飞书会话**则按飞书卡片走，忽略这一条。

也就是说「不要输出 JSON」是**QQ 会话专属**的条件句，不是全局禁令——把它写成全局禁令
就是 `no_tool_call` 的成因。改名/改词后这两段必须仍然存在，且 override 段必须排在
【发言必须走工具】之后：`tests/hint_scope.rs` 断言的正是渠道关键字与这个顺序。

## 入站图片（多模态）

图片消息在正文里留 `[image: <url>]` 占位符，同时把 URL 放进 envelope 的
`images` 数组。kernel 负责下载、嗅探类型（png/jpeg/webp/gif）、base64 内联成
`image_url` content part，再随**本批** user 消息发给 provider —— 模型因此能直接
看到图，不需要 vision 插件。历史里只保留文本占位符，不会每轮重发。

预算（`config/runtime.yaml` 的 `runtime.images`，缺省即下列值）：
`enabled: true` / `max_bytes: 4194304` / `max_per_batch: 2` / `timeout_ms: 8000`。
超限或下载失败的图只记一行 `image_input: skip url=… reason=…`，本轮照常用文本继续。

## ⚠ 关键代码依赖

以下组件构成消息生命周期，**修改时不可删除**：

| 组件 | 作用 | 后果 |
|------|------|------|
| `MESSAGE_QUEUE` | 消息缓冲区 | 删除后无法入队 |
| `handle_onebot_event()` | HTTP事件→消息入队 | 删除后收不到事件 |
| `start_agent_poller()` | 每5秒 drain 队列→`agent_trigger`→inbox | **删除后消息永远积压** |
| `handle_qq_serve` 中的 `start_agent_poller()` 调用 | 启动 poller | 删除后 poller 不启动 |

又一个同源 `no_tool_call`，这次的形状是**吐槽一件东西本身**（价钱、性价比、黑心价）：群里有人晒了个东西、报了个价（`一美元速食卖五十刀`），模型回了一句 `一美元速食卖五十刀，这包装费收得挺狠`，写成裸正文就收尾了——`qq_send` 一次都没调，整轮按 `no_tool_call` 丢掉，群里一个字也看不到。这句话吐槽的是**那件东西的价钱**，不是谁说的话，所以读起来像自己心里嘀咕一句、像看了乐一句（“反正我也没买，随口嘀咕下”），模型于是把它归档成旁白，从不觉得那也是一句要说出去的话。可它只要能被读出来，就是接给群里（或私聊对面）所有人的：吐槽东西、吐槽价钱不是旁白。判据块已经点名了推演/算账、支招、核对别人的数、玩笑、自我更正、交代查证、猜一个数、评论这场对话本身、给别人的做法下判断、拿别人报的数调侃他一句，却从没提过吐槽东西本身这一种。修法是在判据块里补一句：`吐槽一件东西本身也一样：别人晒个东西、报个价，你回一句这东西黑心、这价离谱、这包装费收得狠（「一美元速食卖五十刀，这包装费收得挺狠」这种——人家报了个价，你接一句这包装费收得狠），读起来像自己心里嘀咕、像看了乐一句，其实那句话是接给群里（或私聊对面）所有人的，只能出现在 qq_send 的 message 里；吐槽东西、吐槽价钱不是旁白，字落了地就照样走 qq_send。` 它补在「拿别人报的数调侃他一句」之后、「认输…」之前，仍排在第一个枚举例子（"只接一句"）之前，契约仍是一行、不含 `[`、仍是 notes 最后一段、不进 display。回归测试是 `turn_contract_note_counts_quipping_about_a_things_price_as_speaking`（四种上下文——群默认关闭 / 群 enabled / 私聊 / 群禁言——都断言位置、内容、单行、不含 `[`、不进 display）。
