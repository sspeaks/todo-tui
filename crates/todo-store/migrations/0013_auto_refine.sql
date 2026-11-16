-- P3 M15: auto refine on capture, and Claude's questions (design 6.3,
-- ADR-0012). Only added columns and a table: no rebuild. Forward only:
-- databases at version 12 exist.

-- Who asked for a job (a person, or a capture), when it may run (a
-- capture's wait, or the next try after a failure; NULL is now), how many
-- tries failed, and for a follow-up the Suggestion it answers with what.
ALTER TABLE assistant_jobs ADD COLUMN trigger TEXT NOT NULL DEFAULT 'user'
    CHECK (trigger IN ('user', 'auto'));
ALTER TABLE assistant_jobs ADD COLUMN not_before INTEGER;
ALTER TABLE assistant_jobs ADD COLUMN attempts INTEGER NOT NULL DEFAULT 0;
-- The Suggestion answered, and `[{"question": …, "answer": …}]`.
ALTER TABLE assistant_jobs ADD COLUMN answers_for TEXT;
ALTER TABLE assistant_jobs ADD COLUMN answers TEXT;
CREATE INDEX assistant_jobs_runnable ON assistant_jobs (state, not_before);

-- Each Item Claude answered for, with a hash of exactly what it was asked:
-- an auto refine whose input is unchanged since is not asked again.
CREATE TABLE assistant_calls (
    job_id     TEXT NOT NULL REFERENCES assistant_jobs (id),
    item_id    TEXT NOT NULL,
    input_hash TEXT NOT NULL,
    at         INTEGER NOT NULL,
    PRIMARY KEY (job_id, item_id)
) STRICT;
CREATE INDEX assistant_calls_by_item ON assistant_calls (item_id, input_hash);

-- What Claude asks, as a JSON list; NULL for none.
ALTER TABLE suggestions ADD COLUMN questions TEXT;

-- A Claude Suggestion waits on the Item: the row's ✦. Kept by the store as
-- has_conflict is; set here for those that wait already.
ALTER TABLE items ADD COLUMN has_suggestion INTEGER NOT NULL DEFAULT 0;
UPDATE items SET has_suggestion = 1
 WHERE id IN (SELECT item_id FROM suggestions
               WHERE source = 'claude' AND state IN ('pending', 'partially_applied'));
