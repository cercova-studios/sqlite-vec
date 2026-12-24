import sqlite3
from contextlib import closing

import pytest
from helpers import exec


def connect(path):
    db = sqlite3.connect(path, uri=True)
    db.row_factory = sqlite3.Row
    db.enable_load_extension(True)
    db.load_extension("dist/vec0")
    db.enable_load_extension(False)
    return closing(db)


@pytest.mark.skipif(
    sqlite3.sqlite_version_info[1] < 37,
    reason="pragma_table_list was added in SQLite 3.37",
)
def test_shadow(db, snapshot):
    db.execute(
        "create virtual table v using vec0(a float[1], partition text partition key, metadata text, +name text, chunk_size=8)"
    )
    assert exec(db, "select * from sqlite_master order by name") == snapshot()

    assert (
        exec(db, "select * from pragma_table_list where type = 'shadow' order by name") == snapshot()
    )

    db.execute("drop table v;")
    assert (
        exec(db, "select * from pragma_table_list where type = 'shadow' order by name") == snapshot()
    )


def test_info(db, snapshot):
    db.execute("create virtual table v using vec0(a float[1])")
    assert exec(db, "select key, typeof(value) from v_info order by 1") == snapshot()


@pytest.mark.skipif(
    sqlite3.sqlite_version_info < (3, 55),
    reason="multi-underscore shadow classification after reopen is verified on SQLite 3.55+",
)
def test_vector_chunk_shadow_names_are_bounded(tmp_path):
    path = tmp_path / "bounds.db"
    columns = ", ".join(f"e{i} float[2]" for i in range(16))
    ordinary = [
        "app_embeddings_vector_chunks0",
        "app_embeddings_vector_chunks16",
        "app_embeddings_vector_chunks01_extra",
        "other_vector_chunks00",
    ]
    with connect(path) as db:
        db.execute(f"create virtual table app_embeddings using vec0({columns})")
        for name in ordinary:
            db.execute(f"create table {name}(payload)")

    with connect(path) as db:
        types = dict(db.execute("select name, type from pragma_table_list where schema='main'"))
    assert types["app_embeddings"] == "virtual"
    assert [types[f"app_embeddings_vector_chunks{i:02d}"] for i in range(16)] == ["shadow"] * 16
    assert [types[name] for name in ordinary] == ["table"] * len(ordinary)


@pytest.mark.skipif(sqlite3.sqlite_version_info < (3, 44), reason="xIntegrity requires SQLite 3.44")
@pytest.mark.parametrize("pragma", ["integrity_check", "quick_check"])
def test_vec0_integrity_healthy(tmp_path, pragma):
    path = tmp_path / "integrity.db"
    with connect(path) as db:
        db.execute("CREATE VIRTUAL TABLE empty USING vec0(v float[1])")
        db.execute("CREATE VIRTUAL TABLE int_keys USING vec0(v float[1], chunk_size=8)")
        db.execute("INSERT INTO int_keys(rowid, v) VALUES (-1, '[0]'), (0, '[1]')")
        db.execute("""CREATE VIRTUAL TABLE items USING vec0(
            id text primary key, v float[2], other int8[2], category text partition key,
            score integer, title text, +payload text, chunk_size=8, zone_maps=1
        )""")
        db.executemany(
            "INSERT INTO items VALUES (?, '[1,2]', vec_int8('[1,2]'), ?, 1, ?, 'data')",
            [(f"item-{i}", str(i % 2), "long title " * 8) for i in range(20)],
        )
        db.execute("DELETE FROM items WHERE id = 'item-2'")
        db.execute("UPDATE items SET score = 4 WHERE id = 'item-3'")
        assert [row[0] for row in db.execute(f"PRAGMA {pragma}")] == ["ok"]
        db.commit()

    with connect(":memory:") as db:
        db.execute('ATTACH ? AS "saved db"', (str(path),))
        assert [row[0] for row in db.execute(f'PRAGMA "saved db".{pragma}')] == ["ok"]


@pytest.mark.skipif(sqlite3.sqlite_version_info < (3, 44), reason="xIntegrity requires SQLite 3.44")
@pytest.mark.parametrize(
    "mutation, diagnostic",
    [
        ("UPDATE {chunks} SET size = 16", "invalid chunk layout"),
        ("UPDATE {chunks} SET validity = x'0000'", "invalid chunk layout"),
        ("UPDATE {chunks} SET rowids = zeroblob(63)", "invalid chunk layout"),
        ("UPDATE {chunks} SET validity = x'00'", "row count does not match"),
        ("UPDATE {chunks} SET rowids = zeroblob(64)", "does not match its rowid mapping"),
        ("UPDATE {rowids} SET chunk_offset = 100", "does not match its rowid mapping"),
        ("DELETE FROM {rowids}", "does not match its rowid mapping"),
        ("INSERT INTO {rowids}(rowid) VALUES (99)", "row count does not match"),
        ("DELETE FROM {vectors}", "invalid payload in app items_vector_chunks00"),
        ("UPDATE {vectors} SET vectors = zeroblob(63)", "invalid payload in app items_vector_chunks00"),
        ("UPDATE {vectors} SET _rowid_ = 99", "invalid payload in app items_vector_chunks00"),
        ("INSERT INTO {vectors} VALUES (99, zeroblob(64))", "invalid payload in app items_vector_chunks00"),
        ("UPDATE {metadata} SET data = zeroblob(63)", "invalid payload in app items_metadatachunks00"),
    ],
)
def test_vec0_integrity_detects_corruption(tmp_path, mutation, diagnostic):
    path = tmp_path / "corrupt.db"
    with connect(path) as db:
        db.execute('CREATE VIRTUAL TABLE "app items" USING vec0(v float[2], score integer, chunk_size=8)')
        db.execute('INSERT INTO "app items"(rowid, v, score) VALUES (1, ?, 7)', ("[1,2]",))
        db.commit()
        db.execute(mutation.format(
            chunks='"app items_chunks"', rowids='"app items_rowids"',
            vectors='"app items_vector_chunks00"', metadata='"app items_metadatachunks00"',
        ))
        db.commit()

    before = path.read_bytes()
    with connect(":memory:") as db:
        db.execute('ATTACH ? AS "saved db"', (path.as_uri() + "?mode=ro",))
        for pragma in ("integrity_check", "quick_check"):
            rows = [row[0] for row in db.execute(f'PRAGMA "saved db".{pragma}')]
            assert len(rows) == 1
            assert rows[0].startswith("vec0 saved db.app items: ")
            assert diagnostic in rows[0]
    assert path.read_bytes() == before


def test_command_column_name_conflict(db):
    """Table name matching a column name should error (command column conflict)."""
    # This would conflict: hidden command column 'embeddings' vs vector column 'embeddings'
    with pytest.raises(sqlite3.OperationalError, match="conflicts with table name"):
        db.execute(
            "create virtual table embeddings using vec0(embeddings float[4])"
        )

    # Different names should work fine
    db.execute("create virtual table t using vec0(embeddings float[4])")


