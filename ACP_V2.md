# ACP v2 in `bbs headless` (proposed)

Status: proposed, not built. `bbs headless` speaks ACP v1 only
(`src/headless/acp.rs`, `PROTOCOL_VERSION = 1`). This adds v2 next to v1,
chosen per harness, without changing anything for a harness left on v1.

## Where ACP v2 stands (2026-12-22)

- v2 is in **Preview**: schema `v2.0.0-beta.9`. The spec calls it ready to
  build on but not frozen, and asks clients to keep v2 opt-in for now. v1 is
  the stable release (`schema-v1.39.1`), with no deprecation date. The spec
  expects v1 peers "well after v2 stabilizes" and ships new features in both.
- A connection speaks one version, settled at `initialize`: the client
  sends the highest version it speaks and the agent answers the highest it
  supports at or below that.
- claude-agent-acp serves both (`CLAUDE_AGENT_ACP_PROTOCOL=auto`, the
  default): a v1 `initialize` gets v1, a v2 one gets v2. 0.103.0's "remove
  the v1 bridge" removed a v2-to-v1 translation layer, not v1. Tested
  live on 0.119.2 with the requests bbs 0.56.0 sends: v1, session resume,
  system prompt, MCP tools, permissions and effort all work.
- codex-acp serves both. gemini-cli and opencode are v1 only.
- Sources: the spec's [v2 migration
  guide](https://github.com/agentclientprotocol/agent-client-protocol/blob/main/docs/protocol/v2/migration.mdx),
  claude-agent-acp's README ("ACP v2 preview") and `src/v2/session.ts`.

So staying on v1 loses nothing today. v2 is worth adding for what it lets
the runner do, not to keep a harness working.

## What v2 gives the runner

1. **Steering for ACP harnesses.** In v2 a `session/prompt` only inserts a
   user message and answers with its `messageId`. The turn ends with a
   `state_update` to `idle` that carries the stop reason. An agent must not
   refuse a prompt because a turn is running: it inserts or holds it.
   claude-agent-acp steers a busy prompt into the running turn. Today
   "ACP cannot steer, so ACP harnesses always queue", and mail that arrives
   mid-turn waits for the turn to end. With v2, `mid_turn = "steer"` works
   for Claude as it does for `codex-app-server`.
2. **Idempotent prompts.** `idempotencyKey` inserts at most one message per
   key. Keyed by the mail ids, a prompt retried after a lost reply (a harness
   restart mid-send) cannot be delivered twice.
3. **Turn state.** `state_update` reports `running`, `idle`,
   `requires_action` (waiting on a permission or a question) and background
   work. That is more precise than inferring state from an outstanding
   `session/prompt` request, for activity and for "is this agent stuck".
4. **Agent-side cancellation of its own requests** (`$/cancel_request`), so
   a permission or question it withdraws stops showing as open.

Not gained: nothing in v2 is needed for models. Model choice is a config
option in both versions.

## Design

**Configuration.** A harness gets `acp_version = 1 | 2`, with a default of
`1`. With `2`, `run` asks for v2 and fails if the agent answers v1. There is
no automatic fallback: it would need a second start path (restart the harness
process and speak v1, since a v1 agent may not take a second `initialize`)
that is hard to test, for a choice whoever configures the harness already
makes. The fleet's only ACP harness, Claude, serves both. Revisit when v2 is
stable.

**Code.** `acp.rs` becomes `acp/mod.rs`, shared JSON-RPC, MCP server and
event plumbing, plus `acp/v1.rs` and `acp/v2.rs`. Moving today's code into
`acp/v1.rs` is its own commit with no edits, so the review diff shows only v2.
`Harness::Acp` holds either. Both stay hand-written over `serde_json`, as now
and as `codex.rs` is. The Rust SDK (`agent-client-protocol` 5.10) has v2 only
behind `unstable_protocol_v2`, and this client uses a small part of the
protocol.

**v2 mapping** (v1 → v2):

| Area | v1 today | v2 |
|---|---|---|
| `initialize` | `clientCapabilities`, `clientInfo`; caps `loadSession`, `sessionCapabilities.resume/systemPrompt` | `capabilities`, required `info`; `capabilities.session` implies new/resume/prompt/cancel; `session.systemPrompt` marker; markers are `{}` |
| MCP server | `{name, command, args, env}` | adds `"type": "stdio"`; `command` must be absolute (resolve it from `PATH` first) |
| Resume | `session/resume`, else `session/load` with replay suppressed | `session/resume` without `replayFrom` (no replay); `session/load` is gone |
| Prompt | request returns `stopReason` | returns `messageId`; wait for the parent session's `state_update` `idle` + `stopReason` (`error` is new); send `idempotencyKey` |
| Steer | not possible | `session/prompt` during a running turn |
| Cancel | `session/cancel`, then the prompt returns `cancelled` | same notification; turn ends with `idle` + `cancelled`; uninserted prompts get `-32800` |
| Config options | `set_config_option {configId, value}`; option `id` | adds `"type": "id"`; options carry `configId` |
| Tool calls | `tool_call`, then `tool_call_update` | first `tool_call_update` for an id creates it; patch semantics; `tool_call_content_chunk`; diffs as `changes[]` |
| Permission | `{toolCall, options}` | `{title, subject, options}`; the agent may withdraw it with `$/cancel_request` |
| Messages | `agent_message_chunk` (`messageId` optional) | `messageId` required; also whole-message `agent_message` upserts |
| Updates bbs must accept | — | `subagent_update`, `plan_update`, `replay_complete`, `session_info_update` (log as other) |

Elicitation, `systemPrompt`'s shape, `usage_update` and effort selection by the
`thought_level` category carry over (`usage_update` fields become optional
patches).

**Steering in the runner.** `Harness::can_steer` becomes true for an ACP v2
harness. `Harness::steer` sends `session/prompt` with the mail's text and
key. Steered mail is recorded as it is for Codex (`steer` records with
`mail_ids`). If the agent answers `-32800` (the turn ended before it was
inserted), the mail goes to the next turn, as a failed Codex steer does.

Which turn the steered mail belongs to follows the rules Codex steering
already has (HEADLESS.md, "Automatic owner replies" and "Turns"): when the
owner's direct message is steered into a turn other mail started, the turn
says so and its text is delivered to the owner from then on; other mail
steered into an owner's turn does not stop its delivery; mail from an owner's
reply mailbox is never steered and nothing is steered into its turn. Nothing
here is specific to ACP.

**Turn end and child sessions.** Turn state is taken only from the parent
session id, as config, text and tool updates are today: a turn ends on the
parent's `state_update` to `idle`. Child sessions (`subagent_update`, native
subagents) report their own state, which does not end the turn.

## Tests and rollout

- Fake-agent tests for v2 next to the v1 ones: negotiation (and failing on a
  v1 answer), resume, prompt to `idle`, a child session going idle mid-turn,
  steer (including an owner message steered into another turn), cancel,
  permission and its withdrawal, and the tool-call patches.
- Live check against claude-agent-acp with `acp_version = 2` on one agent
  (as the Opus 5.6 trial on theo-agent-0), comparing its activity log with a
  v1 agent's, then the fleet one agent at a time.
- Because v2 is Preview, pin the adapter version in the agent image (as now)
  and re-run the live check on each adapter bump.

## Open questions

- Show `requires_action` in the web UI's agent status?
