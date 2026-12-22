WITH usage AS (
 SELECT run,id,input_tokens,output_tokens,cache_read,cache_write FROM models
 UNION ALL
 SELECT run,id,input_tokens,output_tokens,cache_read,cache_write FROM events
 WHERE (run,id) IN (SELECT run,max(id) FROM events WHERE kind='cumulative_usage' GROUP BY run)
)
SELECT s.run,s.harness,
       CASE s.harness WHEN 'codex' THEN 'latest cumulative' ELSE 'per message' END AS basis,
       count(u.id) AS samples,count(input_tokens) AS inputs_seen,count(output_tokens) AS outputs_seen,
       sum(input_tokens) AS input_tokens,sum(output_tokens) AS output_tokens,
       sum(cache_read) AS cache_read,sum(cache_write) AS cache_write
FROM sessions s LEFT JOIN usage u USING(run)
GROUP BY s.run ORDER BY s.run
