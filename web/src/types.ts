// The JSON forms of proto/bbs.proto messages the web API carries: proto field
// names, absent optionals as null, enums as their numbers.

// Remote: another installation's entity, named `id:ENTITY@NAMESPACE`; never a
// human or an agent of this board.
export const Kind = { Agent: 1, Human: 2, Remote: 3 } as const;
export const Control = {
  Cancel: 1,
  SetEffort: 2,
  GoalSet: 3,
  GoalPause: 4,
  GoalResume: 5,
  GoalClear: 6,
  /** Body: an RFC 3339 deadline, or "none". */
  GoalDeadline: 7,
} as const;
export const GoalStatus = {
  Active: 1,
  Waiting: 2,
  Blocked: 3,
  Complete: 4,
  Paused: 5,
  Limited: 6,
  Stalled: 7,
  Expired: 8,
} as const;
export const BlockerStatus = { Open: 1, Answered: 2, Cancelled: 3, Superseded: 4, Read: 5 } as const;
export const BlockerChoiceMode = { SelectOne: 1, SelectMany: 2 } as const;
export const InputStatus = { Pending: 1, Answered: 2, Declined: 3, Cancelled: 4, Stale: 5 } as const;
export const AnswerAction = { Submit: 1, Decline: 2, Cancel: 3 } as const;
export const ContextSource = { Current: 1, LastRequest: 2 } as const;
export const EffortResult = { Applied: 1, Failed: 2, Unknown: 3 } as const;

export interface Principal {
  kind: number;
  id: number;
  name: string;
  owner: string | null;
}

export interface ServerInfo {
  require_human_token: boolean;
  protocol_epoch: number | null;
  capabilities: string[];
  release: { version: string; revision: string; dirty: boolean | null } | null;
}

export interface Message {
  id: number;
  created_at: string;
  from_kind: number;
  from_name: string;
  to_group: string | null;
  to_name: string | null;
  read_at: string | null;
  body: string;
  from_owner: string | null;
  reader_owner: string | null;
  to_owner: string | null;
  control: number | null;
  timer_id: number | null;
  auto_reply: boolean | null;
  /** A human sender's reply mailbox, shown as `NAME#MAILBOX`. */
  from_mailbox?: string | null;
  /** A human recipient's reply mailbox. */
  to_mailbox?: string | null;
  /** A group copy's original sender, as `id:ENTITY@NAMESPACE`. */
  original_from?: string | null;
  /** A group copy the group itself sent (a membership notice). */
  group_notice?: boolean | null;
  /** cc.v1 (D138): who else the message was sent to, in order. */
  cc?: string[];
  /** cc.v1: the thread the message names, from its exact bytes: the group
   * as `id:ENTITY@NAMESPACE` and the root as `NAMESPACE:ID`. Only a group
   * copy is in it; anything else merely claims it. */
  thread_group?: string | null;
  thread_root?: string | null;
  /** threads.v1: the thread its sender wrote it in. */
  thread_id?: number | null;
  /** origins.v1: where it was sent from, on your and your agents' messages. */
  origin_address?: string | null;
  origin_device?: string | null;
}

/** origins.v1: an address you or an agent of yours called from. */
export interface SeenOrigin {
  kind: number;
  name: string;
  address: string;
  /** The device's name then; null when it was not known. */
  device: string | null;
  first_seen: string;
  last_seen: string;
}

export interface Timer {
  id: number;
  agent: string;
  creator: string;
  /** "every 1h 30m" or a cron expression; null for a one-time timer. */
  repeat: string | null;
  next_run: string;
  body: string;
  created_at: string | null;
}

export interface EffortChoice {
  value: string;
  label: string;
  rank: number | null;
}

export interface EffortReport {
  state: {
    supported: boolean;
    reason: string;
    choices: EffortChoice[];
    current: string | null;
  } | null;
  pending: { request_id: number; value: string } | null;
  answered: { request_id: number; result: number; detail: string } | null;
}

export interface Agent {
  id: number | null;
  name: string;
  status: string | null;
  pwd: string;
  hostname: string;
  active_at: string;
  retired: boolean;
  groups: string[];
  owner: string | null;
  last_sent_at: string | null;
  effort: EffortReport | null;
  effort_reported_at: string | null;
  last_human_conversation_at: string | null;
  blocker_count: number | null;
  /** When its owner put it in focus mode; null when not focused (agent-focus.v1). */
  focused_at?: string | null;
  /** Its runner's goal; null when it has none, absent from older servers. */
  goal?: GoalReport | null;
  /** When its runner last reported its goal, or that it has none; null when
   * no goal-capable runner has reported. */
  goal_reported_at?: string | null;
  /** The newest activity event that starts, continues or ends a turn; null
   * when there is none, absent from older servers. */
  turn_event?: string | null;
  /** Whether its owner marked it send-only: nothing reads its mail
   * (agent-send-only.v1). */
  send_only?: boolean;
  /** The client it last called with; null until one reports its kind,
   * absent from older servers (agent-client.v1). */
  client?: AgentClient | null;
}

/** The client an agent last called with, as the client reported it. */
export interface AgentClient {
  /** "headless" (a `bbs headless run` runner or anything it started) or "cli". */
  kind: string;
  version: string;
  /** When the agent first called with this kind and version. */
  since: string;
}

