-- skip-notices.v1: 1 on a membership notice (an agent joined, left, was
-- added, removed or retired), which `read --wait --skip-notices` archives
-- without waking for it.
ALTER TABLE messages ADD COLUMN notice INTEGER NOT NULL DEFAULT 0 CHECK (notice IN (0, 1));
