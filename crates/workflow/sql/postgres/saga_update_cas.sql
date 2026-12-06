UPDATE rume_sagas
SET saga_name = $2,
    status_json = $3,
    completed_steps_json = $4,
    compensated_steps_json = $5,
    is_terminal = $6,
    updated_at = $7,
    version = version + 1
WHERE saga_id = $1
  AND version = $8
  AND (
        ($9::TEXT IS NOT NULL AND claim_token = $9 AND claim_expires_at > (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT)
        OR ($9::TEXT IS NULL AND (claim_expires_at IS NULL OR claim_expires_at <= (EXTRACT(EPOCH FROM clock_timestamp()) * 1000)::BIGINT))
      )
  AND tenant_id IS NOT DISTINCT FROM $10::TEXT;
