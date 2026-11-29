-- The branch the user's checkout was on when the task was created; with
-- --push the first draft PR targets its upstream.
ALTER TABLE task ADD COLUMN source_branch TEXT;
