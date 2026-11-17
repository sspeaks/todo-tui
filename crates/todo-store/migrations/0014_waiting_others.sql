-- P3 M15 follow-up: an Item waits on several people (a meeting's). The first
-- stays in waiting_on_person_id / waiting_on_text, so what reads one person
-- still does; everyone else is a JSON list of PersonRefs, in order, as
-- events hold them: [{"person": "<ulid>"} | {"free_text": "…"}]. Forward
-- only: databases at version 13 exist.
ALTER TABLE items ADD COLUMN waiting_others TEXT NOT NULL DEFAULT '[]';
