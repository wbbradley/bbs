-- A human's "Later" queue (later-queue.v1): messages saved for one agent, to
-- send when it is free. A row is deleted when it is sent or discarded.
-- `later_revisions` counts each human's changes, so a client lists again
-- only when the count grows.
CREATE TABLE later_messages (
    id         INTEGER PRIMARY KEY,
    human_id   INTEGER NOT NULL REFERENCES humans(id),
    agent_id   INTEGER NOT NULL REFERENCES agents(id),
    body       TEXT NOT NULL CHECK(length(CAST(body AS BLOB)) BETWEEN 1 AND 65536),
    created_at TEXT NOT NULL
);
CREATE INDEX later_messages_by_human ON later_messages(human_id, agent_id, id);
CREATE TABLE later_revisions (
    human_id INTEGER PRIMARY KEY REFERENCES humans(id),
    revision INTEGER NOT NULL CHECK(revision > 0)
) WITHOUT ROWID;
