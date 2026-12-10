DELETE FROM rume_outbox WHERE status = 'published' AND created_at <= CAST(UNIX_TIMESTAMP() AS SIGNED) - ? ORDER BY created_at ASC LIMIT ?
