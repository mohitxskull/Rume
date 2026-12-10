UPDATE rume_leaders
SET expires_at = 0
WHERE role = $1 AND candidate_id = $2 AND term = $3 AND expires_at > 0
