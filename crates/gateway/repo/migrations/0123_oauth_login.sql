-- OAuth login bindings and short-lived authorization-code state.
--
-- Provider credentials (client id/secret) live in deployment environment
-- variables, not in the database, so backups never carry OAuth secrets.
-- `provider_user_id` is the provider's immutable numeric account id; the
-- unique pair is the login lookup key.
CREATE TABLE user_oauth_identities (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  user_id INTEGER NOT NULL,
  provider TEXT NOT NULL,
  provider_user_id TEXT NOT NULL,
  created_at TEXT NOT NULL,
  UNIQUE (provider, provider_user_id)
);

CREATE INDEX idx_user_oauth_identities_user ON user_oauth_identities(user_id);

CREATE TABLE oauth_states (
  state TEXT PRIMARY KEY,
  provider TEXT NOT NULL,
  redirect_uri TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  created_at TEXT NOT NULL
);

CREATE INDEX idx_oauth_states_expires_at ON oauth_states(expires_at);
