CREATE TABLE manifest(version TEXT NOT NULL, scope TEXT NOT NULL, snapshot TEXT NOT NULL, events INTEGER NOT NULL);
CREATE TABLE sessions(
 run INTEGER PRIMARY KEY, harness TEXT NOT NULL, session TEXT NOT NULL,
 source_sha256 TEXT, bytes INTEGER DEFAULT 0, lines INTEGER DEFAULT 0, turns INTEGER DEFAULT 0,
 UNIQUE(harness,session)
);
CREATE TABLE events(
 run INTEGER REFERENCES sessions, id INTEGER, turn INTEGER, kind TEXT, timestamp TEXT,
 tool TEXT, status TEXT, link TEXT, model TEXT, input_tokens INTEGER, output_tokens INTEGER,
 cache_read INTEGER, cache_write INTEGER, exit_code INTEGER,
 line INTEGER, offset INTEGER, size INTEGER, digest TEXT,
 PRIMARY KEY(run,id)
);
CREATE INDEX event_link ON events(run,kind,link,id);
CREATE INDEX event_line ON events(run,line);
-- Private observations. A parent dispatch has no child key until the receipt arrives.
CREATE TABLE boundary_keys(
 run INTEGER, id INTEGER, turn_key TEXT NOT NULL, child TEXT, role TEXT NOT NULL,
 PRIMARY KEY(run,id)
) WITHOUT ROWID;
CREATE INDEX child_receipts ON boundary_keys(run,role,child);
CREATE TABLE nested_calls(
 run INTEGER, parent_id INTEGER NOT NULL, child_id INTEGER, result_id INTEGER NOT NULL,
 receipt_id INTEGER NOT NULL, PRIMARY KEY(run,child_id)
) WITHOUT ROWID;
-- Only direct MCP observations can corroborate an outer call.
CREATE TABLE mcp_keys(
 run INTEGER, id INTEGER, turn_key TEXT NOT NULL, signature TEXT,
 PRIMARY KEY(run,id)
) WITHOUT ROWID;
CREATE TABLE mcp_links(
 run INTEGER, link TEXT, call_id INTEGER NOT NULL, completion_id INTEGER NOT NULL, result_id INTEGER NOT NULL,
 PRIMARY KEY(run,link)
) WITHOUT ROWID;
CREATE VIEW completions AS
 SELECT run,id,turn,kind,status,exit_code FROM events e
 WHERE kind IN ('command_completion','mcp_completion','file_completion')
 AND id=(SELECT max(id) FROM events WHERE run=e.run AND kind=e.kind AND link=e.link);
-- Retain duplicate records as evidence, but count each call ID once.
CREATE VIEW spans AS
 SELECT c.run,c.turn,c.id,c.tool,c.timestamp AS started,r.timestamp AS finished,
        r.id AS result_id,coalesce(r.status,m.status,'unknown') AS status,m.id AS completion_id
 FROM events c LEFT JOIN events r ON r.run=c.run AND r.id=(
    SELECT min(id) FROM events WHERE run=c.run AND kind='result' AND link=c.link AND id>c.id)
 LEFT JOIN mcp_links l ON l.run=c.run AND l.link=c.link AND l.call_id=c.id AND l.result_id=r.id
 LEFT JOIN events m ON m.run=l.run AND m.id=l.completion_id
 WHERE c.kind='call' AND c.id=(
    SELECT min(id) FROM events WHERE run=c.run AND kind='call' AND link=c.link);
-- A streaming message can carry multiple usage snapshots. Keep the last.
CREATE VIEW models AS
 SELECT run,turn,id,timestamp,model,input_tokens,output_tokens,cache_read,cache_write
 FROM events e WHERE kind='model' AND id=(
    SELECT max(id) FROM events WHERE run=e.run AND kind='model' AND link=e.link);
CREATE VIEW runs AS
 SELECT s.run,s.harness,s.turns,count(c.id) AS calls,count(c.id) FILTER(WHERE c.status='error') AS errors,
 count(c.id) FILTER(WHERE c.status='unknown') AS unknown_results
 FROM sessions s LEFT JOIN spans c ON s.run=c.run GROUP BY s.run;
CREATE VIEW outcomes AS
 SELECT run,id,'unknown' AS outcome FROM spans WHERE status='error';
