-- Where calls come from. An origin is a network address with the device name
-- it had at the time ('' when unknown); a renamed device is a new origin.
CREATE TABLE origins (
    id      INTEGER PRIMARY KEY,
    address TEXT NOT NULL,
    device  TEXT NOT NULL DEFAULT '',
    UNIQUE (address, device)
);
-- The origin a message was sent from. Older messages, and those that came
-- from another namespace, have none.
CREATE TABLE message_origins (
    message_id INTEGER PRIMARY KEY REFERENCES messages(id),
    origin_id  INTEGER NOT NULL REFERENCES origins(id)
);
-- Every origin an agent or human has called from, reads included.
CREATE TABLE principal_origins (
    kind         TEXT NOT NULL CHECK (kind IN ('agent', 'human')),
    principal_id INTEGER NOT NULL,
    origin_id    INTEGER NOT NULL REFERENCES origins(id),
    first_seen   TEXT NOT NULL,
    last_seen    TEXT NOT NULL,
    PRIMARY KEY (kind, principal_id, origin_id)
) WITHOUT ROWID;
