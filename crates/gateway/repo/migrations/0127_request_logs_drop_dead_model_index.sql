-- Drop the unused model index on request_logs: model filters evaluate
-- `instr(lower(coalesce(model, '') || ' ' || coalesce(requested_model, '')), lower(?))`
-- which cannot utilize a B-tree index, so maintaining this index only bloats
-- the database file and page-cache footprint on every insert.
DROP INDEX IF EXISTS idx_request_logs_model_created;
