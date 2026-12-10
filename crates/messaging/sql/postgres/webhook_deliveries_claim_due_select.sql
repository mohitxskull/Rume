SELECT
    id,
    endpoint_id,
    event_type,
    payload::text AS payload,
    status,
    attempt,
    to_char(next_attempt_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS next_attempt_at,
    last_response,
    lease_token,
    to_char(created_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS created_at,
    to_char(updated_at AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS updated_at
FROM rume_webhook_deliveries
WHERE (status = 'pending' AND (next_attempt_at IS NULL OR next_attempt_at <= clock_timestamp()))
   OR (status = 'in_flight' AND ((lease_expires_at IS NOT NULL AND lease_expires_at <= clock_timestamp())
       OR (lease_expires_at IS NULL AND next_attempt_at IS NOT NULL AND next_attempt_at <= clock_timestamp())))
ORDER BY created_at ASC
LIMIT $1
FOR UPDATE SKIP LOCKED;
