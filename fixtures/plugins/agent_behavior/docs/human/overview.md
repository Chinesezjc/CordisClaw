# agent_behavior

The iterable interaction layer. This plugin renders the **behavior suffix** that
the kernel appends to the base system prompt: the persona overlay, conduct
contract, the model's own failure record, and plugin-specific instructions.

## Boundary

The kernel keeps the parts that must not be rewritten by an agent:

- the base identity and safety/authority rules;
- tool execution, permissions, and write scope;
- the turn loop, session/history, and provider transport.

This plugin owns the rules that define how the agent *behaves* in a room:
tone/persona, conduct, incident-derived instructions, and how plugin hints are
composed. The kernel appends a safety floor independently; this plugin cannot
remove it.

## Outcome semantics

The plugin tells the model that ending a turn with `suspend` and no outbound send
is deliberate silence, a valid outcome — not a failure. Only prose that calls no
tool at all is the `no_tool_call` failure. The kernel `selfcheck` already skips
assistant turns that ran tools (including `suspend`), so this rule removes the
model's misreading rather than changing failure accounting.

## Terminal actions

For `qq:` sessions the plugin declares both the legacy terminal send action
(`invoke_plugin` → `qq` → `qq_send`) and the native final-reply tool `respond`;
for `feishu:` sessions it declares `respond`. The kernel closes a turn after a
delivered terminal action, so a normal reply no longer needs a second `suspend`
call. A failed send does not close the turn. The native `respond` tool is the
final-reply entry point; channel send tools remain for extra/progress messages.
QQ's old `qq_send` terminal stays for compatibility until the QQ prompt is fully
migrated.

## Node discovery

For `qq:` and `feishu:` sessions the plugin omits the host's leading full node catalog
from the suffix and adds a short note to call `get_kernel_status` / `list_nodes`
when a node schema is needed. Shell sessions keep the full catalog. Channel
instructions still ride with the suffix so channel mechanics stay explicit.

## Channel hint entries

The host supplies plugin hints with their owning plugin path. On `qq:` /
`feishu:` sessions the behavior plugin keeps the current channel's hint and all
non-channel plugin hints, dropping only the other channel's protocol block. Older
hosts without structured entries fall back to the raw hint list, where the full
node catalog is still omitted on channel sessions.

## Native tool exposure

Channel sessions receive a curated native-tool allowlist (`exposed_tools`): the
channel gateway, `respond`, discovery, file/search/shell, and the self-iteration
tools; the agent's session-tree/background/ops extras stay available to shell and
driver sessions. The full plugin node catalog is not exposed directly; use
`get_kernel_status` / `list_nodes` on demand.

## On-demand channel history

The always-on suffix keeps only the compact final/silent/send contract. With
structured host hint entries, the current channel's full instruction block
(including historical examples and policy details) is fetched on demand via the
kernel `recall_channel` tool instead of being re-sent every turn. Non-channel
plugin hints stay in the suffix; hosts without structured entries keep the raw
fallback.

## On-demand persona

A long persona overlay (over 4000 characters) is presented as a preview plus a
pointers to the kernel `recall_persona` tool, which returns the full soul text;
short personas remain whole. Group memory is already pointer-only and is read
through the QQ plugin's `qq_get_group_memory` node rather than injected.

## Node

- **agent_behavior** — render the prompt suffix from a behavior context
  (`persona`, `self_check_digest`, `plugin_hints`). Capability node: the kernel
  invokes it directly; it is not exposed to the model as a tool. When the
  plugin is absent, broken, or returns an invalid payload, the kernel falls
  back to its built-in suffix.

## Editing

Change this plugin through PluginIteration (`request_iteration` on
`agent_behavior`). Keep the golden suffix test in sync when the behavior
changes; the kernel's fallback has its own golden test and intentionally stays
independent of this plugin.
