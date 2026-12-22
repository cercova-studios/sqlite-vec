"""Run against an explicitly selected build, independent of dist/ and pytest."""
import random
import sqlite3
import struct
import sys
from pathlib import Path


def vector(*values):
    return struct.pack(f"={len(values)}f", *values)


def rejects(sql, params=()):
    try:
        db.execute(sql, params).fetchall()
    except sqlite3.Error:
        return
    raise AssertionError((sql, params))


if not __debug__ or len(sys.argv) != 3 or sys.argv[2] not in ("on", "off"):
    raise SystemExit("Run with assertions enabled and arguments EXTENSION on|off")
db = sqlite3.connect(":memory:")
db.enable_load_extension(True)
db.load_extension(str(Path(sys.argv[1]).resolve()))
db.enable_load_extension(False)
db.execute("create virtual table v using vec0(embedding float[2])")
db.executemany("insert into v(rowid,embedding) values(?,?)", [
    (0, vector(0, 0)), (10, vector(1, 2**-30)),
    (20, vector(1, 0)), (-4, vector(1, 0)),
])
q = vector(0, 0)
sql = "select rowid,exact_rank from v where embedding match ? and exact_k=?"
eligible = " and rowid in (select id from allowed)"
order = " order by exact_rank"
assert db.execute("select rowid from v where embedding match ? and k=1", (q,)).fetchall() == [(0,)]
if sys.argv[2] == "off":
    rejects(sql, (q, 1))
    sys.exit(0)

db.execute("create table allowed(id)")
db.executemany("insert into allowed values(?)", [(None,), (10,), (20,), (-4,), (20,)])
# A lookup join must not refill the missing nearest row or reset the rank.
db.execute("create table d(id integer primary key, t text)")
db.executemany("insert into d values(?,?)", [(-4, "second"), (20, "third"), (10, "last")])
for analyzed in (False, True):
    if analyzed:
        db.execute("analyze")
    for tables in ("v join d", "d join v"):
        lookup = (f"select d.t, v.exact_rank from {tables} on d.id = v.rowid "
                  "where v.embedding match ? and v.exact_k = 2")
        assert db.execute(lookup + order, (q,)).fetchall() == [("second", 2)]
        assert db.execute(lookup + " and v.rowid in (?)" + order, (q, 10)).fetchall() == [
            ("last", 1)
        ]
        assert db.execute(lookup + " and v.rowid in (10,20)" + order, (q,)).fetchall() == [
            ("third", 1), ("last", 2)
        ]

# SQLite turns a one-element IN list into equality before planning.
for predicate in (" and rowid in (?)", " and rowid = ?"):
    assert db.execute(sql + predicate, (q, 1, 10)).fetchall() == [(10, 1)]
    for value in (None, 99):
        assert db.execute(sql + predicate, (q, 1, value)).fetchall() == []
    rejects(sql + predicate, (q, 1, 1.5))

for reverse in (0, 1):
    db.execute(f"pragma reverse_unordered_selects={reverse}")
    assert db.execute(sql + eligible + order, (q, 2)).fetchall() == [(-4, 1), (20, 2)]
    page = f"with t as materialized ({sql + eligible}) select * from t order by exact_rank limit 1 offset 1"
    assert db.execute(page, (q, 2)).fetchall() == [(20, 2)]
db.execute("insert into allowed values(1.5)")
rejects(sql + eligible, (q, 2))
db.execute("delete from allowed")
assert not db.execute(sql + eligible, (q, 10)).fetchall()
db.execute("savepoint before_update")
db.execute("update v set embedding=? where rowid=0", (vector(3, 0),))
assert db.execute(sql + order, (q, 1)).fetchone() == (-4, 1)
db.execute("rollback to before_update")
assert db.execute(sql + order, (q, 1)).fetchone() == (0, 1)
assert db.execute("select exact_rank from v where embedding match ? and k=1", (q,)).fetchone() == (None,)
for k in [None, 0, -1, 1.5, "1", 4097]:
    rejects(sql, (q, k))
for value in [None, "[0,0]", vector(0), vector(float("inf"), 0), vector(float("nan"), 0)]:
    rejects(sql, (value, 1))
for extra in [" and k=1", " and mmr_lambda=.5", " and distance<1", " order by distance", order + " desc"]:
    rejects(sql + extra, (q, 1))
rejects("insert into v(embedding,exact_k) values(?,1)", (q,))
rejects("update v set exact_rank=3")
for i, spec in enumerate(["embedding int8[2]", "embedding float[2], tag int",
                          "embedding float[2] distance_metric=cosine", "embedding float[4097]",
                          "exact_k float[2]", "exact_rank float[2]", "embedding float[2] indexed by hnsw(m=4)"]):
    db.execute(f"create virtual table t{i} using vec0({spec})")
    assert not db.execute(f"select 1 from pragma_table_xinfo('t{i}') where hidden and name='exact_rank'").fetchall()


db.execute("delete from v")
rejects(sql, (vector(float("nan"), 0), 1))
db.execute("insert into v(embedding) values(?)", (vector(3e38, 3e38),))
rejects(sql, (q, 1))


def units(x):
    numerator, denominator = x.as_integer_ratio()
    return (numerator << 149) // denominator


rng = random.Random(68)
for dim in (1, 7, 384, 4096):
    def sample():
        return vector(*(rng.randint(-15, 15) * 2.0**rng.randint(-149, 100) for _ in range(dim)))

    def decode(blob):
        return [units(x) for x in struct.unpack(f"={dim}f", blob)]

    rows = [(i, sample()) for i in range(-20, 21)]
    db.execute("drop table v")
    db.execute(f"create virtual table v using vec0(embedding float[{dim}], chunk_size=8)")
    db.executemany("insert into v(rowid,embedding) values(?,?)", rows)
    query = sample()
    target = decode(query)
    ideal = sorted((sum((x-y)**2 for x, y in zip(decode(b), target)), i) for i, b in rows)
    for k in (1, 10, 4096):
        assert db.execute(sql + order, (query, k)).fetchall() == [
            (i, rank) for rank, (_, i) in enumerate(ideal[:k], 1)
        ]
print("exact flat SQL passed")
