SELECT id, endpoint_id, event_type, payload, status, attempt, next_attempt_at, last_response, lease_token, created_at, updated_at
FROM rume_webhook_deliveries
WHERE (status = 'pending' AND (next_attempt_at IS NULL OR next_attempt_at <= (strftime('%Y-%m-%dT%H:%M:%f','now') || '000Z')))
   OR (status = 'in_flight' AND ((lease_expires_at IS NOT NULL AND lease_expires_at <= (strftime('%Y-%m-%dT%H:%M:%f','now') || '000Z'))
       OR (lease_expires_at IS NULL AND next_attempt_at IS NOT NULL AND next_attempt_at <= (strftime('%Y-%m-%dT%H:%M:%f','now') || '000Z'))))
ORDER BY created_at ASC
LIMIT ?1;
