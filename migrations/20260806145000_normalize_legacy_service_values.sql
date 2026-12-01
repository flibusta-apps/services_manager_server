-- Use a version before 20260806150000 so fresh upgrades normalize legacy data
-- before the historical checks run. Its checks are skipped when these names
-- already exist; deployed schemas apply this missing version on the next boot.
ALTER TABLE services
    DROP CONSTRAINT IF EXISTS services_status_check,
    DROP CONSTRAINT IF EXISTS services_cache_check,
    ADD CONSTRAINT services_status_check CHECK (status IN ('approved', 'pending', 'blocked')) NOT VALID,
    ADD CONSTRAINT services_cache_check CHECK (cache IN ('original', 'cache', 'no_cache')) NOT VALID;

-- Old book_bot used the buffer service for this mode (rather than reading the
-- original cache); the current equivalent is BotCache::Cache (copy mode).
UPDATE services SET cache = 'cache' WHERE cache = 'buffer';

ALTER TABLE services
    VALIDATE CONSTRAINT services_status_check,
    VALIDATE CONSTRAINT services_cache_check;
