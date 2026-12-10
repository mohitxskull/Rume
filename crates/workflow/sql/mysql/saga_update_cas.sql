UPDATE rume_sagas
SET saga_name = ?,
    status_json = ?,
    completed_steps_json = ?,
    compensated_steps_json = ?,
    is_terminal = ?,
    updated_at = ?,
    version = version + 1
WHERE saga_id = ?
  AND version = ?
  AND (
        (? IS NOT NULL AND claim_token = ? AND claim_expires_at > FLOOR(UNIX_TIMESTAMP(NOW(3)) * 1000))
        OR (? IS NULL AND (claim_expires_at IS NULL OR claim_expires_at <= FLOOR(UNIX_TIMESTAMP(NOW(3)) * 1000)))
      )
  AND tenant_id <=> ?;
