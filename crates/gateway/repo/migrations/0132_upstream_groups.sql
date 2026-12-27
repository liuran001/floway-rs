-- Upstream groups: permission rules speak of a group as of one upstream, and
-- its upstreams may take part of their configuration from it. The Node and
-- Workers targets store them for the deployments that offer them and do not read
-- them; they refuse the rules about a group instead of passing over them.
--
-- `shared_json` holds what the group states, as the body of an edit of an
-- upstream does: config, manual_models, disabled_public_model_ids,
-- model_prefix, option_overrides, proxy_fallback_list. A save writes it into the
-- upstreams themselves, so that a request reads them alone. `kind` is that of
-- the upstreams which may take a configuration from the group.
--
-- `routing` is how a request is given to the upstreams of the group: `ordered`
-- tries them by their priority, `random` in an order drawn for each request.
CREATE TABLE upstream_groups (
  id TEXT PRIMARY KEY,
  name TEXT NOT NULL UNIQUE COLLATE NOCASE,
  hue INTEGER NOT NULL CHECK (hue >= 0 AND hue < 360),
  kind TEXT,
  shared_json TEXT NOT NULL DEFAULT '{}',
  routing TEXT NOT NULL DEFAULT 'ordered' CHECK (routing IN ('ordered', 'random')),
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);

-- An upstream is in one group at most. No foreign key to `upstreams`: a later
-- migration that rebuilds that table would empty this one.
-- `own_sections_json` names the parts that the upstream does not take from the
-- group: config, models, prefix, options, proxies.
CREATE TABLE upstream_group_members (
  upstream_id TEXT PRIMARY KEY,
  group_id TEXT NOT NULL REFERENCES upstream_groups(id) ON DELETE CASCADE,
  own_sections_json TEXT NOT NULL DEFAULT '[]'
);

CREATE INDEX idx_upstream_group_members_group ON upstream_group_members(group_id, upstream_id);
