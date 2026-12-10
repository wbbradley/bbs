-- A tool call's result beside its activity record (activity-output.v1):
-- served only to the agent's own human, so it never enters the record.
ALTER TABLE activity ADD COLUMN output TEXT;
