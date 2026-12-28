ALTER TABLE workspaces ADD COLUMN last_opened_at INTEGER;

-- Existing workspaces start their inactivity clock at upgrade time.
UPDATE workspaces SET last_opened_at = CAST(strftime('%s', 'now') AS INTEGER);
