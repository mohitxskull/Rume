DELETE FROM rume_leaders
WHERE expires_at > 0
  AND expires_at <= (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT - $1
