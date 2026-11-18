-- Two separate ways in for TVs and apps, side by side:
--   'token' – an access token: the token alone opens access (in links, or as the password
--             with any user name), as before;
--   'user'  – a tvheadend-style user: login and password, both required.
-- Everything that existed before is a token.
ALTER TABLE access_tokens ADD COLUMN kind TEXT NOT NULL DEFAULT 'token';
-- Access tokens need no login (any user name is accepted with them).
UPDATE access_tokens SET username = NULL WHERE kind = 'token';
