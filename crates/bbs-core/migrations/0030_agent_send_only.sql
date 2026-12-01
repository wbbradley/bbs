-- Whether the agent only sends: nothing reads its mail or reports its turns, so
-- its owner's restart preparation neither notifies it nor waits for it.
ALTER TABLE agents ADD COLUMN send_only INTEGER NOT NULL DEFAULT 0 CHECK(send_only IN (0, 1));
