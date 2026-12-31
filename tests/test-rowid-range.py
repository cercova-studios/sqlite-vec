import pytest


def plan(db, sql, args=()):
    return " ".join(row[3] for row in db.execute("explain query plan " + sql, args))


@pytest.mark.parametrize("key", ["rowid", "id"])
def test_integer_range(db, key):
    pk = "" if key == "rowid" else "id integer primary key,"
    db.execute(f"create virtual table v using vec0({pk} tenant integer partition key, x float[1])")
    db.execute("create table ref(id integer primary key)")
    ids = [-(2**63), -7, -2, 0, 2, 8, 2**63 - 1]
    for i in reversed(ids):
        db.execute(f"insert into v({key},tenant,x) values (?,1,'[1]')", [i])
        db.execute("insert into ref values (?)", [i])

    for where, args in [
        ("@ between ? and ?", (-7, 2)),
        ("@ >= ? and @ < ?", (-(2**63), 2**63 - 1)),
        ("@ > ? and @ <= ?", (0, 8)),
        ("@ > ?", (2**63 - 1,)),
        ("@ < ?", (-(2**63),)),
        ("@ <= ?", (None,)),
        ("@ >= ?", (b"3",)),
        ("@ > ?", ("-3",)),
        ("@ < ?", (1.5,)),
        ("@ >= 2 and @ < 0", ()),
        ("@ > -7 and @ >= 0 and @ < 8", ()),
    ]:
        q = f"select {key} from v where {where.replace('@', key)} order by 1"
        # The visible vec0 ID has no affinity. Unary + removes INTEGER affinity.
        ref = f"select id from ref where {where.replace('@', '+id')} order by 1"
        assert [r[0] for r in db.execute(q, args)] == [r[0] for r in db.execute(ref, args)]
    update = "update v set x='[9]' where " + key + " between -2 and 2"
    assert "1>___<___" in plan(db, update)
    db.execute("savepoint edit")
    db.execute(update)
    assert [row[0] for row in db.execute(
        f"select {key} from v where vec_distance_l2(x,'[9]')=0 order by 1"
    )] == [-2, 0, 2]
    db.execute("rollback to edit")
    assert db.execute("select count(*) from v where vec_distance_l2(x,'[1]')=0").fetchone()[0] == len(ids)
    db.execute("release edit")
    db.execute(f"delete from v where {key} > 0")
    assert [r[0] for r in db.execute(f"select {key} from v order by 1")] == ids[:4]


def test_range_scan_join_and_fallbacks(db):
    db.execute("create virtual table v using vec0(x float[1])")
    db.executemany("insert into v(rowid,x) values (?,?)", [(1, "[1]"), (2, "[2]"), (3, "[3]")])
    db.execute("create table bounds(lo,hi)")
    db.executemany("insert into bounds values (?,?)", [(1, 2), (2, 3), (5, 6)])
    sql = ("select lo,v.rowid from bounds left join v on v.rowid between lo and hi "
           "order by 1,2")
    assert [tuple(r) for r in db.execute(sql)] == [(1,1),(1,2),(2,2),(2,3),(5,None)]
    assert "2!___" in plan(db, "select * from v where rowid=1 and rowid<3")
    assert not list(db.execute("select rowid from v where x match '[1]' and k=1 and rowid>1"))
    db.execute("create virtual table t using vec0(id text primary key,x float[1])")
    db.executemany("insert into t(id,x) values (?,'[1]')", [("z",), ("a",)])
    q = "select id from t where id > 'b'"
    assert "1>___" not in plan(db, q)
    assert db.execute(q).fetchone()[0] == "z"


@pytest.mark.parametrize("key", ["rowid", "id"])
@pytest.mark.parametrize("value,match", [
    (None, []), (5.5, []), (-0.5, []), ("abc", []), (b"5", []),
    (1e30, []), (-1e30, []), (float(2**63), []),
    (5, [5]), (5.0, [5]), ("5", [5]), (float(-(2**63)), [-(2**63)]),
    # Numeric text matches by value, as in an ordinary INTEGER PRIMARY KEY.
    ("5e1", [50]), ("5abc", []),
])
def test_point_lookup_rejects_values_no_id_can_equal(db, key, value, match):
    pk = "" if key == "rowid" else "id integer primary key,"
    db.execute(f"create virtual table v using vec0({pk} x float[1])")
    ids = [-(2**63), 0, 5, 30, 50, 2**63 - 1]
    db.executemany(f"insert into v({key},x) values (?,'[1]')", [(i,) for i in ids])

    def select(where, args):
        q = f"select {key} from v where {where} order by 1"
        return [r[0] for r in db.execute(q, args)]

    assert select(f"{key} = ?", [value]) == match
    # Range costs let SQLite split OR into a range scan and a point lookup.
    where = f"{key} between 20 and 40 or {key} = ?"
    assert "MULTI-INDEX OR" in plan(db, f"select {key} from v where {where}", [value])
    expected = sorted([30, *match])
    assert select(where, [value]) == expected
    db.execute(f"delete from v where {where}", [value])
    assert select("1", []) == [i for i in ids if i not in expected]
