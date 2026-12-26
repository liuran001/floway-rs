-- What accounts that register start with, as JSON: the groups they join and
-- the permission rules of their own,
-- `{ "groupIds": number[], "rules": { "scope": ..., "values": ... }[] }`.
-- With an invitation code it is that of the code, without one that of
-- `registration_settings`. NULL leaves it to `OAUTH_DEFAULT_GROUP`.
ALTER TABLE invitation_codes ADD COLUMN access_json TEXT;
ALTER TABLE registration_settings ADD COLUMN access_json TEXT;

-- For administrators only.
ALTER TABLE invitation_codes ADD COLUMN note TEXT NOT NULL DEFAULT '';

-- Beside `allows_reactivation`: a code serves to register, to re-enable a
-- disabled account, or both. The codes made so far all serve to register.
ALTER TABLE invitation_codes ADD COLUMN allows_registration INTEGER NOT NULL DEFAULT 1 CHECK (allows_registration IN (0, 1));
