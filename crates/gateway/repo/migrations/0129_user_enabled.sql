-- Allow administrators to disable a user account without deleting it.
-- Disabled users cannot sign in and none of their API keys may be used until re-enabled.
ALTER TABLE users ADD COLUMN enabled INTEGER NOT NULL DEFAULT 1;
