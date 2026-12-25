-- Messages whose `sent_ms` isn't in the second they were sent: only ever ones from before migration
-- 0008, if there were very many in a second or the server's clock had been set back. Usually there
-- are none. Searching by date looks here so as not to miss them (see `search::sent_between`).
CREATE INDEX messages_sent_apart ON messages(id) WHERE sent_at <> sent_ms / 1000;
