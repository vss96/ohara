-- Opt-in to outward actions at hand-back (push + draft PRs); off by default.
ALTER TABLE task ADD COLUMN push INTEGER NOT NULL DEFAULT 0;
