-- Message search's index: which messages contain each three-character piece of
-- text, ignoring case, and not where (detail='none'). A search asks it for the
-- messages holding every piece of every term; the matcher still checks each.
CREATE VIRTUAL TABLE messages_search USING fts5(
  body,
  content = 'messages',
  content_rowid = 'id',
  tokenize = 'trigram',
  detail = 'none'
);
INSERT INTO messages_search(messages_search) VALUES ('rebuild');
CREATE TRIGGER messages_search_insert AFTER INSERT ON messages BEGIN
  INSERT INTO messages_search(rowid, body) VALUES (new.id, new.body);
END;
CREATE TRIGGER messages_search_delete AFTER DELETE ON messages BEGIN
  INSERT INTO messages_search(messages_search, rowid, body) VALUES ('delete', old.id, old.body);
END;
CREATE TRIGGER messages_search_update AFTER UPDATE OF body ON messages BEGIN
  INSERT INTO messages_search(messages_search, rowid, body) VALUES ('delete', old.id, old.body);
  INSERT INTO messages_search(rowid, body) VALUES (new.id, new.body);
END;
