-- Access tokens become client accounts (tvheadend-style login and password for TVs and
-- apps): a login name, and whether the account may schedule recordings. The password
-- stays in `token` – HTSP's digest login needs it in clear, like tvheadend's passwords.
-- Logins of existing tokens are filled in from their names at start-up.
ALTER TABLE access_tokens ADD COLUMN username TEXT;
ALTER TABLE access_tokens ADD COLUMN can_record INTEGER NOT NULL DEFAULT 1;
CREATE UNIQUE INDEX IF NOT EXISTS access_tokens_username ON access_tokens(username);
