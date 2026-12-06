UPDATE rume_webhook_deliveries
SET status = 'failed',
    lease_token = NULL,
    lease_expires_at = NULL,
    last_response = COALESCE(last_response, ?2),
    updated_at = (strftime('%Y-%m-%dT%H:%M:%f','now') || '000Z')
WHERE id = ?1;
