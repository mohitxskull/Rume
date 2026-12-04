SELECT EXISTS(SELECT 1 FROM rume_jobs WHERE status = 'in_flight' AND assigned_worker IN (/*IN*/))
