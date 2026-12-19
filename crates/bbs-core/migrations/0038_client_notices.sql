-- Per human (client-notices.v1): whether the server may message them about
-- their agents on older clients, and the newest recommended MAJOR.MINOR it
-- has messaged them about; NULL until the first such message.
ALTER TABLE humans ADD COLUMN client_notices INTEGER NOT NULL DEFAULT 1 CHECK (client_notices IN (0, 1));
ALTER TABLE humans ADD COLUMN client_noticed TEXT;
