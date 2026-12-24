import math
import random
import struct

import pytest


def _f32(values):
    return struct.pack(f"{len(values)}f", *values)


def test_knn_returns_the_k_nearest_in_order(db):
    # Distinct distances, so the order is fully determined; k below, at and
    # above the chunk size, with and without a filter that thins the chunks.
    rng = random.Random(5)
    db.execute(
        "create virtual table v using vec0(e float[3], g integer, chunk_size=16)"
    )
    rows = {}
    for i in range(1, 201):
        e = [rng.uniform(-1, 1) for _ in range(3)]
        rows[i] = (e, i % 3)
        db.execute("insert into v(rowid, e, g) values (?, ?, ?)", [i, _f32(e), i % 3])
    for _ in range(10):
        q = [rng.uniform(-1, 1) for _ in range(3)]
        for k in (1, 2, 7, 16, 17, 64, 200, 300):
            for g in (None, 1):
                kept = [i for i, (_, gi) in rows.items() if g is None or gi != g]
                got = [
                    r[0]
                    for r in db.execute(
                        "select rowid from v where e match ? and k = ?"
                        + ("" if g is None else " and g != ?"),
                        [_f32(q), k] + ([] if g is None else [g]),
                    )
                ]
                expected = sorted(
                    kept,
                    key=lambda i: db.execute(
                        "select vec_distance_l2(?, ?)", [_f32(q), _f32(rows[i][0])]
                    ).fetchone()[0],
                )[:k]
                assert got == expected


def test_knn_ties_keep_their_order(db):
    # Equal distances come back chunk by chunk, each chunk's rows from its last
    # slot to its first, whether or not k cuts the ties short.
    db.execute("create virtual table v using vec0(e float[2], chunk_size=8)")
    for i in range(1, 21):
        db.execute("insert into v(rowid, e) values (?, ?)", [i, _f32([1, 1])])
    q = _f32([1, 1])

    def knn(k):
        return [
            r[0]
            for r in db.execute("select rowid from v where e match ? and k = ?", [q, k])
        ]

    chunks = [range(8, 0, -1), range(16, 8, -1), range(20, 16, -1)]
    assert knn(20) == [rowid for chunk in chunks for rowid in chunk]
    assert knn(5) == [8, 7, 6, 5, 4]


def test_knn_ranks_a_nan_distance_last(db):
    # The cosine distance to a zero vector divides zero by zero, so it is NaN.
    db.execute(
        "create virtual table v using vec0("
        "e float[2] distance_metric=cosine, chunk_size=8)"
    )
    vectors = {1: [0, 0], 2: [1, 0], 3: [0.9, 0.1], 4: [0, 1]}
    for rowid, e in vectors.items():
        db.execute("insert into v(rowid, e) values (?, ?)", [rowid, _f32(e)])
    rows = db.execute("select rowid from v where e match ? and k = 4", [_f32([1, 0])])
    assert [r[0] for r in rows] == [2, 3, 4, 1]


def test_knn_ranks_a_nan_distance_last_across_chunks(db):
    # The zero vector's NaN distance is in the second chunk, whose numbers
    # are all nearer than the first chunk's, so the merge meets the NaN while
    # the first chunk's rows are still unmerged.
    db.execute(
        "create virtual table v using vec0("
        "e float[2] distance_metric=cosine, chunk_size=8)"
    )
    for i in range(1, 9):
        db.execute("insert into v(rowid, e) values (?, ?)", [i, _f32([1, 2 + i / 10])])
    for i in range(9, 16):
        db.execute("insert into v(rowid, e) values (?, ?)", [i, _f32([1, (i - 8) / 100])])
    db.execute("insert into v(rowid, e) values (16, ?)", [_f32([0, 0])])

    def knn(k):
        return [
            r[0]
            for r in db.execute(
                "select rowid from v where e match ? and k = ?", [_f32([1, 0]), k]
            )
        ]

    assert knn(16) == [*range(9, 16), *range(1, 9), 16]
    assert knn(9) == [*range(9, 16), 1, 2]


