CREATE TABLE events(
  run INTEGER, seq INTEGER, id INTEGER, parent INTEGER, kind TEXT, status TEXT,
  signature TEXT, tokens INTEGER, offset INTEGER, size INTEGER, digest TEXT, tool TEXT,
  PRIMARY KEY(run, seq), UNIQUE(run, id)
);

CREATE INDEX retries ON events(run, parent, signature, seq);

CREATE VIEW outcomes AS
 WITH usage AS (
 SELECT run, seq, total_tokens, missing FROM (
   SELECT run, seq, kind, sum(coalesce(tokens,0)) OVER ordered AS total_tokens,
          sum(tokens IS NULL) OVER ordered AS missing
   FROM events WINDOW ordered AS
      (PARTITION BY run ORDER BY seq ROWS UNBOUNDED PRECEDING)
 ) WHERE kind='call'
 ), failures AS (
   SELECT f.run, f.seq, min(t.seq) AS retry, min(CASE WHEN t.status='ok' THEN t.seq END) AS win
   FROM events f LEFT JOIN events t
    ON t.run=f.run AND t.parent=f.id AND t.signature=f.signature AND t.seq>f.seq
   WHERE f.kind='call' AND f.status='error' AND f.parent IS NULL
   GROUP BY f.run,f.seq
 ), endings AS (
   SELECT run, max(CASE WHEN kind='end' THEN status END) AS terminal FROM events GROUP BY run
 )
 SELECT f.run, f.seq, f.retry, f.win,
    CASE WHEN f.win IS NOT NULL THEN 'recovered'
         WHEN e.terminal IS NULL THEN 'unknown'
         WHEN e.terminal='interrupted' THEN 'interrupted'
         WHEN f.retry IS NULL THEN 'abandoned' ELSE 'unresolved' END AS outcome,
    CASE WHEN b.missing=a.missing THEN b.total_tokens-a.total_tokens END AS cost
 FROM failures f JOIN endings e ON e.run=f.run
 JOIN usage a ON a.run=f.run AND a.seq=f.seq
 LEFT JOIN usage b ON b.run=f.run AND b.seq=f.win;

CREATE TABLE checkpoint(
        singleton INTEGER PRIMARY KEY CHECK(singleton=1), version TEXT, scope TEXT,
        source_sha256 TEXT, source_bytes INTEGER, lines INTEGER, tail INTEGER, events INTEGER
    );

CREATE VIEW runs AS
        SELECT run,count(*) AS events,sum(kind='call') AS calls,
               sum(status='error') AS errors,sum(tokens) AS known_tokens,
               sum(tokens IS NULL) AS missing_usage,
               max(CASE WHEN kind='end' THEN status END) AS terminal
        FROM events GROUP BY run;
