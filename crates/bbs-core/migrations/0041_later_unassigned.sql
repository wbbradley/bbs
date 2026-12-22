-- later-unassigned.v1: a saved message may be for no agent yet (NULL). A
-- column's NOT NULL can't be dropped in place, so the table is rebuilt.
CREATE TABLE later_messages_new (
    id         INTEGER PRIMARY KEY,
    human_id   INTEGER NOT NULL REFERENCES humans(id),
    agent_id   INTEGER REFERENCES agents(id),
    body       TEXT NOT NULL CHECK(length(CAST(body AS BLOB)) BETWEEN 1 AND 65536),
    created_at TEXT NOT NULL
);
INSERT INTO later_messages_new (id, human_id, agent_id, body, created_at)
SELECT id, human_id, agent_id, body, created_at FROM later_messages;
DROP TABLE later_messages;
ALTER TABLE later_messages_new RENAME TO later_messages;
CREATE INDEX later_messages_by_human ON later_messages(human_id, agent_id, id);
