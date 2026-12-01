-- Schema version 10: messages by id alone. A read receipt from our own
-- phone in a direct chat names only message ids (the library drops the
-- receipt's `recipient`), so "read elsewhere" finds the chat by id.
CREATE INDEX IF NOT EXISTS messages_by_id ON messages (id);
