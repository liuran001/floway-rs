-- Per-request lightweight metadata log table and site-level log settings.
--
-- Decoupled from both hourly aggregated stats (`usage`, `performance`) and
-- per-key full payload capture (`dump_records` + FileStore):
--   - Hourly stats remain permanently written regardless of log settings.
--   - `request_logs` records lightweight per-request metadata (identity, model,
--     upstream, tokens including cache breakdown, exact cost snapshot, latency,
--     outcome, and admin-only diagnostics) even when payload dumping is off.
--   - When payload dumping is also enabled on the key, `request_logs.id` shares
--     the same ULID as `dump_records.id` so the UI can seamlessly link them.
CREATE TABLE request_logs (
  id TEXT PRIMARY KEY,
  started_at INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  user_id INTEGER NOT NULL,
  key_id TEXT NOT NULL,
  upstream_id TEXT,
  method TEXT NOT NULL,
  path TEXT NOT NULL,
  operation TEXT NOT NULL,
  requested_model TEXT,
  model TEXT,
  target_api TEXT,
  is_stream INTEGER NOT NULL DEFAULT 0 CHECK (is_stream IN (0, 1)),
  status INTEGER,
  outcome TEXT NOT NULL,
  duration_ms INTEGER NOT NULL DEFAULT 0,
  ttft_ms INTEGER,
  tpot_us INTEGER,
  input_tokens INTEGER NOT NULL DEFAULT 0,
  output_tokens INTEGER NOT NULL DEFAULT 0,
  cache_read_tokens INTEGER NOT NULL DEFAULT 0,
  cache_write_tokens INTEGER NOT NULL DEFAULT 0,
  cache_write_1h_tokens INTEGER NOT NULL DEFAULT 0,
  cost_nanodollars INTEGER,
  cost_usd TEXT,
  usage_detail_json TEXT,
  error_summary TEXT,
  admin_meta_json TEXT,
  has_dump INTEGER NOT NULL DEFAULT 0 CHECK (has_dump IN (0, 1))
);

CREATE INDEX idx_request_logs_created ON request_logs(created_at DESC, id DESC);
CREATE INDEX idx_request_logs_user_created ON request_logs(user_id, created_at DESC, id DESC);
CREATE INDEX idx_request_logs_key_created ON request_logs(key_id, created_at DESC, id DESC);
CREATE INDEX idx_request_logs_upstream_created ON request_logs(upstream_id, created_at DESC, id DESC);
CREATE INDEX idx_request_logs_model_created ON request_logs(model, created_at DESC, id DESC);

ALTER TABLE site_settings
  ADD COLUMN request_log_enabled INTEGER NOT NULL DEFAULT 1 CHECK (request_log_enabled IN (0, 1));
ALTER TABLE site_settings
  ADD COLUMN request_log_retention_days INTEGER CHECK (request_log_retention_days IS NULL OR (request_log_retention_days >= 1 AND request_log_retention_days <= 3650));
ALTER TABLE site_settings
  ADD COLUMN request_log_record_ip INTEGER NOT NULL DEFAULT 1 CHECK (request_log_record_ip IN (0, 1));
ALTER TABLE site_settings
  ADD COLUMN request_log_user_max_range_days INTEGER NOT NULL DEFAULT 90 CHECK (request_log_user_max_range_days >= 1 AND request_log_user_max_range_days <= 3650);
ALTER TABLE site_settings
  ADD COLUMN request_log_user_export_enabled INTEGER NOT NULL DEFAULT 1 CHECK (request_log_user_export_enabled IN (0, 1));
