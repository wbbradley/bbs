-- threads.v1: a conversation between an agent and its owner that stays apart
-- from their chat. The human's side is ordinary messages, listed in
-- thread_messages; the agent's side is the versions of one blocker chain.
CREATE TABLE threads (
    id              INTEGER PRIMARY KEY,
    agent_id        INTEGER NOT NULL REFERENCES agents(id),
    -- NULL until the agent first replies.
    root_blocker_id INTEGER UNIQUE REFERENCES blockers(id),
    created_at      TEXT NOT NULL,
    -- The thread_messages row through which the owner stopped waiting.
    dismissed_id    INTEGER NOT NULL DEFAULT 0,
    CHECK(dismissed_id >= 0)
);
CREATE INDEX threads_agent ON threads(agent_id, id);
CREATE TABLE thread_messages (
    id               INTEGER PRIMARY KEY,
    thread_id        INTEGER NOT NULL REFERENCES threads(id),
    message_id       INTEGER NOT NULL UNIQUE REFERENCES messages(id),
    -- The chain's current version when it was sent; NULL before the first.
    -- While that is still the current version, the agent has not replied.
    after_blocker_id INTEGER REFERENCES blockers(id)
);
CREATE INDEX thread_messages_thread ON thread_messages(thread_id, id);
CREATE INDEX thread_messages_after ON thread_messages(after_blocker_id, id)
    WHERE after_blocker_id IS NOT NULL;

-- A version for information only is closed by its owner reading it.
ALTER TABLE blockers ADD COLUMN informational INTEGER NOT NULL DEFAULT 0
    CHECK(informational IN (0, 1));
-- The agent's own closing text, which its runner posted because the agent
-- did not reply in the thread.
ALTER TABLE blockers ADD COLUMN plain_text INTEGER NOT NULL DEFAULT 0
    CHECK(plain_text IN (0, 1));

-- Rebuilt to allow the 'read' event; IDs and rows stay intact.
CREATE TABLE blocker_events_replacement (
    id          INTEGER PRIMARY KEY,
    blocker_id  INTEGER NOT NULL REFERENCES blockers(id),
    kind        TEXT NOT NULL CHECK(kind IN ('created', 'answered', 'cancelled', 'superseded', 'read')),
    actor_kind  TEXT NOT NULL CHECK(actor_kind IN ('agent', 'human')),
    actor_id    INTEGER NOT NULL,
    created_at  TEXT NOT NULL,
    request_key TEXT CHECK(request_key IS NULL OR length(CAST(request_key AS BLOB)) BETWEEN 1 AND 128),
    answer      TEXT CHECK(answer IS NULL OR length(CAST(answer AS BLOB)) BETWEEN 1 AND 8192),
    message_id  INTEGER REFERENCES messages(id),
    selected    TEXT CHECK(selected IS NULL OR kind = 'answered'),
    CHECK ((kind IN ('answered', 'cancelled')) = (request_key IS NOT NULL)),
    CHECK ((kind = 'answered') = (answer IS NOT NULL)),
    CHECK (kind != 'answered' OR message_id IS NOT NULL),
    CHECK (kind IN ('answered', 'cancelled') OR message_id IS NULL)
);
INSERT INTO blocker_events_replacement
    (id, blocker_id, kind, actor_kind, actor_id, created_at, request_key, answer, message_id, selected)
SELECT id, blocker_id, kind, actor_kind, actor_id, created_at, request_key, answer, message_id, selected
FROM blocker_events;
DROP TABLE blocker_events;
ALTER TABLE blocker_events_replacement RENAME TO blocker_events;
CREATE UNIQUE INDEX blocker_terminal ON blocker_events(blocker_id) WHERE kind != 'created';
CREATE UNIQUE INDEX blocker_event_key ON blocker_events(actor_kind, actor_id, request_key);
CREATE UNIQUE INDEX blocker_created ON blocker_events(blocker_id) WHERE kind = 'created';
CREATE INDEX blocker_events_message ON blocker_events(message_id) WHERE message_id IS NOT NULL;
CREATE INDEX blocker_events_time ON blocker_events(created_at, id);
CREATE TRIGGER blocker_events_no_update BEFORE UPDATE ON blocker_events
BEGIN SELECT RAISE(ABORT, 'blocker history is immutable'); END;
CREATE TRIGGER blocker_events_no_delete BEFORE DELETE ON blocker_events
BEGIN SELECT RAISE(ABORT, 'blocker history is immutable'); END;
