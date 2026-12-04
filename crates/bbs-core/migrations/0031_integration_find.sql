-- D130: each integration's find switch, off by default. It gates only remote
-- requesters; local search is unaffected.
ALTER TABLE bbs_integrations ADD COLUMN find_enabled INTEGER NOT NULL DEFAULT 0
  CHECK(find_enabled IN (0, 1));
-- Find shows a remote group's message once, though each member here has a
-- copy: the copy with the lowest id stands for the rest.
CREATE INDEX messages_group_copy ON messages(group_copy_namespace, group_copy_message_id, id)
  WHERE group_copy_message_id IS NOT NULL;
-- Find reads blockers newest first by their latest event's time.
CREATE INDEX blocker_events_time ON blocker_events(created_at, id);
