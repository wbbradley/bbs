-- Client request keys for Send (send-request-key.v1): the first send under a
-- key keeps its response, so a retry with the same key and request returns it
-- instead of sending again. Kept per sender (kind 'agent' or 'human' and its
-- row id), and pruned after 7 days.
CREATE TABLE send_keys (
    sender_kind    TEXT NOT NULL CHECK(sender_kind IN ('agent', 'human')),
    sender_id      INTEGER NOT NULL,
    key            TEXT NOT NULL,
    request_sha256 BLOB NOT NULL,
    response       BLOB NOT NULL,
    created_at     TEXT NOT NULL,
    PRIMARY KEY (sender_kind, sender_id, key)
) WITHOUT ROWID;
CREATE INDEX send_keys_by_time ON send_keys(created_at);
