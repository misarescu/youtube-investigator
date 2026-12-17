-- Schema 12 recorded one unit per search. Preserve those charges and the
-- active cooldown. The first caller supplies the workspace's unit limit.
ALTER TABLE discovery_quota ADD COLUMN units_spent INTEGER NOT NULL DEFAULT 0;
ALTER TABLE discovery_quota ADD COLUMN unit_budget INTEGER;
UPDATE discovery_quota SET units_spent=spent;

-- Existing citation sets have no recorded creator. Reserve "local" for them.
ALTER TABLE result_sets ADD COLUMN actor TEXT NOT NULL DEFAULT 'local';
CREATE INDEX result_sets_actor ON result_sets(actor,expires);
CREATE INDEX tasks_creator ON tasks(creator);
CREATE INDEX runs_actor ON runs(actor);
CREATE INDEX findings_actor ON findings(actor);
CREATE INDEX reviews_actor ON reviews(actor);
