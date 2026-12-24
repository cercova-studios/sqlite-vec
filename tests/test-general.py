import sqlite3
from contextlib import closing

import pytest
from helpers import exec


def connect(path):
    db = sqlite3.connect(path)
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


def test_command_column_name_conflict(db):
    """Table name matching a column name should error (command column conflict)."""
    # This would conflict: hidden command column 'embeddings' vs vector column 'embeddings'
    with pytest.raises(sqlite3.OperationalError, match="conflicts with table name"):
        db.execute(
            "create virtual table embeddings using vec0(embeddings float[4])"
        )

    # Different names should work fine
    db.execute("create virtual table t using vec0(embeddings float[4])")


