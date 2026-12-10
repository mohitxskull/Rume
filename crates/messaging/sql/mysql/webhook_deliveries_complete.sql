UPDATE rume_webhook_deliveries
SET status = ?,
    attempt = ?,
    next_attempt_at = CAST(? AS DATETIME(6)),
    last_response = ?,
    lease_token = NULL,
    lease_expires_at = NULL,
    updated_at = CAST(? AS DATETIME(6))
WHERE id = ?
  AND lease_token = ?
  AND status = 'in_flight'
  AND next_attempt_at = COALESCE(CAST(? AS DATETIME(6)), next_attempt_at);
