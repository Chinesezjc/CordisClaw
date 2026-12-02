# Feishu 插件

飞书(Lark)开放平台协议适配器,与 `qq` 插件同构。收飞书事件 → 策略门控 → 喂 agent → 回复发回飞书。接口面参考 openclaw 的飞书通道:默认 WSS 长连接(无需公网 URL)、dm/group 策略 + pairing、卡片两段式回复。

## 节点

| node | 类型 | 说明 |
|---|---|---|
| `feishu_serve` | Task | 事件接入。`mode:"ws"`(默认):长连接,主动连飞书 `/callback/ws/endpoint`,事件走 WSS protobuf 帧,帧内 ACK,自动心跳/合包/重连,无需公网回调、verification_token、encrypt_key。`mode:"webhook"`:HTTP server(默认 :8100),`POST /feishu/event`,challenge 握手 + token 校验 +(可选)AES 解密。两种模式共用:去重、访问策略、poller → envelope → agent。 |
| `feishu_send` | Router | 出站:发文本 / interactive card,可 `reply_to` 引用回复。target = `chat:<chat_id>` 或 `user:<open_id>`。若该 target 有待更新的"思考中"卡片则 PATCH 更新之(两段式);`payload.update_message_id` 可显式指定更新目标。 |
| `feishu_entry` | Router | `configure`(写凭证与策略)/ `status` / `approve_pairing`(payload.code)/ `list_pending`。 |
| `feishu_get_chat_members` | Router | 列群成员(`im/v1/chats/{chat_id}/members`,`member_id_type=open_id`),可选 `page_size`(1-100)/ `page_token`,返回原始 `data`(`items[]` 含 `member_id` 与 `name`)。用于把 envelope 里的 `open_id` 对到人。需 `im:chat.members:read` 权限。 |

## 配置

运行时配置持久化在 `$CORDIS_FIXTURES_ROOT/.cordis-drafts/feishu_runtime_config.json`(0600)。

凭证字段:`app_id`、`app_secret`、`bot_open_id`(群 @ 识别用)、`api_base`(测试可覆盖,默认 open.feishu.cn);webhook 模式另需 `verification_token`、`encrypt_key`(可选)。

策略字段(openclaw 对齐):
- `dm_policy`: `open` | `allowlist` | `pairing`(默认)。pairing 下未知用户私聊会收到 6 位配对码,管理员 `approve_pairing` 批准后自动写入 `dm_allow_from`。
- `dm_allow_from`: `["ou_..."]`
- `group_policy`: `open` | `allowlist`(默认)| `disabled`;`group_allow_from`: `["oc_..."]`
- `require_mention`: 缺省派生 —— group_policy=open 时不要求 @,否则要求群里 @机器人才响应。
- `card_replies`: 默认 true,两段式卡片回复("⏳ 思考中…" → agent 完成后 PATCH 成 markdown 终稿;PATCH 失败自动回退发新消息)。

示例:
```
invoke feishu feishu_entry --payload-json='{"node_id":"feishu_entry","action":"configure","payload":{"app_id":"cli_...","app_secret":"...","bot_open_id":"ou_...","dm_policy":"pairing","group_policy":"allowlist","group_allow_from":["oc_..."]}}'
```

## 每轮重申收尾约定(notes)

agent 的最终输出必须是恰好一个 JSON 对象:回话用 `{"action":"respond","message":"..."}`,不回话用 `{"action":"suspend"}`。这条规则写在 plugin 的 session-start `system_hint` 里,但长会话(实测在 ~750 轮)时那段文字离生成点有几百轮远,模型会漂回直接写聊天正文;runtime 于是把整轮判成 `no_tool_call` 丢掉,聊天里一个字也看不到。

长会话漂移的下一层不是"又漏了一个正文品类",而是**停手**:模型先把那句话当成助手正文打了个草稿,这份草稿读起来就像一个已经说完的回合,于是它在发出任何工具调用之前就停住了——六次"再补一个正文品类"的修法都只挪动了品类清单,下一次没列到的说法照样死在同一处。实测第 444 轮那句 `开包先吃包，这优先度排得明明白白` 就是这么丢的:句子本身完全合规,死在它出现的位置。所以契约现在约束的是**生成顺序**——那句话的第一个字就要写进 `respond` 的 `message`,不要在工具调用外面先写一遍,也不要把话拆成"正文+respond"两段。

另外,kernel 会把**每个** plugin 的 `system_hint` 注入**每一个**会话(不分渠道),而旧版 hint 把“每个回合的最终输出必须是一个 JSON 对象、别自己调 `feishu_send`”写成了不带前提的全局命令:在 QQ 会话里(入站是 `[QQ ...]`、说话走 `qq_send`)它既越权又自相矛盾,模型于是一行正文、零工具调用收尾,整轮被判 `no_tool_call`。现在 `system_hint` 是**按渠道自我限定**的:

