ALTER TABLE users
ADD COLUMN password_change_required INTEGER NOT NULL DEFAULT 0
CHECK (password_change_required IN (0, 1));

CREATE TABLE user_totp (
  user_id INTEGER PRIMARY KEY,
  secret TEXT NOT NULL,
  confirmed_at TEXT,
  last_used_step INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL
);

CREATE TABLE user_recovery_codes (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  user_id INTEGER NOT NULL,
  code_hash TEXT NOT NULL,
  used_at TEXT,
  created_at TEXT NOT NULL
);

CREATE INDEX idx_user_recovery_codes_user ON user_recovery_codes(user_id);

CREATE TABLE user_passkeys (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  user_id INTEGER NOT NULL,
  credential_id TEXT NOT NULL UNIQUE,
  public_key TEXT NOT NULL,
  counter INTEGER NOT NULL DEFAULT 0,
  transports TEXT,
  aaguid TEXT,
  name TEXT NOT NULL,
  rp_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  last_used_at TEXT,
  deleted_at TEXT
);

CREATE INDEX idx_user_passkeys_user ON user_passkeys(user_id) WHERE deleted_at IS NULL;

CREATE TABLE auth_challenges (
  challenge_key TEXT PRIMARY KEY,
  kind TEXT NOT NULL,
  user_id INTEGER,
  payload TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  created_at TEXT NOT NULL,
  attempts INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX idx_auth_challenges_expires ON auth_challenges(expires_at);
