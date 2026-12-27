-- Delegation: accounts under another account, which may do no more than it, and
-- what such an account may do about them. The Node and Workers targets store
-- these for the deployments that offer them and do not read them. To those
-- targets every account stands alone: rules and memberships count in full, and
-- a group with an owner gives nothing beyond the rules written for it.

-- The account that `user_id` is under. `suspended` says why `user_id` is
-- disabled if an administrator did not do it: 1 along with the sponsor, and
-- enabled again along with it; 2 by an account above, which may enable it
-- again. `limit_json` narrows what `user_id` may use of what the sponsor may:
-- `{ "mode": "only" | "except", "models": string[] }`, NULL for no limit.
CREATE TABLE user_sponsors (
  user_id INTEGER PRIMARY KEY REFERENCES users(id) ON DELETE CASCADE,
  sponsor_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  suspended INTEGER NOT NULL DEFAULT 0 CHECK (suspended IN (0, 1, 2)),
  limit_json TEXT,
  created_at TEXT NOT NULL,
  CHECK (user_id <> sponsor_id)
);

CREATE INDEX idx_user_sponsors_sponsor ON user_sponsors(sponsor_id);

-- Groups that an account keeps for those under it. Such a member may use what
-- the owner may, unless `limit_json` or the rules about the group say less.
CREATE TABLE group_owners (
  group_id INTEGER PRIMARY KEY REFERENCES groups(id) ON DELETE CASCADE,
  owner_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  limit_json TEXT
);

CREATE INDEX idx_group_owners_owner ON group_owners(owner_id);

-- Who may invite others: a user, or the members of a group unless a row of
-- their own says otherwise. NULL limits mean unlimited. `passes_on` lets a row
-- about a group also hold for members that are under another account.
CREATE TABLE invitation_grants (
  principal_type TEXT NOT NULL CHECK (principal_type IN ('user', 'group')),
  principal_id INTEGER NOT NULL,
  allowed INTEGER NOT NULL CHECK (allowed IN (0, 1)),
  max_codes INTEGER CHECK (max_codes >= 0),
  max_uses INTEGER CHECK (max_uses > 0),
  max_members INTEGER CHECK (max_members >= 0),
  passes_on INTEGER NOT NULL DEFAULT 0 CHECK (passes_on IN (0, 1)),
  PRIMARY KEY (principal_type, principal_id)
);

-- The codes that an account made under such a grant. Whoever registers with one
-- is under that account and joins `group_id`, or the groups that the account is
-- in at that time where it is NULL.
CREATE TABLE invitation_code_owners (
  invitation_code_id TEXT PRIMARY KEY REFERENCES invitation_codes(id) ON DELETE CASCADE,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  group_id INTEGER REFERENCES groups(id) ON DELETE CASCADE
);

CREATE INDEX idx_invitation_code_owners_user ON invitation_code_owners(user_id);
