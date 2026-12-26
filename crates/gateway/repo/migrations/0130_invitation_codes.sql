-- Invitation codes: what a visitor needs to register an account, by OAuth or
-- with a username and a password. The Node and Workers targets store them for the
-- deployments that offer registration and do not read them.
--
-- NULL `max_uses` means unlimited, NULL `expires_at` means never.
CREATE TABLE invitation_codes (
  id TEXT PRIMARY KEY,
  code TEXT NOT NULL UNIQUE COLLATE NOCASE,
  max_uses INTEGER CHECK (max_uses > 0),
  expires_at TEXT,
  allows_reactivation INTEGER NOT NULL DEFAULT 0 CHECK (allows_reactivation IN (0, 1)),
  created_at TEXT NOT NULL
);

-- One row per redemption. An account registers once with a code and may use it
-- once more to re-enable itself where the code allows that.
CREATE TABLE invitation_code_uses (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  invitation_code_id TEXT NOT NULL REFERENCES invitation_codes(id) ON DELETE CASCADE,
  user_id INTEGER NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('registration', 'reactivation')),
  used_at TEXT NOT NULL
);

CREATE INDEX idx_invitation_code_uses_code ON invitation_code_uses(invitation_code_id, user_id);

-- Whether visitors may register, and whether they need an invitation code for
-- it. Without a row they may, with a code.
CREATE TABLE registration_settings (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  enabled INTEGER NOT NULL CHECK (enabled IN (0, 1)),
  invitation_required INTEGER NOT NULL CHECK (invitation_required IN (0, 1))
);
