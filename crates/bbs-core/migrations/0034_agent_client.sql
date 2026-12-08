-- The kind (headless or cli) and version of the client an agent last called
-- with, and since when; NULL until a client that reports its kind calls.
ALTER TABLE agents ADD COLUMN client_kind TEXT;
ALTER TABLE agents ADD COLUMN client_version TEXT;
ALTER TABLE agents ADD COLUMN client_since TEXT;
