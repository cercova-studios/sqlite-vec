-- Only a new output can finish an ordered chain. Check uniqueness across
-- the entire run, including rows from earlier committed batches.
SELECT r.run,r.link,c.id,i.id,r.id
FROM events r
JOIN mcp_keys z ON z.run=r.run AND z.id=r.id
JOIN events c ON c.run=r.run AND c.kind='call' AND c.link=r.link
JOIN events i ON i.run=r.run AND i.kind='mcp_completion' AND i.link=r.link
JOIN mcp_keys a ON a.run=c.run AND a.id=c.id
JOIN mcp_keys b ON b.run=i.run AND b.id=i.id
WHERE r.run=?1 AND r.id>?2 AND r.kind='result'
  AND a.signature=b.signature AND a.turn_key=b.turn_key AND a.turn_key=z.turn_key
  AND c.turn=i.turn AND i.turn=r.turn AND c.id<i.id AND i.id<r.id
  AND i.status IN ('ok','error')
  AND (SELECT count(*) FROM events e WHERE e.run=r.run AND e.link=r.link
       AND e.kind IN ('call','result','mcp_completion','command_completion','file_completion'))=3
