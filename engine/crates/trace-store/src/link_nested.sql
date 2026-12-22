-- Reconcile marked receipts in this session. Even a later duplicate can
-- invalidate a previously unique parent, child or returned receipt.
SELECT p.run,p.id,c.id,r.id,q.id
FROM boundary_keys b
JOIN events q ON q.run=b.run AND q.id=b.id
JOIN events p ON p.run=q.run AND p.kind='call' AND p.link=q.link
JOIN boundary_keys a ON a.run=p.run AND a.id=p.id AND a.role='call'
JOIN events r ON r.run=p.run AND r.kind='result' AND r.link=p.link
JOIN events c ON c.run=p.run AND c.kind='command_completion' AND c.link=b.child
JOIN boundary_keys x ON x.run=c.run AND x.id=c.id AND x.role='command_completion'
WHERE b.run=?1 AND b.role='command'
  AND a.turn_key=b.turn_key AND x.turn_key=b.turn_key
  AND p.turn=c.turn AND c.turn=r.turn AND p.id<c.id AND c.id<r.id
  AND q.line=r.line AND p.link<>c.link
  AND c.status=q.status AND c.exit_code=q.exit_code
  AND (SELECT count(*) FROM boundary_keys k WHERE k.run=b.run AND k.role='command' AND k.child=b.child)=1
  AND (SELECT count(*) FROM events e WHERE e.run=p.run AND e.kind IN ('call','result') AND e.link=p.link)=2
  AND (SELECT count(*) FROM events e WHERE e.run=c.run AND e.kind IN
       ('call','result','command_completion','mcp_completion','file_completion') AND e.link=c.link)=1
