"""Run explicitly against a SQLITE_VEC_ENABLE_WIDE_COSINE=1 build."""
import math
import random
import struct

import pytest


def f32(values):
    return struct.pack(f"{len(values)}f", *values)


def test_precision_before_cutoff(db):
    db.execute("create virtual table v using vec0(x float[2] distance_metric=cosine)")
    # Both distances round to 1 in float32. The higher score has the larger
    # rowid, so ordering by rowid after rounding cannot recover the winner.
    db.executemany("insert into v(rowid,x) values (?,?)",
                   [(1, "[0,1]"), (9, "[0.000000001,1]")])
    sql = "select rowid,distance from v where x match '[1,0]' and k=?"
    assert tuple(db.execute(sql, (1,)).fetchone()) == (9, 1.0)
    assert [r[0] for r in db.execute(sql, (2,))] == [9, 1]


def test_cross_chunk_equal_and_undefined(db):
    db.execute("create virtual table v using vec0(x float[2] distance_metric=cosine, chunk_size=8)")
    ids = list(range(20, -21, -1))
    db.executemany("insert into v(rowid,x) values (?,?)",
                   [(i, "[1,0]" if i % 2 else "[0,0]") for i in ids])
    sql = "select rowid,distance from v where x match '[1,0]' and k=?"
    expected = sorted(i for i in ids if i % 2)
    assert [r[0] for r in db.execute(sql, (13,))] == expected[:13]
    assert [tuple(r) for r in db.execute(sql, (42,))] == (
        [(i, 0.0) for i in expected] +
        [(i, None) for i in sorted(ids) if not i % 2])
    assert [r[0] for r in db.execute(sql + " and distance <= 1", (42,))] == expected


@pytest.mark.parametrize("dims", [3, 384])
def test_filtered_cosine(db, dims):
    db.execute(f"create virtual table v using vec0(tenant integer partition key, "
               f"g integer, x float[{dims}] distance_metric=cosine, chunk_size=16)")
    rng = random.Random(326)
    def vector():
        return f32([rng.uniform(-1, 1) for _ in range(dims)])
    blobs = {i: vector() for i in range(149, 0, -1)}
    db.executemany("insert into v(rowid,tenant,g,x) values (?,?,?,?)",
                   [(i, i % 2, i % 3, b) for i, b in blobs.items()])
    query = vector()
    def score(b):
        a, x = (struct.unpack(f"{dims}f", v) for v in (query, b))
        return sum(u*v for u,v in zip(a,x)) / (math.hypot(*a) * math.hypot(*x))
    scores = {i: score(b) for i,b in blobs.items() if i % 2 and i % 3 and i > 10}
    order = sorted(scores, key=lambda i: (-scores[i], i))
    db.execute("create table allowed(id integer primary key)")
    db.executemany("insert into allowed values (?)", [(i,) for i in blobs if i > 10])
    for k in (1, 7, 16, 30, 200):
        rows = db.execute("select rowid,distance from v where x match ? and k=? "
                          "and tenant=1 and g!=0 and rowid in (select id from allowed) "
                          "order by distance", (query,k)).fetchall()
        assert [r[0] for r in rows] == order[:k]
        for i,d in rows:
            assert d == pytest.approx(1-scores[i], abs=1e-6)
