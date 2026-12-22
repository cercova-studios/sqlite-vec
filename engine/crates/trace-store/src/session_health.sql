WITH signals AS (
 SELECT run, count(*) FILTER (WHERE kind='interrupt') AS turn_interrupts,
        count(*) FILTER (WHERE kind='tool_interruption') AS tool_interrupts,
        count(*) FILTER (WHERE kind='command') AS receipts,
        count(*) FILTER (WHERE kind='command' AND exit_code<>0) AS nonzero
 FROM events GROUP BY run
)
SELECT s.run,s.harness,s.turns,count(c.id) AS calls,
       count(*) FILTER (WHERE c.status='ok') AS ok,
       count(*) FILTER (WHERE c.status='error') AS errors,
       count(*) FILTER (WHERE c.status='unknown' AND c.result_id IS NOT NULL) AS returned_unknown,
       count(c.id) FILTER (WHERE c.result_id IS NULL) AS missing,
       turn_interrupts,tool_interrupts,receipts,nonzero
FROM sessions s JOIN signals USING(run) LEFT JOIN spans c USING(run)
GROUP BY s.run ORDER BY s.run
