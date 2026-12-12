UPDATE rume_webhook_deliveries
SET status = 'in_flight',
    attempt = ?,
    lease_token = ?,
    next_attempt_at = DATE_ADD(NOW(6), INTERVAL ? MICROSECOND),
    lease_expires_at = DATE_ADD(NOW(6), INTERVAL ? MICROSECOND),
    updated_at = NOW(6)
WHERE id = ?;
