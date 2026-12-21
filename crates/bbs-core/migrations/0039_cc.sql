-- D138: a message's cc, in order, for history and find. Where a message has
-- exact common bytes (encoded_message), they remain the source of truth.
CREATE TABLE message_cc (
  message_id INTEGER NOT NULL REFERENCES messages(id),
  position INTEGER NOT NULL,
  address_id INTEGER NOT NULL REFERENCES entity_addresses(id),
  run_id TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (message_id, position)
);
CREATE INDEX message_cc_address ON message_cc(address_id, message_id);

-- One handoff per destination namespace: a message with cc may leave for
-- several. destination is the namespace the handoff is for; refused holds
-- the addresses it reported refused, as an encoded msgproto TransferResult
-- carrying only its refused list.
CREATE TABLE integration_outbox_d138 (
  id INTEGER PRIMARY KEY,
  integration_id TEXT NOT NULL REFERENCES bbs_integrations(id),
  message_id INTEGER NOT NULL REFERENCES messages(id),
  destination TEXT NOT NULL,
  handoff_id TEXT NOT NULL,
  -- Mark attempted BEFORE touching stream. Startup never replays attempted.
  state TEXT NOT NULL DEFAULT 'pending' CHECK(state IN ('pending', 'attempted', 'sent', 'received', 'rejected', 'unknown')),
  detail TEXT,
  refused BLOB,
  UNIQUE(message_id, destination),
  UNIQUE(integration_id, handoff_id)
);
INSERT INTO integration_outbox_d138 (id, integration_id, message_id, destination, handoff_id, state, detail)
SELECT o.id, o.integration_id, o.message_id, e.namespace, o.handoff_id, o.state, o.detail
FROM integration_outbox o
JOIN messages m ON m.id = o.message_id
JOIN entity_addresses a ON a.id = m.recipient_address_id
JOIN entities e ON e.id = a.entity_id;
DROP TABLE integration_outbox;
ALTER TABLE integration_outbox_d138 RENAME TO integration_outbox;
CREATE INDEX integration_outbox_pending ON integration_outbox(integration_id, id) WHERE state = 'pending';
