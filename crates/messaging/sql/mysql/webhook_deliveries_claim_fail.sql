UPDATE rume_webhook_deliveries
SET status = 'failed',
    lease_token = NULL,
    lease_expires_at = NULL,
    last_response = COALESCE(last_response, ?),
    updated_at = NOW(6)
WHERE id = ?;