/** A headless runner's goal as it last reported it (agent-goal.v1). */
export interface GoalReport {
  objective: string;
  status: number;
  set_by: string;
  set_at: string;
  iteration: number;
  budget: number;
  reason: string;
  evidence: string;
  wake_at: string | null;
  /** "agent", "owner" or "runner". */
  changed_by: string;
  /** Blocked: the first version of the agent's blocker it waits on. */
  blocker_id?: number | null;
  /** When the goal expires, RFC 3339; absent for no deadline. */
  deadline?: string | null;
}

export interface Human {
  name: string;
  active_at: string;
}

export interface AgentSummary {
  agent: string;
  unread_messages: number;
  oldest_unread_message: string | null;
  unseen_stream: number;
  oldest_unseen_stream: string | null;
  last_sent_at: string | null;
  effort: EffortReport | null;
  effort_reported_at: string | null;
  last_human_conversation_at: string | null;
  blocker_count: number | null;
  agent_id: number | null;
  focused_at?: string | null;
  goal?: GoalReport | null;
  goal_reported_at?: string | null;
  turn_event?: string | null;
  client?: AgentClient | null;
}

/** Another installation's address that has sent you mail (remote-mail.v1). */
export interface RemoteCorrespondent {
  /** `id:ENTITY@NAMESPACE`, with `:ADDRESS` unless it is the usual one. */
  address: string;
  display_name: string;
  /** "group", or what its home calls it; "unknown" until either is known. */
  kind: string;
  unread_messages: number;
  oldest_unread_message: string | null;
}

export interface Group {
  name: string;
  members: string[];
  description: string | null;
  writers: { names: string[] } | null;
}

export interface Activity {
  id: number;
  created_at: string;
  agent: string;
  owner: string | null;
  record: string;
  /** A tool call's result, sent only to the agent's own human (activity-output.v1). */
  output?: string | null;
}

export interface BlockerOutcome {
  status: number;
  actor: Principal | null;
  created_at: string;
  answer: string | null;
  message_id: number | null;
  selected?: string[];
}

export interface BlockerOption {
  id: string;
  label: string;
  detail: string | null;
}

export interface BlockerChoices {
  mode: number;
  options: BlockerOption[];
  min: number | null;
  max: number | null;
}

/** A goal the agent proposes for itself; approving it sets the goal. */
export interface BlockerGoal {
  objective: string;
  /** Time limit counted from approval. */
  duration_s?: number | null;
}

export interface Blocker {
  id: number;
  creator: Principal | null;
  body: string;
  created_at: string;
  root_id: number;
  replaces: number | null;
  replaced_by: number | null;
  status: number;
  outcome: BlockerOutcome | null;
  can_answer: boolean;
  can_cancel: boolean;
  choices?: BlockerChoices | null;
  goal?: BlockerGoal | null;
  /** threads.v1: for information; reading it closes it. */
  informational?: boolean;
  /** The agent's closing text, posted because it did not reply itself. */
  plain_text?: boolean;
  thread_id?: number | null;
  /** What was written in the thread after this version. */
  follow_ups?: ThreadMessage[];
  /** The current version, and its thread waits for the agent. */
  waiting?: boolean;
}

/** What a human wrote in a thread (threads.v1). */
export interface ThreadMessage {
  message_id: number;
  sender: Principal | null;
  body: string;
  created_at: string;
}

export interface Thread {
  id: number;
  agent: Principal | null;
  created_at: string;
  /** Written before the agent's first reply. */
  opening: ThreadMessage[];
  /** The agent's latest reply. */
  current: Blocker | null;
  waiting: boolean;
}

export interface ListBlockersResponse {
  blockers: Blocker[];
  active_count: number;
  has_more: boolean;
  next_after_root_id: number | null;
  /** With closed_only and has_more: the next page's before_closed_id. */
  next_before_closed_id?: number | null;
  /** With the newest or updated order and has_more: the next page's before_id. */
  next_before_id?: number | null;
}

/** ListBlockersRequest.order (blockers-order.v1); the queue order is the default. */
export const BlockerOrder = { Queue: 0, Newest: 1, Updated: 2 } as const;

export interface AgentNote {
  agent_id: number;
  agent: string;
  retired: boolean;
  body: string;
  revision: number;
  updated_at: string;
}

/** A message saved in your "Later" queue for one agent (later-queue.v1), or
 * for none yet: agent_id 0, no name (later-unassigned.v1). */
export interface LaterMessage {
  id: number;
  agent_id: number;
  agent: string;
  retired: boolean;
  body: string;
  created_at: string;
}

export interface InputOption {
  value: string;
  label: string | null;
  description: string | null;
}

export interface InputQuestion {
  id: string;
  header: string;
  text: string;
  options: InputOption[];
  allow_free_text: boolean;
  required: boolean;
}

export interface OwnerInput {
  request_id: number;
  status: number;
  questions: InputQuestion[];
  answers: { question_id: string; value: string }[];
  updated_at: string;
  message: string | null;
  is_blocking: boolean;
}

export interface SideReport {
  agent: string;
  pending_input: OwnerInput | null;
  usage: { used_tokens: number | null; limit_tokens: number | null; source: number } | null;
  revision: number;
  reported_at: string;
}

export interface SearchHit {
  message: Message;
  truncated: boolean;
}

export interface BlockerMutationResponse {
  blocker: Blocker | null;
  replayed: boolean;
  message_id: number | null;
}
