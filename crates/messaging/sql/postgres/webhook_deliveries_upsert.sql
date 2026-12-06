INSERT INTO rume_webhook_deliveries (
    id, endpoint_id, event_type, payload, status, attempt, next_attempt_at, last_response, lease_token, created_at, updated_at
) VALUES ($1, $2, $3, $4::jsonb, $5, $6, $7::timestamptz, $8, $9, $10::timestamptz, $11::timestamptz)
ON CONFLICT (id) DO UPDATE SET
    status = EXCLUDED.status,
    attempt = EXCLUDED.attempt,
    next_attempt_at = EXCLUDED.next_attempt_at,
    last_response = EXCLUDED.last_response,
    lease_token = EXCLUDED.lease_token,
    updated_at = EXCLUDED.updated_at;