def test_partitioned_knn_keeps_finite_cosine_neighbors(db):
    # Upstream #391: a zero vector and a close finite neighbor share a chunk.
    db.execute(
        "create virtual table v using vec0(cat integer partition key, "
        "e float[4] distance_metric=cosine, chunk_size=8)"
    )
    values = [
        (1, 1, 1, 0), (2, 1, 0, 0), (3, None, .9, .1), (4, 2, .8, .2),
        (5, 2, .7, .3), (6, 1, .95, .05), (7, 1, 1, 0), (8, 1, 1, 0),
        (9, 1, 1, 0), (10, 1, 1, 0),
    ]
    db.executemany("insert into v(rowid, cat, e) values (?, ?, ?)",
                   [(i, cat, _f32([x, y, 0, 0])) for i, cat, x, y in values])
    sql = "select rowid, distance from v where e match ? and k=?"
    query = _f32([1, 0, 0, 0])
    nearest = db.execute(sql, (query, 6)).fetchall()
    assert {r[0] for r in nearest[:5]} == {1, 7, 8, 9, 10}
    assert nearest[5][0] == 6
    all_rows = db.execute(sql, (query, 10)).fetchall()
    assert [r[0] for r in all_rows[5:]] == [6, 3, 4, 5, 2]
    assert all_rows[-1][1] is None


@pytest.mark.parametrize("zero_id", [1, 5])
def test_batch_knn_ranks_undefined_cosine_last(db, zero_id):
    db.execute("create virtual table v using vec0(e float[2] distance_metric=cosine)")
    db.executemany("insert into v(rowid, e) values (?, ?)", [
        (zero_id, _f32([0, 0])), (2, _f32([1, 0])),
        (3, _f32([0, 1])), (4, _f32([-1, 0])),
    ])
    sql = "select rowid, distance from vec_knn_batch('v','e','[[1,0]]',?)"
    numeric = [(2, 0.0), (3, 1.0), (4, 2.0)]
    assert [tuple(r) for r in db.execute(sql, (3,))] == numeric
    assert [tuple(r) for r in db.execute(sql, (4,))] == numeric + [(zero_id, None)]


@pytest.mark.parametrize("width", [2, 32, 80])
def test_l2_extremes_keep_distance_and_order(db, width):
    # Small chunks exercise the partial-distance cutoff at width=80.
    db.execute(f"create virtual table v using vec0(e float[{width}], chunk_size=8)")
    magnitudes = [1e20, 4e19, 1.0, 2.0, 3.0, 4.0, 5.0, 6.0, 1e-25, 2e-25, 0.0]
    db.executemany("insert into v(rowid, e) values (?, ?)", [
        (rowid, _f32([x, *([0] * (width - 1))]))
        for rowid, x in enumerate(magnitudes, 1)
    ])
    query = _f32([0] * width)
    sql = "select rowid, distance from v where e match ? and k=?"
    expected = sorted(
        (math.dist([0.0], struct.unpack("f", _f32([x]))), i)
        for i, x in enumerate(magnitudes, 1)
    )
    for k in (3, len(magnitudes)):
        got = db.execute(sql, (query, k)).fetchall()
        assert [r[0] for r in got] == [i for _, i in expected[:k]]
        assert [r[1] for r in got] == pytest.approx([d for d, _ in expected[:k]], rel=1e-6, abs=0)
    assert [r[0] for r in db.execute(sql + " and distance <= 0", (query, 3))] == [11]


def test_l2_knn_distance_beyond_float32_range(db):
    db.execute("create virtual table v using vec0(e float[2])")
    db.executemany("insert into v(rowid, e) values (?, ?)", [
        (1, _f32([-3e38, 0])), (2, _f32([0, 0])), (3, _f32([3e38, 0])),
    ])
    rows = db.execute("select rowid, distance from v where e match ? and k=3",
                      (_f32([3e38, 0]),)).fetchall()
    assert [r[0] for r in rows] == [3, 2, 1]
    assert rows[0][1] == 0.0
    assert rows[1][1] == pytest.approx(3e38)
    assert rows[2][1] == math.inf
