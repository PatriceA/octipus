-- Would compacting idle CLI chats before their prompt cache expires pay off?
-- (docs/plans/ecosystem-learnings-2026-11.md, A2.) Reads only, and prints
-- counts and token numbers: no titles, texts, names or ids.
--
--   psql "$DATABASE_URL" -f scripts/measure-cache-expiry.sql
--   docker compose exec -T octipus-db psql -U octipus -d octipus < scripts/measure-cache-expiry.sql
--
-- A turn is one answer of a chat's own agent. Its pause runs from the end of
-- the turn before it, in the same chat and on the same model, to its start.
\set ON_ERROR_STOP on
\pset footer off
BEGIN TRANSACTION READ ONLY;

\echo
\echo '1. Tokens written to the cache per turn, by the pause before it (last 90 days)'
\echo '   A jump from one row to the next shows where the cache expires, and what that costs.'
WITH turns AS (
  SELECT c.session_id, c.metadata->>'actualModel' AS model, c.agent_id,
         min(a.created_at) AS started, max(c.created_at) AS ended,
         sum(c.cache_creation_tokens) AS written, sum(c.cached_input_tokens) AS cached
    FROM cost_log c JOIN agents a ON a.id::text = c.agent_id
   WHERE c.metadata->>'provider' = 'cli' AND a.metadata->>'root' = 'true'
     AND c.request_type = 'chat' AND c.created_at > now() - interval '90 days'
   GROUP BY 1, 2, 3
), paused AS (
  SELECT *, started - lag(ended) OVER (PARTITION BY session_id, model ORDER BY started) AS pause FROM turns
)
SELECT model,
       CASE WHEN pause <= interval '5 minutes' THEN '1: up to 5 min'
            WHEN pause <= interval '1 hour' THEN '2: 5 min to 1 h'
            WHEN pause <= interval '1 day' THEN '3: 1 h to 1 day'
            ELSE '4: over 1 day' END AS pause_before,
       count(*) AS turns,
       percentile_disc(0.5) WITHIN GROUP (ORDER BY written) AS median_written,
       percentile_disc(0.9) WITHIN GROUP (ORDER BY written) AS p90_written,
       percentile_disc(0.5) WITHIN GROUP (ORDER BY cached) AS median_read_from_cache,
       count(*) FILTER (WHERE written >= 100000) AS turns_writing_100k
  FROM paused WHERE pause IS NOT NULL
 GROUP BY 1, 2 ORDER BY 1, 2;

\echo
\echo '2. What happens to a CLI chat that was left alone for more than an hour'
\echo '   Compacting early only pays for chats somebody comes back to.'
WITH turns AS (
  SELECT c.session_id, c.metadata->>'actualModel' AS model, c.agent_id,
         min(a.created_at) AS started, max(c.created_at) AS ended,
         sum(c.cache_creation_tokens) AS written
    FROM cost_log c JOIN agents a ON a.id::text = c.agent_id
   WHERE c.metadata->>'provider' = 'cli' AND a.metadata->>'root' = 'true'
     AND c.request_type = 'chat' AND c.created_at > now() - interval '90 days'
   GROUP BY 1, 2, 3
), next AS (
  SELECT model, ended,
         lead(started) OVER w AS back_at, lead(written) OVER w AS written_on_return
    FROM turns WINDOW w AS (PARTITION BY session_id, model ORDER BY started)
), idle AS (
  SELECT *, back_at IS NOT NULL AS came_back FROM next
   WHERE coalesce(back_at, now()) - ended > interval '1 hour'
     -- A chat left less than a week ago can still be continued: not counted.
     AND (back_at IS NOT NULL OR ended < now() - interval '7 days')
)
SELECT model, count(*) AS left_over_an_hour,
       count(*) FILTER (WHERE came_back) AS continued_later,
       round(100.0 * count(*) FILTER (WHERE came_back) / count(*)) AS percent_continued,
       count(*) FILTER (WHERE written_on_return >= 100000) AS continued_writing_100k,
       coalesce(sum(written_on_return), 0) AS tokens_written_on_return
  FROM idle GROUP BY 1 ORDER BY 1;

ROLLBACK;
