-- Track sessions authenticated via strong non-password factors (ADMIN_KEY,
-- OAuth, Passkey) so they are not blocked behind the legacy password-change
-- gate without mutating users.password_change_required in the database.
ALTER TABLE sessions
ADD COLUMN bypass_password_change INTEGER NOT NULL DEFAULT 0
CHECK (bypass_password_change IN (0, 1));
