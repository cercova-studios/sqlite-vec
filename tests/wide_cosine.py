"""Run explicitly against a SQLITE_VEC_ENABLE_WIDE_COSINE=1 build."""
import math
import random
import sqlite3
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


def test_compact_rowid_gather(db):
    db.execute("create virtual table v using vec0(tenant integer partition key, "
               "x float[2] distance_metric=cosine, chunk_size=8)")
    low, high = -(2**63), 2**63 - 1
    ids = [low, high, low+1, low+2, low+3, low+4, high-1]
    db.executemany("insert into v(rowid,tenant,x) values (?,?,'[1,0]')",
                   [(i, 2 if i == low+2 else 1) for i in ids])
    sql = ("select rowid from v where x match '[1,0]' and k=8 "
           "and tenant=1 and rowid in (?,?,?,?)")

    def check(values, expected, compact=True):
        trace = []
        db.set_trace_callback(trace.append)
        try:
            assert [r[0] for r in db.execute(sql, values)] == expected
        finally:
            db.set_trace_callback(None)
        assert any("chunk_id IN (SELECT chunk_id" in t for t in trace) == compact

    # Exclude an unlisted row inside the span and a listed foreign row.
    args = (low+3, low, low+2, low+5)
    check(args, [low, low+3])
    check((high, high-1, high, high), [high-1, high])
    check((low, high, low, high), [low, high], False)
    db.execute("savepoint edit")
    db.execute("delete from v where rowid=?", (low,))
    db.execute("insert into v(rowid,tenant,x) values (?,1,'[1,0]')", (low+5,))
    check(args, [low+3, low+5])
    db.execute("rollback to edit")
    check(args, [low, low+3])
    db.execute("release edit")


@pytest.mark.parametrize("size,step,gather", [
    (0, 1, False), (4096, 1, True), (4097, 1, False),
    (512, 2, True), (512, 3, False),
])
def test_gather_limits(db, size, step, gather):
    db.execute("create virtual table v using vec0(x float[2] distance_metric=cosine)")
    db.execute("create table allowed(id integer primary key)")
    db.executemany("insert into allowed values (?)", [(i * step,) for i in range(size)])
    db.executemany("insert into v(rowid,x) values (?, '[1,0]')", [(i,) for i in range(8)])
    trace = []
    db.set_trace_callback(trace.append)
    try:
        rows = db.execute("select rowid from v where x match '[1,0]' and k=8 "
                          "and rowid in (select id from allowed)").fetchall()
    finally:
        db.set_trace_callback(None)
    assert [r[0] for r in rows] == list(range(0, min(8, size * step), step))
    assert any("chunk_id IN (SELECT chunk_id" in t for t in trace) == gather
    assert any("chunk_id = :gather_chunk" in t for t in trace) == (
        0 < size <= 4096 and not gather
    )


def test_scattered_slot_gather(db):
    db.execute("create virtual table v using vec0(tenant integer partition key, "
               "tag integer, x float[2] distance_metric=cosine, chunk_size=8)")
    ids = [i * 100 for i in range(-24, 25)]
    random.Random(55).shuffle(ids)
    db.executemany("insert into v(rowid,tenant,tag,x) values (?,?,?,'[1,0]')",
                   [(i, i//100 % 3, i//100 % 2) for i in ids])
    db.execute("create table allowed(id integer)")
    allowed = [-2100, 1200, 1400, 1800, 2100, 2200, -2100, -1800, 8100]
    db.executemany("insert into allowed values (?)", [(i,) for i in allowed])
    sql = ("select rowid from v where x match '[1,0]' and k=50 "
           "and tenant in (0,1) and tag=0 and distance < 0.5 "
           "and rowid in (select id from allowed)")
    def read():
        return [r[0] for r in db.execute(sql)]
    assert read() == [-1800, 1200, 1800, 2200]
    db.execute("savepoint edit")
    db.execute("delete from v where rowid=1200")
    db.execute("update v set x='[0,1]' where rowid=1800")
    db.execute("insert into v(rowid,tenant,tag,x) values (8100,0,0,'[1,0]')")
    assert read() == [-1800, 2200, 8100]
    db.execute("rollback to edit")
    assert read() == [-1800, 1200, 1800, 2200]
    db.execute("release edit")
    # Partition parameters can consume the entire SQLite variable budget.
    previous = db.setlimit(sqlite3.SQLITE_LIMIT_VARIABLE_NUMBER, 2)
    try:
        assert read() == [-1800, 1200, 1800, 2200]
    finally:
        db.setlimit(sqlite3.SQLITE_LIMIT_VARIABLE_NUMBER, previous)


@pytest.mark.parametrize("offset", [8, 1, 2])
def test_invalid_gathered_slot(db, offset):
    # Out of bounds, a different row's slot, or an unused slot.
    db.execute("create virtual table v using vec0(x float[2] "
               "distance_metric=cosine, chunk_size=8)")
    db.executemany("insert into v(rowid,x) values (?,'[1,0]')", [(10,), (20,)])
    db.execute("update v_rowids set chunk_offset=? where rowid=10", (offset,))
    with pytest.raises(sqlite3.DatabaseError, match="invalid gathered slot"):
        db.execute("select rowid from v where x match '[1,0]' and k=2 "
                   "and rowid in (10,20)").fetchall()


def test_scattered_text_ids(db):
    db.execute("create virtual table v using vec0(id text primary key, "
               "x float[2] distance_metric=cosine, chunk_size=8)")
    db.executemany("insert into v(id,x) values (?, '[1,0]')",
                   [(str(i),) for i in range(40)])
    sql = ("select id from v where x match '[1,0]' and k=3 "
           "and id in ('39','1','missing','17','1')")
    assert [r[0] for r in db.execute(sql)] == ['1', '17', '39']
    db.commit()
    db.execute("begin")
    db.execute("update v set x='[-1,0]' where id='1'")
    assert [r[0] for r in db.execute(sql)] == ['17', '39', '1']
    db.rollback()
    assert [r[0] for r in db.execute(sql)] == ['1', '17', '39']
