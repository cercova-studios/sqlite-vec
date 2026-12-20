"""Run with an enabled vec0 library followed by any disabled libraries."""
import itertools
import json
import random
import sqlite3
import sys
from pathlib import Path

if not __debug__:
    raise RuntimeError("Run with assertions enabled")


def connect(path):
    db = sqlite3.connect(":memory:")
    db.enable_load_extension(True)
    db.load_extension(str(Path(path).resolve()))
    db.enable_load_extension(False)
    return db


def optimum(rows, k):
    for size in range(min(k, len(rows)), -1, -1):
        feasible = [
            (sum(r[3] for r in pick), sorted(r[0] for r in pick))
            for pick in itertools.combinations(rows, size)
            if len({r[1] for r in pick}) == len({r[2] for r in pick}) == size
        ]
        if feasible:
            return min(feasible)


def reference(rows, k):
    result = []
    for a in sorted({r[1] for r in rows}):
        seen = set()
        for r in sorted(rows, key=lambda r: (r[3], r[0])):
            if r[1] == a and r[2] not in seen:
                seen.add(r[2])
                result.append(r)
                if len(seen) == k:
                    break
    return result


def read(rows, groups, k):
    db.execute("delete from edges")
    db.executemany("insert into edges values(?,?,?,?)", rows)
    sql = "select vec_reduce_pairs(id,a,b,c,?,?) from edges"
    return [tuple(r) for r in json.loads(db.execute(sql, (groups, k)).fetchone()[0])]


def reject(query, fragment):
    try:
        db.execute(query).fetchall()
    except sqlite3.OperationalError as exc:
        assert fragment in str(exc), exc
    else:
        raise AssertionError(query)


for disabled in sys.argv[2:]:
    db = connect(disabled)
    reject("select vec_reduce_pairs(1,0,0,1,1,1)", "no such function")
    db.close()

db = connect(sys.argv[1])
db.execute("create table edges(id,a,b,c)")
rng = random.Random(16014)
for k in range(1, 6):
    for _ in range(100):
        rows = [(i, rng.randrange(5), rng.randrange(5), rng.randrange(4))
                for i in range(rng.randrange(11))]
        rng.shuffle(rows)
        kept = read(rows, 5, k)
        assert kept == reference(rows, k) == read(rows[::-1], 5, k)
        assert optimum(kept, k) == optimum(rows, k)

limit = 2**63 - 1
rows = [(-limit-1, 4095, -limit-1, limit), (limit, 0, limit, limit-1)]
assert read(rows, 4096, 64) == reference(rows, 64)
rows = [(i, 0, i % 90, 1000-i) for i in range(200)]
for k in range(1, 65):
    assert read(rows, 1, k) == reference(rows, k)

for args in ("1,0,1,0,1,0", "1,0,1,0,1,65", "1,0,1,0,4097,1",
             "1,0,1,0.5,1,1", "1,0,1,1e300,1,1", "1,0,1,-1,1,1",
             "1,0,1,'2',1,1", "1,0,NULL,0,1,1", "1,0,1,0,1,1.0"):
    reject(f"select vec_reduce_pairs({args})", "Invalid vec_reduce_pairs")
reject("select vec_reduce_pairs(id,a,b,c,1,1+id%2) from edges", "Invalid vec_reduce_pairs")
db.execute("create view indirect as select vec_reduce_pairs(id,a,b,c,1,1) from edges")
reject("select * from indirect", "unsafe use")
print("500 exhaustive comparisons, k=1..64, integer limits, invalid arguments and direct-only checks passed")
