UPDATE rume_webhook_deliveries
SET status = 'in_flight',
    attempt = ?2,
    lease_token = ?3,
    next_attempt_at = (strftime('%Y-%m-%dT%H:%M:%f','now','+' || ?4 || ' seconds') || '000Z'),
    lease_expires_at = (strftime('%Y-%m-%dT%H:%M:%f','now','+' || ?4 || ' seconds') || '000Z'),
    updated_at = (strftime('%Y-%m-%dT%H:%M:%f','now') || '000Z')
WHERE id = ?1;
