-- Where an access token was last used from (shown next to "last used" in the panel).
ALTER TABLE access_tokens ADD COLUMN last_ip TEXT;
