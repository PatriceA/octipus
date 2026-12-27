-- One active 1:1 session per user and Mattermost chat, as for the other
-- chat platforms (0121).
DROP INDEX IF EXISTS sessions_user_channel_active_uniq_idx;
--> statement-breakpoint
CREATE UNIQUE INDEX IF NOT EXISTS sessions_user_channel_active_uniq_idx
  ON sessions(user_id, channel_type, channel_id)
  WHERE status = 'active'
    AND channel_type IN ('telegram', 'slack', 'whatsapp', 'teams', 'discord', 'mattermost')
    AND group_channel_id IS NULL;
