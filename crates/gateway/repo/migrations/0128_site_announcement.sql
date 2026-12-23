-- Optional operator-authored site announcement rendered on the dashboard
-- Overview page. NULL disables the banner.
ALTER TABLE site_settings
  ADD COLUMN announcement TEXT;