- 第一段先看渠道 —— 消息前缀是 `[Feishu ...]` / 本轮发送工具是 `feishu_send` → 飞书会话,本卡规则适用;否则(`[QQ ...]` 等) → 不是飞书会话,本卡“最终输出必须是一个 JSON 对象”的规则不适用,按那个渠道自己的卡走,也不要只写正文就结束。
- 回复段不再禁止工具:`respond` / `suspend` 只是**常规回话路径**,轮内调 `feishu_send` / `feishu_send_image` / `feishu_fetch_*`(进度更新、额外消息、媒体)是允许且被期待的;并明确写出**只写正文、一次工具都不调**会被判 `no_tool_call` 整轮丢弃。

除了 hint 的渠道限定,每个轮次还有一层重述:envelope 的 `notes` 字段。

和 `qq` 插件一致:每条 envelope 都带一个 `notes` 字段,把同一份约定在每个轮次里重述一遍(含 `respond` / `suspend` / `只写正文` / `no_tool_call` 字样)。`notes` 是**每轮一次的上下文提示**,只进上下文,不进 `display`(display 是历史正文),也不会出现在 envelope 的其它字段里,所以不会污染会话历史;session-start 的 `system_hint` 原样保留,两层是叠加关系。

`notes` 里还专门点明了**推脱/交还问题**这一类:模型常说“这不该我答”,于是把问题丢回去(`我又不在学校，问他们呗`、`这得问他`、`我不清楚`)。这类句子以前读起来像“不在契约之内”,模型就直接以裸正文收尾,runtime 判 `no_tool_call` 把整轮丢掉。现在契约写明**收尾只有两种**——`respond` 或 `suspend`,没有第三种:推回对方、顺口评一句、声明自己不掺和,照样算发言,那句 `我又不在学校，问他们呗` 也要原样放进 `respond` 的 `message` 里;真不想出声就直接 `suspend`。

## 消息路由

runtime 是协议无关的:poller 发的 envelope 带 `source_plugin=feishu`/`reply_node=feishu_send`/`session_key=feishu:chat:<id>`/`reply_target`/`reply_to`,runtime inbox 按 session_key 分 session,agent `respond` 时自动回调 `feishu_send`。见 `docs/architecture/status-and-open-items.md` 消息路由解耦一节。

### 说话人名字

飞书消息事件只带发送者 `open_id`,没有昵称。入站解析时按 `{chat_id}:{open_id}` best-effort 查一次群成员列表(`page_size=100`,2s 超时),进程内静态 TTL 缓存 30 分钟(上限 512 条,溢出整体清空);命中不发请求。清洗规则:控制字符与 ``[ ] " ` '`` 转空格、空白折叠、按字符截断到 24;结果为空则视为无名字。

- 有名字:`[Feishu group from <chat_id> (user <open_id>, name "<name>")]: <text>`
- 无名字:保持旧格式 `[Feishu group from <chat_id> (user <open_id>)]: <text>`
- 媒体消息仍在身份括号后带 `msg=<message_id>`。
- 名字只在 display 里;`notes` 里的收尾约定不参与这段格式(见下一节)。

名字只是 display 提示,不进 envelope 的其它字段;查不到(无凭证 / 缺权限 / 网络失败)静默降级为无名字,不影响投递。需要按 `open_id` 反查人时可显式调 `feishu_get_chat_members`。

## 部署(长连接模式,推荐)

1. [飞书开放平台](https://open.feishu.cn)建**企业自建应用**,记下 App ID / App Secret。
2. 权限管理:开通 `im:message`(读写消息)、`im:message:send_as_bot`;需要显示说话人名字或调 `feishu_get_chat_members` 时再开通 `im:chat.members:read`(缺权限只是没名字,不影响收发)。启用机器人能力。
3. 事件订阅:订阅方式选择**"使用长连接接收事件"**(无需回调 URL / Verification Token / Encrypt Key),添加事件 `im.message.receive_v1`。
4. 版本管理与发布:创建版本并发布(企业内可用)。
5. 服务器上 `feishu_entry` configure 写入 `app_id`/`app_secret`/`bot_open_id`(bot 的 open_id 可从首条群消息日志或开放平台 API 获得)。
6. `serve`(startup_invoke.json 已含 `feishu_serve mode:"ws"` 自启)。机器人拉进群 @ 测试;私聊首次会走 pairing 流程。

## 部署(webhook 模式,需公网)

事件订阅选"将事件发送至开发者服务器",请求地址填 `https://<域名>/feishu/event`,记 Verification Token /(可选)Encrypt Key 并 configure 写入;`feishu_serve` payload 用 `{"mode":"webhook","port":8100}`。serve 起来后飞书自动验证 challenge。
