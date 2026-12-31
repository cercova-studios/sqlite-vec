import sqlite3

import pytest

from helpers import exec, vec0_shadow_table_contents


def test_constructor_limit(db, snapshot):
    assert exec(
        db,
        """
        create virtual table v using vec0(
          p1 int partition key,
          p2 int partition key,
          p3 int partition key,
          p4 int partition key,
          p5 int partition key,
          v float[1]
        )
      """,
    ) == snapshot(name="max 4 partition keys")


def test_normal(db, snapshot):
    db.execute(
        "create virtual table v using vec0(p1 int partition key, a float[1], chunk_size=8)"
    )

    db.execute("insert into v(rowid, p1, a) values (1, 100, X'11223344')")
    assert vec0_shadow_table_contents(db, "v") == snapshot(name="1 row")
    db.execute("insert into v(rowid, p1, a) values (2, 100, X'44556677')")
    assert vec0_shadow_table_contents(db, "v") == snapshot(name="2 rows, same parition")
    db.execute("insert into v(rowid, p1, a) values (3, 200, X'8899aabb')")
    assert vec0_shadow_table_contents(db, "v") == snapshot(name="3 rows, 2 partitions")


def test_types(db, snapshot):
    db.execute(
        "create virtual table v using vec0(p1 int partition key, a float[1], chunk_size=8)"
    )

    # EVIDENCE-OF: V11454_28292
    assert exec(
        db, "insert into v(p1, a) values(?, ?)", ["not int", b"\x11\x22\x33\x44"]
    ) == snapshot(name="1. raises type error")

    assert vec0_shadow_table_contents(db, "v") == snapshot(name="2. empty DB")

    # but allow NULLs
    assert exec(
        db, "insert into v(p1, a) values(?, ?)", [None, b"\x11\x22\x33\x44"]
    ) == snapshot(name="3. allow nulls")

    assert vec0_shadow_table_contents(db, "v") == snapshot(
        name="4. show NULL partition key"
    )


@pytest.mark.parametrize("predicate", ["rowid = 1", "rowid <= 1", "rowid <= 2", "1"])
def test_vector_update_preserves_partitions(db, predicate):
    db.execute(
        "create virtual table v using vec0(tenant integer partition key, "
        "region text partition key, embedding float[1])"
    )
    db.executemany(
        "insert into v(rowid, tenant, region, embedding) values (?, ?, ?, ?)",
        [(1, 10, "west", "[1]"), (2, 20, None, "[2]"), (3, 10, "east", "[3]")],
    )

    def rows():
        return [tuple(row) for row in db.execute(
            "select rowid, tenant, region, vec_distance_l2(embedding, '[0]') "
            "from v order by rowid"
        )]

    original = rows()
    db.execute("savepoint edit")
    db.execute(f"update v set embedding = '[4]' where {predicate}")
    changed = {row[0] for row in db.execute(f"select rowid from v where {predicate}")}
    assert rows() == [
        (i, tenant, region, 4 if i in changed else distance)
        for i, tenant, region, distance in original
    ]
    assert db.execute(
        "select distance from v where embedding match '[4]' and tenant = 10 and k = 1"
    ).fetchone()[0] == 0
    db.execute("rollback to edit")
    db.execute("release edit")
    assert rows() == original
    with pytest.raises(sqlite3.OperationalError, match="UPDATE on partition key"):
        db.execute(f"update v set tenant = 30 where {predicate}")
    assert rows() == original


def test_updates(db, snapshot):
    db.execute(
        "create virtual table v using vec0(p text partition key, a float[1], chunk_size=8)"
    )

    db.execute(
        "insert into v(rowid, p, a) values (?, ?, ?)", [1, "a", b"\x11\x11\x11\x11"]
    )
    db.execute(
        "insert into v(rowid, p, a) values (?, ?, ?)", [2, "a", b"\x22\x22\x22\x22"]
    )
    db.execute(
        "insert into v(rowid, p, a) values (?, ?, ?)", [3, "a", b"\x33\x33\x33\x33"]
    )

    assert exec(db, "select * from v") == snapshot(name="1. Initial dataset")
    assert exec(db, "update v set p = ? where rowid = ?", ["new", 1]) == snapshot(
        name="2. update #1"
    )


@pytest.mark.skipif(sqlite3.sqlite_version_info < (3, 38), reason="requires sqlite3_vtab_in")
@pytest.mark.parametrize("kind, partitions", [("integer", (2, 3)), ("text", ("b'", "c\0d"))])
def test_knn_partition_in_uses_global_top_k(db, kind, partitions):
    db.execute(f"create virtual table v using vec0(cat {kind} partition key, emb float[1])")
    db.execute("create table reference(id integer primary key, cat, x)")
    rows = [
        (rowid, partitions[partition], rowid)
        for rowid, partition in [(1, 0), (2, 1), (4, 0), (5, 1), (7, 0), (8, 1)]
    ] + [(9, "other" if kind == "text" else 4, 0), (10, None, 0)]
    db.executemany("insert into reference values (?, ?, ?)", rows)
    db.executemany(
        "insert into v(rowid, cat, emb) values (?, ?, ?)",
        [(rowid, cat, f"[{x}]") for rowid, cat, x in rows],
    )
    args = (*reversed(partitions), partitions[0], None)
    expected = [tuple(row) for row in db.execute(
        "select id, cat, abs(x) from reference where cat in (?, ?, ?, ?) order by abs(x) limit 3",
        args,
    )]
    assert [tuple(row) for row in db.execute(
        "select rowid, cat, distance from v where emb match '[0]' and cat in (?, ?, ?, ?) and k=3",
        args,
    )] == expected
    assert [row[0] for row in db.execute(
        "select rowid from v where emb match '[0]' and k=3 and cat in "
        "(select cat from reference where id in (1, 2)) and cat in (?, ?)",
        (partitions[1], None),
    )] == [2, 5, 8]
    assert db.execute(
        "select rowid from v where emb match '[0]' and k=3 and cat in "
        "(select cat from reference where id < 0)"
    ).fetchall() == []


@pytest.mark.skipif(sqlite3.sqlite_version_info < (3, 41), reason="requires virtual-table LIMIT pushdown")
def test_knn_partition_in_limit_and_offset(db):
    db.execute("create virtual table v using vec0(cat integer partition key, emb float[1])")
    db.executemany(
        "insert into v(rowid, cat, emb) values (?, ?, ?)",
        [(1, 2, "[1]"), (2, 3, "[2]"), (3, 2, "[3]"), (4, 3, "[4]")],
    )
    assert [tuple(row) for row in db.execute(
        "select rowid, distance from v where emb match '[0]' and cat in (2, 3) "
        "order by distance limit 2 offset 1"
    )] == [(2, 2.0), (3, 3.0)]


@pytest.mark.skipif(sqlite3.sqlite_version_info < (3, 38), reason="requires sqlite3_vtab_in")
def test_knn_partition_in_rejects_nonbinary_collation(db):
    db.execute("create virtual table v using vec0(cat text partition key, emb float[1])")
    with pytest.raises(sqlite3.OperationalError, match="partition key IN requires BINARY"):
        db.execute(
            "select rowid from v where emb match '[0]' and k=2 and cat collate nocase in ('a', 'b')"
        ).fetchall()


class Row:
    def __init__(self):
        pass

    def __repr__(self) -> str:
        return repr()


