-- Make the journal a real child of its run so deleting a run deletes its
-- entries. Orphaned entries are removed first so the constraint can be added.
DELETE e FROM rume_workflow_entries e
LEFT JOIN rume_workflow_runs r ON r.id = e.run_id
WHERE r.id IS NULL;

ALTER TABLE rume_workflow_entries
    ADD CONSTRAINT rume_workflow_entries_run_fk
    FOREIGN KEY (run_id) REFERENCES rume_workflow_runs(id) ON DELETE CASCADE;
