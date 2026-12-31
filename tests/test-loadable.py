# ruff: noqa: E731

import os
import re
from typing import List
import sqlite3
import unittest
from random import random
import struct
import inspect
from pathlib import Path
import pytest
import json
import numpy as np
from math import isclose

EXT_PATH = "./dist/vec0"

SUPPORTS_SUBTYPE = sqlite3.sqlite_version_info[1] > 38
SUPPORTS_DROP_COLUMN = sqlite3.sqlite_version_info[1] >= 35
SUPPORTS_VTAB_IN = sqlite3.sqlite_version_info[1] >= 38
SUPPORTS_VTAB_LIMIT = sqlite3.sqlite_version_info[1] >= 41


def bitmap_full(n: int) -> bytearray:
    assert (n % 8) == 0
    return bytes([0xFF] * int(n / 8))


def bitmap_zerod(n: int) -> bytearray:
    assert (n % 8) == 0
    return bytes([0x00] * int(n / 8))


def f32_zerod(n: int) -> bytearray:
    return bytes([0x00, 0x00, 0x00, 0x00] * int(n))


CHAR_BIT = 8


def _f32(list):
    return struct.pack("%sf" % len(list), *list)


def _i64(list):
    return struct.pack("%sq" % len(list), *list)


def _int8(list):
    return struct.pack("%sb" % len(list), *list)


def bitmap(bitstring):
    return bytes([int(bitstring, 2)])


def connect(ext, path=":memory:", extra_entrypoint=None):
    db = sqlite3.connect(path)

    db.execute(
        "create temp table base_functions as select name from pragma_function_list"
    )
    db.execute("create temp table base_modules as select name from pragma_module_list")

    db.enable_load_extension(True)
    db.load_extension(ext)

    if extra_entrypoint:
        db.execute("select load_extension(?, ?)", [ext, extra_entrypoint])

    db.execute(
        "create temp table loaded_functions as select name from pragma_function_list where name not in (select name from base_functions) order by name"
    )
    db.execute(
        "create temp table loaded_modules as select name from pragma_module_list where name not in (select name from base_modules) order by name"
    )

    db.row_factory = sqlite3.Row
    return db


db = connect(EXT_PATH)


def explain_query_plan(sql, db=db):
    return db.execute("explain query plan " + sql).fetchone()["detail"]


def execute_all(cursor, sql, args=None):
    if args is None:
        args = []
    results = cursor.execute(sql, args).fetchall()
    return list(map(lambda x: dict(x), results))


def spread_args(args):
    return ",".join(["?"] * len(args))


FUNCTIONS = [
    "graph_cache_bytes",
    "graph_witness",
    "vec_add",
    "vec_bit",
    "vec_concat",
    "vec_debug",
    "vec_distance_cosine",
    "vec_distance_dot",
    "vec_distance_hamming",
    "vec_distance_jaccard",
    "vec_distance_l1",
    "vec_distance_l2",
    "vec_f32",
    "vec_int8",
    "vec_length",
    "vec_normalize",
    "vec_quantize_binary",
    "vec_quantize_int8",
    "vec_rrf",
    "vec_slice",
    "vec_sparse",
    "vec_sparse_distance_cosine",
    "vec_sparse_distance_dot",
    "vec_sparse_to_json",
    "vec_sub",
    "vec_to_json",
    "vec_type",
    "vec_version",
]

# Declare the intended build independently of the loaded function inventory.
EXPECT_REDUCE = os.environ.get("SQLITE_VEC_TEST_REDUCE") == "1"
if EXPECT_REDUCE:
    FUNCTIONS = sorted([*FUNCTIONS, "vec_reduce_pairs"])
EXPECT_STRICT = os.environ.get("SQLITE_VEC_TEST_STRICT") == "1"
if EXPECT_STRICT:
    FUNCTIONS = sorted([*FUNCTIONS, "vec_strict_knn"])
EXPECT_WIDE_COSINE = os.environ.get("SQLITE_VEC_TEST_WIDE_COSINE") == "1"
if EXPECT_WIDE_COSINE:
    FUNCTIONS = sorted([*FUNCTIONS, "vec_cosine_topk"])


def test_vec_cosine_topk():
    sql = "select vec_cosine_topk(7,vec_f32('[3]'),vec_f32('[1]'),1)"
    if EXPECT_WIDE_COSINE:
        assert json.loads(_one(sql)) == [[7, 1.0]]
    else:
        with pytest.raises(sqlite3.OperationalError, match="no such function"):
            _one(sql)


def test_vec_strict_knn():
    query = "select vec_strict_knn(7,vec_f32('[3]'),vec_f32('[1]'),1)"
    if not EXPECT_STRICT:
        with pytest.raises(sqlite3.OperationalError, match="no such function"):
            _one(query)
        return

    assert _one(query) == "[[7,4]]"
    assert _one(query + " where 0") == "[]"
    # The closer point beats a smaller ID even when float32 distances round
    # to the same value. Signed IDs break the remaining exact cutoff tie.
    assert _one(
        """with e(id,v) as (values (9,?),(1,?),(-2,?),(-5,?))
           select vec_strict_knn(id,v,?,2) from e where id != -5""",
        _f32([1000000, 0]), _f32([1000000, 1]), _f32([1000000, 0]),
        _f32([0, 0]), _f32([0, 0]),
    ) == "[[-2,1000000000000],[9,1000000000000]]"
    assert _one(
        "with e(id) as (values(9),(-2)) select vec_strict_knn(id,?,?,1) from e",
        _f32([0]), _f32([0]),
    ) == "[[-2,0]]"


@pytest.mark.skipif(not EXPECT_STRICT, reason="strict aggregate disabled")
def test_strict_argument_bounds_and_direct_only(db):
    call = "select vec_strict_knn(1,?,?,?)"
    high, low = _f32([2**20] * 256), _f32([-2**20] * 256)
    assert db.execute(call, (high, low, 64)).fetchone()[0] == f"[[1,{2**50}]]"
    zero = _f32([0])
    for args in [
        (high, zero, 1), (zero, zero, 0), (zero, zero, 65),
        (_f32([0.5]), zero, 1), (_f32([2**20 + 1]), zero, 1),
        (_f32([float("nan")]), zero, 1), (bytes(1028), bytes(1028), 1),
    ]:
        with pytest.raises(sqlite3.OperationalError, match="Invalid or inconsistent"):
            db.execute(call, args).fetchone()
    db.execute("create view indirect as select vec_strict_knn(1,zeroblob(4),zeroblob(4),1)")
    with pytest.raises(sqlite3.OperationalError, match="unsafe use"):
        db.execute("select * from indirect").fetchone()


@pytest.mark.skipif(not EXPECT_STRICT, reason="strict aggregate disabled")
@pytest.mark.parametrize("bad", ["vec_int8('[0,0,0,0]')", "vec_bit(x'00000000')"])
@pytest.mark.parametrize("position", ["row", "query", "later_query", "winner"])
def test_strict_rejects_incompatible_tags(bad, position):
    # All inputs have the bytes of float32 zero, even on the second step.
    good = "vec_f32('[0]')"
    row, query = {
        "row": (bad, good),
        "query": (good, bad),
        "later_query": (good, f"case id when 1 then {good} else {bad} end"),
        "winner": (f"case id when 1 then {bad} else {good} end", good),
    }[position]
    with pytest.raises(sqlite3.OperationalError, match="Invalid or inconsistent strict KNN arguments"):
        _one(f"with e(id) as (values(1),(2)) select vec_strict_knn(id,{row},{query},1) from e")


def test_vec_reduce_pairs():
    query = "select vec_reduce_pairs(7,0,3,12,1,1)"
    if EXPECT_REDUCE:
        assert _one(query) == "[[7,0,3,12]]"
    else:
        with pytest.raises(sqlite3.OperationalError, match="no such function"):
            _one(query)


def test_graph_witness():
    db = sqlite3.connect(":memory:")
    db.enable_load_extension(True)
    db.load_extension(EXT_PATH)
    db.execute("create table e(id integer primary key, src, dst)")
    db.execute("insert into e values (7,1,2)")
    assert json.loads(db.execute("select graph_witness('e','src','dst','id',1,2,100,4096)").fetchone()[0]) == [[1,None],[2,7]]


def test_vec_knn_batch():
    db = connect(EXT_PATH)
    # Small chunks put rows in full chunks and in a newest chunk that vec0 has
    # not yet written to its shadow table. The batch must see both.
    db.execute("create virtual table tb using vec0(emb float[4], chunk_size=8)")
    for rowid in range(1, 41):
        db.execute("insert into tb(rowid, emb) values (?, ?)",
                   (rowid, _f32([(rowid * 7 + d * 13) % 1009 / 1009 for d in range(4)])))
    queries = [[(q * 5 + d) % 9 / 9 for d in range(4)] for q in range(3)]
    packed = _f32([x for q in queries for x in q])

    rows = db.execute(
        "select query_idx, rowid, distance from vec_knn_batch('tb','emb',?,5)", [packed]
    ).fetchall()
    expected = [
        (q, rowid, distance)
        for q, query in enumerate(queries)
        for rowid, distance in db.execute(
            "select rowid, distance from tb where emb match ? and k = 5", [_f32(query)]
        )
    ]
    assert [r[:2] for r in rows] == [e[:2] for e in expected]
    assert all(isclose(r[2], e[2], abs_tol=1e-6) for r, e in zip(rows, expected))

    allowed = db.execute(
        "select query_idx, rowid from vec_knn_batch('tb','emb',?,2,'[10,20,30]')", [packed]
    ).fetchall()
    assert len(allowed) == 3 * 2 and {r[1] for r in allowed} <= {10, 20, 30}

    with pytest.raises(sqlite3.OperationalError):
        db.execute("select * from vec_knn_batch('tb','emb',?,1)", [_f32([0.0] * 4 * 65)]).fetchall()


MODULES = [
    "graph_bfs",
    "graph_shortest_path",
    "vec0",
    "vec_each",
    "vec_file_each",
    "vec_knn_batch",
    "vec_sparse_each",
]


def test_limits():
    db = connect(EXT_PATH)
    with _raises(
        "vec0 constructor error: Dimension on vector column too large, provided 8193, maximum 8192"
    ):
        db.execute("create virtual table v using vec0(a float[8193])")
    with _raises("vec0 constructor error: chunk_size too large"):
        db.execute("create virtual table v using vec0(a float[4], chunk_size=8200)")
    db.execute("create virtual table v using vec0(a float[1])")

    with _raises("k value in knn query too large, provided 8193 and the limit is 4096"):
        db.execute("select * from v where a match '[0.1]' and k = 8193")


def test_funcs():
    funcs = list(
        map(
            lambda a: a[0],
            db.execute("select name from loaded_functions").fetchall(),
        )
    )
    assert funcs == FUNCTIONS


def test_modules():
    modules = list(
        map(lambda a: a[0], db.execute("select name from loaded_modules").fetchall())
    )
    assert modules == MODULES


def test_vec_version():
    vec_version = lambda *args: db.execute("select vec_version()", args).fetchone()[0]
    assert vec_version()[0] == "v"


def test_vec_debug():
    vec_debug = lambda *args: db.execute("select vec_debug()", args).fetchone()[0]
    d = vec_debug().split("\n")
    assert len(d) == 4


def test_vec_bit():
    vec_bit = lambda *args: db.execute("select vec_bit(?)", args).fetchone()[0]
    assert vec_bit(b"\xff") == b"\xff"

    if SUPPORTS_SUBTYPE:
        assert db.execute("select subtype(vec_bit(X'FF'))").fetchone()[0] == 224

    with pytest.raises(
        sqlite3.OperationalError, match="zero-length vectors are not supported."
    ):
        db.execute("select vec_bit(X'')").fetchone()

    for x in [None, "text", 1, 1.999]:
        with pytest.raises(
            sqlite3.OperationalError, match="Unknown type for bitvector."
        ):
            db.execute("select vec_bit(?)", [x]).fetchone()


def test_vec_f32():
    vec_f32 = lambda *args: db.execute("select vec_f32(?)", args).fetchone()[0]
    assert vec_f32(b"\x00\x00\x00\x00") == b"\x00\x00\x00\x00"
    assert vec_f32("[0.0000]") == b"\x00\x00\x00\x00"
    # fmt: off
    tests = [
      [0],
      [0, 0, 0, 0],
      [1, -1, 10, -10],
      [-0, 0, .0001, -.0001],
    ]
    # fmt: on
    for test in tests:
        assert vec_f32(json.dumps(test)) == _f32(test)

    if SUPPORTS_SUBTYPE:
        assert db.execute("select subtype(vec_f32(X'00000000'))").fetchone()[0] == 223

    with pytest.raises(
        sqlite3.OperationalError, match="zero-length vectors are not supported."
    ):
        vec_f32(b"")

    for invalid in [None, 1, 1.2]:
        with pytest.raises(
            sqlite3.OperationalError,
            match=re.escape(
                "Input must have type BLOB (compact format) or TEXT (JSON)",
            ),
        ):
            vec_f32(invalid)

    with pytest.raises(
        sqlite3.OperationalError,
        match="invalid float32 vector BLOB length. Must be divisible by 4, found 5",
    ):
        vec_f32(b"aaaaa")

    with pytest.raises(
        sqlite3.OperationalError,
        match=re.escape("JSON array parsing error: Input does not start with '['"),
    ):
        vec_f32("1]")
    # TODO mas tests

    # TODO different error message
    with _raises("zero-length vectors are not supported."):
        vec_f32("[")

    with _raises("zero-length vectors are not supported."):
        vec_f32("[]")
    # with _raises("zero-length vectors are not supported."):
    #    vec_f32("[1.2")

    # vec_f32("[]")


def test_vec_int8():
    vec_int8 = lambda *args: db.execute("select vec_int8(?)", args).fetchone()[0]
    assert vec_int8(b"\x00") == _int8([0])
    assert vec_int8(b"\x00\x0f") == _int8([0, 15])
    assert vec_int8("[0]") == _int8([0])
    assert vec_int8("[1, 2, 3]") == _int8([1, 2, 3])

    if SUPPORTS_SUBTYPE:
        assert db.execute("select subtype(vec_int8(?))", [b"\x00"]).fetchone()[0] == 225


def npy_cosine(a, b):
    return 1 - (np.dot(a, b) / (np.linalg.norm(a) * np.linalg.norm(b)))


def npy_l2(a, b):
    return np.linalg.norm(a - b)


def test_vec_distance_cosine_int8_overflow():
    vec_distance_cosine = lambda a, b: db.execute(
        "select vec_distance_cosine(vec_int8(?), vec_int8(?))", [a, b]
    ).fetchone()[0]

    def check(a, b):
        a = np.array(a, dtype=np.int8)
        b = np.array(b, dtype=np.int8)
        # the reference in float64: numpy sums int8 products in int8
        y = npy_cosine(a.astype(np.float64), b.astype(np.float64))
        assert isclose(vec_distance_cosine(a, b), y, abs_tol=1e-6)

    # check overflow of 32-bit sums. Squares of 128 (2^14) and 64 (2^12) keep
    # every partial sum exact in f32, so the scalar build matches too.
    # 131,072 squares of 128 sum to 2^31, past INT32_MAX:
    check([-128] * 131072, [-128] * 131072)
    # 2^32 in total, which wraps a 32-bit sum to 0:
    check([64] * 1048576, [-64] * 1048576)
    # 32-bit partial sums of every 8th square reach 2^31, so widening only the
    # final sum to 64 bits is not enough:
    check([-128] * 1048576, [-128] * 1048576)


def test_vec_distance_cosine():
    vec_distance_cosine = lambda *args, a="?", b="?": db.execute(
        f"select vec_distance_cosine({a}, {b})", args
    ).fetchone()[0]

    def check(a, b, dtype=np.float32):
        if dtype == np.float32:
            transform = "?"
        elif dtype == np.int8:
            transform = "vec_int8(?)"
        a = np.array(a, dtype=dtype)
        b = np.array(b, dtype=dtype)

        x = vec_distance_cosine(a, b, a=transform, b=transform)
        # the reference in float64: numpy sums int8 products in int8
        y = npy_cosine(a.astype(np.float64), b.astype(np.float64))
        assert isclose(x, y, abs_tol=1e-6)

    check([1.2, 0.1], [0.4, -0.4])
    check([-1.2, -0.1], [-0.4, 0.4])
    check([1, 2, 3], [-9, -8, -7], dtype=np.int8)
    assert vec_distance_cosine("[1.1, 1.0]", "[1.2, 1.2]") == 0.0011318627512082458

    # lengths past the SIMD kernels' thresholds, with and without a remainder
    # past their 16-element blocks
    rng = np.random.default_rng(324)
    for n in [17, 31, 32, 40, 127, 768]:
        check(rng.uniform(-1, 1, n), rng.uniform(-1, 1, n))
        check(rng.integers(-128, 128, n), rng.integers(-128, 128, n), dtype=np.int8)


def test_vec_distance_cosine_extreme_magnitudes():
    # squaring very small or very large f32 elements used to underflow or
    # overflow the f32 magnitude accumulators, returning +-Inf, NaN or a wrong
    # distance for nonzero finite vectors
    # https://github.com/asg017/sqlite-vec/issues/324
    vec_distance_cosine = lambda a, b: db.execute(
        "select vec_distance_cosine(?, ?)", [_f32(a), _f32(b)]
    ).fetchone()[0]

    # the same 2-element vectors padded to 40 elements, past the SIMD kernels'
    # threshold, with a remainder past their 16-element blocks
    for pad in [0, 38]:
        z = [0] * pad
        for scale in [1e-45, 1e-30, 1e-25, 1e-20, 1.0, 1e20, 3e38]:
            # cosine distance is invariant under positive scaling
            assert vec_distance_cosine([1, 0] + z, [scale, 0] + z) == 0.0
            assert vec_distance_cosine([scale, 0] + z, [1, 0] + z) == 0.0
            assert vec_distance_cosine([scale, 0] + z, [scale, 0] + z) == 0.0
            assert vec_distance_cosine([1, 0] + z, [-scale, 0] + z) == 2.0
            assert vec_distance_cosine([1, 0] + z, [0, scale] + z) == 1.0
            assert isclose(
                vec_distance_cosine([1, 0] + z, [scale, scale] + z),
                1 - 1 / np.sqrt(2),
                abs_tol=1e-6,
            )


def test_vec_distance_hamming():
    vec_distance_hamming = lambda *args: db.execute(
        "select vec_distance_hamming(vec_bit(?), vec_bit(?))", args
    ).fetchone()[0]
    assert vec_distance_hamming(b"\xff", b"\x00") == 8
    assert vec_distance_hamming(b"\xff", b"\x01") == 7
    assert vec_distance_hamming(b"\xab", b"\xab") == 0

    with pytest.raises(
        sqlite3.OperationalError,
        match="Cannot calculate hamming distance between two float32 vectors.",
    ):
        db.execute("select vec_distance_hamming(vec_f32('[1.0]'), vec_f32('[1.0]'))")

    with pytest.raises(
        sqlite3.OperationalError,
        match="Cannot calculate hamming distance between two int8 vectors.",
    ):
        db.execute("select vec_distance_hamming(vec_int8(X'FF'), vec_int8(X'FF'))")


def test_vec_distance_l1():
    vec_distance_l1 = lambda *args, a="?", b="?": db.execute(
        f"select vec_distance_l1({a}, {b})", args
    ).fetchone()[0]

    def check(a, b, dtype=np.float32):
        if dtype == np.float32:
            transform = "?"
        elif dtype == np.int8:
            transform = "vec_int8(?)"

        a_sql_t = np.array(a, dtype=dtype)
        b_sql_t = np.array(b, dtype=dtype)

        x = vec_distance_l1(a_sql_t, b_sql_t, a=transform, b=transform)
        # dont use dtype here bc overflow
        y = np.sum(np.abs(np.array(a) - np.array(b)))
        assert isclose(x, y, abs_tol=1e-6)

    check([1, 2, 3], [-9, -8, -7], dtype=np.int8)
    # check overflow
    check([127] * 20, [-128] * 20, dtype=np.int8)
    check([-128, 127], [127, -128], dtype=np.int8)
    # Exercise NEON's 16- and 64-element loops, including scalar leftovers.
    for n in (15, 16, 17, 63, 64, 65, 80, 81):
        check([127] * n, [-128] * n, dtype=np.int8)
        check([-128] * n, [127] * n, dtype=np.int8)
    check(
        [1, 2, 3, 4, 5, 6, 7, 8, 1, 1, 2, 3, 4, 5, 6, 7, 8, 1],
        [1, 20, 38, 23, 29, 4, 10, 9, 3, 1, 20, 38, 23, 29, 4, 10, 9, 3],
        dtype=np.int8,
    )
    check([0] * 20, [0] * 20, dtype=np.int8)
    check(
        [5, 15, -20, 5, 15, -20, 5, 15, -20, 5, 15, -20, 5, 15, -20, 5, 15, -20],
        [5, 15, -20, 5, 15, -20, 5, 15, -20, 5, 15, -20, 5, 15, -20, 5, 15, -20],
        dtype=np.int8,
    )
    check([100] * 20, [-100] * 20, dtype=np.int8)
    check([127] * 1000000, [-128] * 1000000, dtype=np.int8)

    check(
        [1.2, 0.1, 0.5, 0.9, 1.4, 4.5],
        [0.4, -0.4, 0.1, 0.1, 0.5, 0.9],
        dtype=np.float32,
    )
    check([1.0, 2.0, 3.0], [-1.0, -2.0, -3.0], dtype=np.float32)
    check(
        [1e10, 2e10, np.finfo(np.float32).max],
        [-1e10, -2e10, np.finfo(np.float32).min],
        dtype=np.float32,
    )
    # overflow in leftover elements
    check(
        [1e10, 2e10, 1e10, 2e10, np.finfo(np.float32).max],
        [-1e10, -2e10, -1e10, -2e10, np.finfo(np.float32).min],
        dtype=np.float32,
    )
    # overflow in neon elements
    check(
        [np.finfo(np.float32).max, 1e10, 2e10, 1e10, 2e10],
        [np.finfo(np.float32).min, -1e10, -2e10, -1e10, -2e10],
        dtype=np.float32,
    )


def test_vec_reject_nan_inf():
    """NaN and Inf in float32 vectors should be rejected."""
    import struct, math

    # NaN via blob
    nan_blob = struct.pack("4f", 1.0, float("nan"), 3.0, 4.0)
    with pytest.raises(sqlite3.OperationalError, match="NaN"):
        db.execute("SELECT vec_length(?)", [nan_blob])

    # Inf via blob
    inf_blob = struct.pack("4f", 1.0, float("inf"), 3.0, 4.0)
    with pytest.raises(sqlite3.OperationalError, match="Inf"):
        db.execute("SELECT vec_length(?)", [inf_blob])

    # -Inf via blob
    ninf_blob = struct.pack("4f", 1.0, float("-inf"), 3.0, 4.0)
    with pytest.raises(sqlite3.OperationalError, match="Inf"):
        db.execute("SELECT vec_length(?)", [ninf_blob])

    # NaN via JSON
    # Note: JSON doesn't have NaN literal, but strtod may parse "NaN"
    # This tests the blob path which is the primary input method

    # Valid vectors still work
    ok_blob = struct.pack("4f", 1.0, 2.0, 3.0, 4.0)
    assert db.execute("SELECT vec_length(?)", [ok_blob]).fetchone()[0] == 4


def test_vec_distance_l2():
    vec_distance_l2 = lambda *args, a="?", b="?": db.execute(
        f"select vec_distance_l2({a}, {b})", args
    ).fetchone()[0]

    def check(a, b, dtype=np.float32):
        if dtype == np.float32:
            transform = "?"
        elif dtype == np.int8:
            transform = "vec_int8(?)"

        a_sql_t = np.array(a, dtype=dtype)
        b_sql_t = np.array(b, dtype=dtype)

        x = vec_distance_l2(a_sql_t, b_sql_t, a=transform, b=transform)
        y = npy_l2(np.array(a), np.array(b))
        assert isclose(x, y, rel_tol=1e-5, abs_tol=1e-6)

    check([1.2, 0.1], [0.4, -0.4])
    check([-1.2, -0.1], [-0.4, 0.4])
    check([1, 2, 3], [-9, -8, -7], dtype=np.int8)
    # Extreme int8 values: diff=255, squared=65025 which overflows i16
    # This tests the NEON widening multiply fix (slight float rounding expected)
    check([-128] * 8, [127] * 8, dtype=np.int8)
    check([-128] * 16, [127] * 16, dtype=np.int8)
    check([-128, 127, -128, 127, -128, 127, -128, 127],
          [127, -128, 127, -128, 127, -128, 127, -128], dtype=np.int8)


@pytest.mark.parametrize("width", [2, 32])
@pytest.mark.parametrize("a, b", [(1e-25, 0), (1e20, 0), (3e38, -3e38)])
def test_vec_distance_l2_extreme_magnitudes(width, a, b):
    left = _f32([a] + [0] * (width - 1))
    right = _f32([b] + [0] * (width - 1))
    expected = abs(struct.unpack_from("f", left)[0] - struct.unpack_from("f", right)[0])
    actual = db.execute("select vec_distance_l2(?, ?)", (left, right)).fetchone()[0]
    assert isclose(actual, expected, rel_tol=1e-6, abs_tol=0)


def test_vec_length():
    def test_f32():
        vec_length = lambda *args: db.execute("select vec_length(?)", args).fetchone()[
            0
        ]
        assert vec_length(b"\xAA\xBB\xCC\xDD") == 1
        assert vec_length(b"\xAA\xBB\xCC\xDD\x01\x02\x03\x04") == 2
        assert vec_length(f32_zerod(1024)) == 1024

        with pytest.raises(
            sqlite3.OperationalError, match="zero-length vectors are not supported."
        ):
            assert vec_length(b"") == 0
        with pytest.raises(
            sqlite3.OperationalError, match="zero-length vectors are not supported."
        ):
            vec_length("[]")

    def test_int8():
        vec_length_int8 = lambda *args: db.execute(
            "select vec_length(vec_int8(?))", args
        ).fetchone()[0]
        assert vec_length_int8(b"\xAA") == 1
        assert vec_length_int8(b"\xAA\xBB\xCC\xDD") == 4
        assert vec_length_int8(b"\xAA\xBB\xCC\xDD\x01\x02\x03\x04") == 8

        with pytest.raises(
            sqlite3.OperationalError, match="zero-length vectors are not supported."
        ):
            assert vec_length_int8(b"") == 0

    def test_bit():
        vec_length_bit = lambda *args: db.execute(
            "select vec_length(vec_bit(?))", args
        ).fetchone()[0]
        assert vec_length_bit(b"\xAA") == 8
        assert vec_length_bit(b"\xAA\xBB\xCC\xDD") == 8 * 4
        assert vec_length_bit(b"\xAA\xBB\xCC\xDD\x01\x02\x03\x04") == 8 * 8

        with pytest.raises(
            sqlite3.OperationalError, match="zero-length vectors are not supported."
        ):
            assert vec_length_bit(b"") == 0

    test_f32()
    test_int8()
    test_bit()


def test_vec_normalize():
    vec_normalize = lambda *args: db.execute(
        "select vec_normalize(?)", args
    ).fetchone()[0]
    assert list(struct.unpack_from("4f", vec_normalize(_f32([1, 2, -1, -2])))) == [
        0.3162277638912201,
        0.6324555277824402,
        -0.3162277638912201,
        -0.6324555277824402,
    ]

    # small and large nonzero vectors are normalized rather than treated as
    # zero-magnitude or returned as a zero vector, the squared magnitude used
    # to underflow/overflow f32
    # https://github.com/asg017/sqlite-vec/issues/324
    for scale in [1e-45, 1e-30, 1e-25, 1e-22, 1e-20, 1e20, 3e38]:
        assert vec_normalize(_f32([scale, 0])) == _f32([1, 0])
        assert vec_normalize(_f32([0, -scale])) == _f32([0, -1])
        assert np.allclose(
            np.frombuffer(vec_normalize(_f32([scale, scale])), dtype=np.float32),
            [1 / np.sqrt(2)] * 2,
        )


def test_vec_slice():
    vec_slice = lambda *args, f="?": db.execute(
        f"select vec_slice({f}, ?, ?)", args
    ).fetchone()[0]
    assert vec_slice(_f32([1.1, 2.2, 3.3]), 0, 3) == _f32([1.1, 2.2, 3.3])
    assert vec_slice(_f32([1.1, 2.2, 3.3]), 0, 2) == _f32([1.1, 2.2])
    assert vec_slice(_f32([1.1, 2.2, 3.3]), 0, 1) == _f32([1.1])
    assert vec_slice(_int8([1, 2, 3]), 0, 3, f="vec_int8(?)") == _int8([1, 2, 3])
    assert vec_slice(_int8([1, 2, 3]), 0, 2, f="vec_int8(?)") == _int8([1, 2])
    assert vec_slice(_int8([1, 2, 3]), 0, 1, f="vec_int8(?)") == _int8([1])
    assert vec_slice(b"\xAA\xBB\xCC\xDD", 0, 8, f="vec_bit(?)") == b"\xAA"
    assert vec_slice(b"\xAA\xBB\xCC\xDD", 8, 16, f="vec_bit(?)") == b"\xBB"
    assert vec_slice(b"\xAA\xBB\xCC\xDD", 8, 24, f="vec_bit(?)") == b"\xBB\xCC"
    assert vec_slice(b"\xAA\xBB\xCC\xDD", 0, 32, f="vec_bit(?)") == b"\xAA\xBB\xCC\xDD"

    with pytest.raises(
        sqlite3.OperationalError, match="start index must be divisible by 8."
    ):
        vec_slice(b"\xAA\xBB\xCC\xDD", 2, 32, f="vec_bit(?)")

    with pytest.raises(
        sqlite3.OperationalError, match="end index must be divisible by 8."
    ):
        vec_slice(b"\xAA\xBB\xCC\xDD", 0, 31, f="vec_bit(?)")

    with pytest.raises(
        sqlite3.OperationalError, match="slice 'start' index must be a postive number."
    ):
        vec_slice(b"\xab\xab\xab\xab", -1, 1)

    with pytest.raises(
        sqlite3.OperationalError, match="slice 'end' index must be a postive number."
    ):
        vec_slice(b"\xab\xab\xab\xab", 0, -3)
    with pytest.raises(
        sqlite3.OperationalError,
        match="slice 'start' index is greater than the number of dimensions",
    ):
        vec_slice(b"\xab\xab\xab\xab", 2, 3)
    with pytest.raises(
        sqlite3.OperationalError,
        match="slice 'end' index is greater than the number of dimensions",
    ):
        vec_slice(b"\xab\xab\xab\xab", 0, 2)
    with pytest.raises(
        sqlite3.OperationalError,
        match="slice 'start' index is greater than 'end' index",
    ):
        vec_slice(b"\xab\xab\xab\xab", 1, 0)

    with _raises(
        "slice 'start' index is equal to the 'end' index, vectors must have non-zero length"
    ):
        vec_slice(b"\xab\xab\xab\xab", 0, 0)


def test_vec_type():
    vec_type = lambda *args, a="?": db.execute(
        f"select vec_type({a})", args
    ).fetchone()[0]
    assert vec_type("[1]") == "float32"
    assert vec_type(b"\xaa\xbb\xcc\xdd") == "float32"
    assert vec_type("[1]", a="vec_f32(?)") == "float32"
    assert vec_type("[1]", a="vec_int8(?)") == "int8"
    assert vec_type(b"\xaa", a="vec_bit(?)") == "bit"

    with _raises("invalid float32 vector"):
        vec_type(b"\xaa")
    with _raises("found NULL"):
        vec_type(None)


def test_vec_add():
    vec_add = lambda *args, a="?", b="?": db.execute(
        f"select vec_add({a}, {b})", args
    ).fetchone()[0]
    assert vec_add("[1]", "[2]") == _f32([3])
    assert vec_add("[.1]", "[.2]") == _f32([0.3])
    assert vec_add(_int8([1]), _int8([2]), a="vec_int8(?)", b="vec_int8(?)") == _int8(
        [3]
    )

    with pytest.raises(
        sqlite3.OperationalError,
        match="Cannot add two bitvectors together.",
    ):
        vec_add(b"0xff", b"0xff", a="vec_bit(?)", b="vec_bit(?)")

    with pytest.raises(
        sqlite3.OperationalError,
        match="Vector type mistmatch. First vector has type float32, while the second has type int8.",
    ):
        vec_add(_f32([1]), _int8([2]), b="vec_int8(?)")
    with pytest.raises(
        sqlite3.OperationalError,
        match="Vector type mistmatch. First vector has type int8, while the second has type float32.",
    ):
        vec_add(_int8([2]), _f32([1]), a="vec_int8(?)")


def test_vec_sub():
    vec_sub = lambda *args, a="?", b="?": db.execute(
        f"select vec_sub({a}, {b})", args
    ).fetchone()[0]
    assert vec_sub("[1]", "[2]") == _f32([-1])
    assert vec_sub("[.1]", "[.2]") == _f32([-0.1])
    assert vec_sub(_int8([11]), _int8([2]), a="vec_int8(?)", b="vec_int8(?)") == _int8(
        [9]
    )

    with pytest.raises(
        sqlite3.OperationalError,
        match="Cannot subtract two bitvectors together.",
    ):
        vec_sub(b"0xff", b"0xff", a="vec_bit(?)", b="vec_bit(?)")

    with pytest.raises(
        sqlite3.OperationalError,
        match="Vector type mistmatch. First vector has type float32, while the second has type int8.",
    ):
        vec_sub(_f32([1]), _int8([2]), b="vec_int8(?)")
    with pytest.raises(
        sqlite3.OperationalError,
        match="Vector type mistmatch. First vector has type int8, while the second has type float32.",
    ):
        vec_sub(_int8([2]), _f32([1]), a="vec_int8(?)")


def test_vec_to_json():
    vec_to_json = lambda *args, input="?": db.execute(
        f"select vec_to_json({input})", args
    ).fetchone()[0]
    assert vec_to_json("[1, 2, 3]") == "[1.000000,2.000000,3.000000]"
    assert vec_to_json(b"\x00\x00\x00\x00\x00\x00\x80\xbf") == "[0.000000,-1.000000]"
    assert vec_to_json(b"\x04", input="vec_int8(?)") == "[4]"
    assert vec_to_json(b"\x04\xff", input="vec_int8(?)") == "[4,-1]"
    assert vec_to_json(b"\xff", input="vec_bit(?)") == "[1,1,1,1,1,1,1,1]"
    assert vec_to_json(b"\x0f", input="vec_bit(?)") == "[1,1,1,1,0,0,0,0]"


@pytest.mark.skip(reason="TODO")
def test_vec_quantize_int8():
    vec_quantize_int8 = lambda *args: db.execute(
        "select vec_quantize_int8()", args
    ).fetchone()[0]
    assert vec_quantize_int8() == 111


def test_vec_quantize_binary():
    vec_quantize_binary = lambda *args, input="?": db.execute(
        f"select vec_quantize_binary({input})", args
    ).fetchone()[0]
    assert vec_quantize_binary("[-1, -1, -1, -1, 1, 1, 1, 1]") == b"\xf0"


@pytest.mark.skip(reason="TODO")
def test_vec0():
    pass


def test_vec0_inserts():
    db = connect(EXT_PATH)
    db.execute(
        """
          create virtual table t using vec0(
            aaa float[128],
            bbb int8[128],
            ccc bit[128]
          );
        """
    )

    db.execute(
        "insert into t values (?, ?, vec_int8(?), vec_bit(?))",
        [
            1,
            np.full((128,), 0.0001, dtype="float32"),
            np.full((128,), 4, dtype="int8"),
            bitmap_full(128),
        ],
    )

    assert execute_all(db, "select * from t") == [
        {
            "rowid": 1,
            "aaa": _f32([0.0001] * 128),
            "bbb": _int8([4] * 128),
            "ccc": bitmap_full(128),
        }
    ]
    # db.execute(
    #    "update t set aaa = ? where rowid = ?",
    #    [np.full((128,), 0.00011, dtype="float32"), 1],
    # )
    # assert execute_all(db, "select * from t") == [
    #    {
    #        "rowid": 1,
    #        "aaa": _f32([0.00011] * 128),
    #        "bbb": _int8([4] * 128),
    #        "ccc": bitmap_full(128),
    #    }
    # ]

    db.execute("create virtual table t1 using vec0(aaa float[4], chunk_size=8)")
    db.execute(
        "create virtual table txt_pk using vec0( txt_id text primary key, aaa float[4])"
    )

    # EVIDENCE-OF: V06519_23358 vec0 INSERT validates vector
    with _raises(
        'Inserted vector for the "aaa" column is invalid: Input must have type BLOB (compact format) or TEXT (JSON)'
    ):
        db.execute("insert into t1 values (1, ?)", [None])

    # EVIDENCE-OF: V08221_25059 vec0 INSERT validates vector type
    with _raises(
        'Inserted vector for the "aaa" column is expected to be of type float32, but a bit vector was provided.'
    ):
        db.execute("insert into t1 values (1, vec_bit(?))", [b"\xff\xff\xff\xff"])

    # EVIDENCE-OF: V01145_17984 vec0 INSERT validates vector dimension match
    with _raises(
        'Dimension mismatch for inserted vector for the "aaa" column. Expected 4 dimensions but received 3.'
    ):
        db.execute("insert into t1 values (1, ?)", ["[1,2,3]"])

    # EVIDENCE-OF: V24228_08298 vec0 INSERT ensure no value provided for "distance" hidden column.
    with _raises('A value was provided for the hidden "distance" column.'):
        db.execute("insert into t1(rowid, aaa, distance) values (1, '[1,2,3,4]', 1)")

    # EVIDENCE-OF: V11875_28713 vec0 INSERT ensure no value provided for "distance" hidden column.
    with _raises('A value was provided for the hidden "k" column.'):
        db.execute("insert into t1(rowid, aaa, k) values (1, '[1,2,3,4]', 1)")

    # EVIDENCE-OF: V17090_01160 vec0 INSERT duplicated int primary key raises uniqueness error
    db.execute("insert into t1 values (1, '[1,1,1,1]')")
    with _raises("UNIQUE constraint failed on t1 primary key"):
        db.execute("insert into t1 values (1, '[2,2,2,2]')")

    # similate error on rowids shadow table
    db.commit()
    db.set_authorizer(authorizer_deny_on(sqlite3.SQLITE_INSERT, "t1_rowids"))
    # EVIDENCE-OF: V04679_21517 vec0 INSERT failed on _rowid shadow insert raises error
    with _raises(
        "Internal sqlite-vec error: could not initialize 'insert rowids' statement",
        sqlite3.DatabaseError,
    ):
        db.execute("insert into t1 values (2, '[2,2,2,2]')")
    db.set_authorizer(None)
    db.rollback()
    db.execute("insert into t1 values (2, '[2,2,2,2]')")

    # test inserts where no rowid is provided
    db.execute("insert into t1(aaa) values ('[3,3,3,3]')")

    # EVIDENCE-OF: V30855_14925 vec0 INSERT non-integer/text primary key value rauses error
    with _raises("Only integers are allows for primary key values on t1"):
        db.execute("insert into t1 values (1.2, '[4,4,4,4]')")

    # similate error on rowids shadow table, when rowid is not provided
    # EVIDENCE-OF: V15177_32015 vec0 INSERT error on _rowids shadow insert raises error
    db.set_authorizer(authorizer_deny_on(sqlite3.SQLITE_INSERT, "t1_rowids"))
    with _raises("Error inserting id into rowids shadow table: not authorized"):
        db.execute("insert into t1(aaa) values ('[2,2,2,2]')")
    db.set_authorizer(None)

    # EVIDENCE-OF: V31559_15629 vec0 INSERT error on _chunks shadow insert raises error
    db.set_authorizer(authorizer_deny_on(sqlite3.SQLITE_READ, "t1_chunks", "chunk_id"))
    with _raises("Internal sqlite-vec error: Could not find latest chunk"):
        db.execute("insert into t1 values (999, '[2,2,2,2]')")
    db.set_authorizer(None)

    # EVIDENCE-OF: V22053_06123 vec0 INSERT error on reading validity blob
    if SUPPORTS_DROP_COLUMN:
        db.commit()
        db.execute("begin")
        db.execute("ALTER TABLE t1_chunks DROP COLUMN validity")
        with _raises(
            "Internal sqlite-vec error: could not open validity blob on main.t1_chunks.1"
        ):
            db.execute("insert into t1 values (9999, '[2,2,2,2]')")
        db.rollback()

    # EVIDENCE-OF: V29362_13432 vec0 INSERT validity blob size mismatch with chunk_size
    db.commit()
    db.execute("begin")
    db.execute("UPDATE t1_chunks SET validity = zeroblob(101)")
    with _raises(
        "Internal sqlite-vec error: validity blob size mismatch on main.t1_chunks.1, expected 1 but received 101."
    ):
        db.execute("insert into t1 values (9999, '[2,2,2,2]')")
    db.rollback()

    # EVIDENCE-OF: V16386_00456 vec0 INSERT valdates vector blob column sizes
    db.commit()
    db.execute("begin")
    db.execute("UPDATE t1_vector_chunks00 SET vectors = zeroblob(101)")
    with _raises(
        "Internal sqlite-vec error: vector blob size mismatch on main.t1_vector_chunks00.1. Expected 128, actual 101"
    ):
        db.execute("insert into t1 values (9999, '[2,2,2,2]')")
    db.rollback()

    # EVIDENCE-OF: V09221_26060 vec0 INSERT rowids blob open error
    if SUPPORTS_DROP_COLUMN:
        db.commit()
        db.execute("begin")
        db.execute("ALTER TABLE t1_chunks DROP COLUMN rowids")
        with _raises(
            "Internal sqlite-vec error: could not open rowids blob on main.t1_chunks.1"
        ):
            db.execute("insert into t1 values (9999, '[2,2,2,2]')")
        db.rollback()

    # EVIDENCE-OF: V12779_29618 vec0 INSERT rowids blob validates size
    db.commit()
    db.execute("begin")
    db.execute("UPDATE t1_chunks SET rowids = zeroblob(101)")
    with _raises(
        "Internal sqlite-vec error: rowids blob size mismatch on main.t1_chunks.1. Expected 64, actual 101"
    ):
        db.execute("insert into t1 values (9999, '[2,2,2,2]')")
    db.rollback()

    # EVIDENCE-OF: V21925_05995 vec0 INSERT error on "rowids update position" raises error
    db.commit()
    db.execute("begin")
    db.execute("insert into t1 values (9998, '[2,2,2,2]')")
    db.set_authorizer(
        authorizer_deny_on(sqlite3.SQLITE_UPDATE, "t1_rowids", "chunk_id")
    )
    with _raises(
        "Internal sqlite-vec error: could not update rowids position for rowid=9999, chunk_rowid=1, chunk_offset=4"
    ):
        db.execute("insert into t1 values (9999, '[2,2,2,2]')")
    db.set_authorizer(None)
    db.rollback()

    ########## testing inserts on text primary key tables ##########

    # EVIDENCE-OF: V04200_21039 vec0 table with text primary key ensure text values
    with _raises(
        "The txt_pk virtual table was declared with a TEXT primary key, but a non-TEXT value was provided in an INSERT."
    ):
        db.execute("insert into txt_pk(txt_id, aaa) values (1, '[1,2,3,4]')")

    db.execute("insert into txt_pk(txt_id, aaa) values ('a', '[1,2,3,4]')")

    # EVIDENCE-OF: V20497_04568 vec0 table with text primary key raises uniqueness error on duplicate values
    with _raises("UNIQUE constraint failed on txt_pk primary key"):
        db.execute("insert into txt_pk(txt_id, aaa) values ('a', '[5,6,7,8]')")

    # EVIDENCE-OF: V24016_08086 vec0 table with text primary key raises error on rowid write error
    db.set_authorizer(authorizer_deny_on(sqlite3.SQLITE_INSERT, "txt_pk_rowids"))
    with _raises("Error inserting id into rowids shadow table: not authorized"):
        db.execute("insert into txt_pk(txt_id, aaa) values ('b', '[2,2,2,2]')")
    db.set_authorizer(None)
    db.execute("insert into txt_pk(txt_id, aaa) values ('b', '[2,2,2,2]')")


def test_vec0_insert_errors2():
    db = connect(EXT_PATH)
    db.execute("create virtual table t1 using vec0(aaa float[4], chunk_size=8)")
    db.execute(
        """
      insert into t1(aaa) values
      ('[1,1,1,1]'),
      ('[2,1,1,1]'),
      ('[3,1,1,1]'),
      ('[4,1,1,1]'),
      ('[5,1,1,1]'),
      ('[6,1,1,1]')
    """
    )
    assert execute_all(db, "select * from t1_chunks") == [
        {
            "chunk_id": 1,
            "rowids": b"\x01\x00\x00\x00\x00\x00\x00\x00"
            + b"\x02\x00\x00\x00\x00\x00\x00\x00"
            + b"\x03\x00\x00\x00\x00\x00\x00\x00"
            + b"\x04\x00\x00\x00\x00\x00\x00\x00"
            + b"\x05\x00\x00\x00\x00\x00\x00\x00"
            + b"\x06\x00\x00\x00\x00\x00\x00\x00"
            + b"\x00\x00\x00\x00\x00\x00\x00\x00"
            + b"\x00\x00\x00\x00\x00\x00\x00\x00",
            "size": 8,
            "validity": b"?",  # 0b00111111
        }
    ]
    db.execute(
        """
      insert into t1(aaa) values
      ('[7,1,1,1]'),
      ('[8,1,1,1]')
    """
    )
    assert execute_all(db, "select * from t1_chunks") == [
        {
            "chunk_id": 1,
            "rowids": b"\x01\x00\x00\x00\x00\x00\x00\x00"
            + b"\x02\x00\x00\x00\x00\x00\x00\x00"
            + b"\x03\x00\x00\x00\x00\x00\x00\x00"
            + b"\x04\x00\x00\x00\x00\x00\x00\x00"
            + b"\x05\x00\x00\x00\x00\x00\x00\x00"
            + b"\x06\x00\x00\x00\x00\x00\x00\x00"
            + b"\x07\x00\x00\x00\x00\x00\x00\x00"
            + b"\x08\x00\x00\x00\x00\x00\x00\x00",
            "size": 8,
            "validity": b"\xff",  # 0b11111111
        }
    ]
    # EVIDENCE-OF: V08441_25279 vec0 INSERT error on new chunk creation raises error
    db.set_authorizer(authorizer_deny_on(sqlite3.SQLITE_INSERT, "t1_chunks"))
    with _raises("Internal sqlite-vec error: Could not insert a new vector chunk"):
        db.execute("insert into t1(aaa) values ('[9,1,1,1]')")
    db.set_authorizer(None)


def test_vec0_drops():
    db = connect(EXT_PATH)
    db.execute(
        "create virtual table t1 using vec0(aaa float[4], bbb float[4], chunk_size=8)"
    )
    assert [
        row["name"]
        for row in execute_all(
            db, "select name from sqlite_master where name like 't1%' order by 1"
        )
    ] == [
        "t1",
        "t1_chunks",
        "t1_info",
        "t1_rowids",
        "t1_vector_chunks00",
        "t1_vector_chunks01",
    ]

    db.execute("drop table t1")
    assert [
        row["name"]
        for row in execute_all(
            db, "select name from sqlite_master where name like 't1%' order by 1"
        )
    ] == []


@pytest.mark.parametrize("index", ["", "indexed by hnsw()"])
def test_vec0_failed_drop_preserves_live_vtab(index):
    db = connect(EXT_PATH)
    try:
        db.execute(f"create virtual table t using vec0(v float[2] {index}, +doc blob)")
        db.execute("insert into t(rowid,v,doc) values (1,'[1,0]',x'00ff')")
        db.commit()
        schema = execute_all(db, "select name,sql from sqlite_schema order by name")
        db.set_authorizer(authorizer_deny_on(sqlite3.SQLITE_DROP_TABLE, "t_auxiliary"))
        try:
            with pytest.raises(sqlite3.Error):
                db.execute("drop table t")
        finally:
            db.set_authorizer(None)
        assert execute_all(db, "select name,sql from sqlite_schema order by name") == schema
        assert execute_all(db, "select rowid,v,doc from t") == [dict(rowid=1,v=_f32([1,0]),doc=b"\x00\xff")]
        db.execute("insert into t(rowid,v,doc) values (2,'[2,0]',NULL)")
        db.commit()
        assert db.execute("select count(*) from t").fetchone()[0] == 2
        db.execute("drop table t")
        assert not execute_all(db, "select name from sqlite_schema where name like 't%'")
    finally:
        db.close()


def test_vec0_delete():
    db = connect(EXT_PATH)
    db.execute("create virtual table t1 using vec0(aaa float[4], chunk_size=8)")
    db.execute(
        """
      insert into t1(aaa) values
      ('[1,1,1,1]'),
      ('[2,1,1,1]'),
      ('[3,1,1,1]'),
      ('[4,1,1,1]'),
      ('[5,1,1,1]'),
      ('[6,1,1,1]')
    """
    )
    assert execute_all(db, "select * from t1_rowids") == [
        {
            "chunk_id": 1,
            "chunk_offset": 0,
            "id": None,
            "rowid": 1,
        },
        {
            "chunk_id": 1,
            "chunk_offset": 1,
            "id": None,
            "rowid": 2,
        },
        {
            "chunk_id": 1,
            "chunk_offset": 2,
            "id": None,
            "rowid": 3,
        },
        {
            "chunk_id": 1,
            "chunk_offset": 3,
            "id": None,
            "rowid": 4,
        },
        {
            "chunk_id": 1,
            "chunk_offset": 4,
            "id": None,
            "rowid": 5,
        },
        {
            "chunk_id": 1,
            "chunk_offset": 5,
            "id": None,
            "rowid": 6,
        },
    ]
    assert execute_all(db, "select * from t1_chunks") == [
        {
            "chunk_id": 1,
            "rowids": _i64([1, 2, 3, 4, 5, 6, 0, 0]),
            "size": 8,
            "validity": bitmap("00111111"),
        }
    ]
    execute_all(db, "select rowid from t1")  # flush buffered vector bytes
    assert execute_all(db, "select * from t1_vector_chunks00") == [
        {
            "rowid": 1,
            "vectors": _f32([1, 1, 1, 1])
            + _f32([2, 1, 1, 1])
            + _f32([3, 1, 1, 1])
            + _f32([4, 1, 1, 1])
            + _f32([5, 1, 1, 1])
            + _f32([6, 1, 1, 1])
            + _f32([0, 0, 0, 0])
            + _f32([0, 0, 0, 0]),
        }
    ]

    db.execute("DELETE FROM t1 WHERE rowid = 1")
    assert execute_all(db, "select * from t1_rowids") == [
        {
            "chunk_id": 1,
            "chunk_offset": 1,
            "id": None,
            "rowid": 2,
        },
        {
            "chunk_id": 1,
            "chunk_offset": 2,
            "id": None,
            "rowid": 3,
        },
        {
            "chunk_id": 1,
            "chunk_offset": 3,
            "id": None,
            "rowid": 4,
        },
        {
            "chunk_id": 1,
            "chunk_offset": 4,
            "id": None,
            "rowid": 5,
        },
        {
            "chunk_id": 1,
            "chunk_offset": 5,
            "id": None,
            "rowid": 6,
        },
    ]
    # TODO finish delete support
    # assert execute_all(db, "select * from t1_chunks") == [
    #    {
    #        'chunk_id': 1,
    #        'rowids': _i64([0,2,3,4,5,6,0,0]),
    #        'size': 8,
    #        'validity': bitmap("00111110"),
    #    }
    # ]
    # assert execute_all(db, "select * from t1_vector_chunks00") == [
    #    {
    #        'rowid': 1,
    #        'vectors': _f32([0,0,0,0])
    #        +_f32([2,1,1,1])
    #        +_f32([3,1,1,1])
    #        +_f32([4,1,1,1])
    #        +_f32([5,1,1,1])
    #        +_f32([6,1,1,1])
    #        +_f32([0,0,0,0])
    #        +_f32([0,0,0,0])
    #    }
    # ]

    # TODO test with text primary keys


def test_vec0_delete_errors():
    db = connect(EXT_PATH)
    db.execute("create virtual table t1 using vec0(aaa float[4], chunk_size=8)")
    db.execute(
        """
      insert into t1(aaa) values
      ('[1,1,1,1]'),
      ('[2,1,1,1]'),
      ('[3,1,1,1]'),
      ('[4,1,1,1]'),
      ('[5,1,1,1]'),
      ('[6,1,1,1]')
    """
    )

    # db.commit()
    # db.execute("begin")
    # db.execute("DELETE FROM t1_rowids WHERE rowid = 1")
    # with _raises("XXX"):
    #   db.execute("DELETE FROM t1 where rowid = 1")
    # db.rollback()

    # EVIDENCE-OF: V26002_10073 vec0 DELETE error on reading validity blob
    if SUPPORTS_DROP_COLUMN:
        db.commit()
        db.execute("begin")
        db.execute("ALTER TABLE t1_chunks DROP COLUMN validity")
        with _raises("could not open validity blob for main.t1_chunks.1"):
            db.execute("delete from t1 where rowid = 1")
        db.rollback()

    # EVIDENCE-OF: V21193_05263 vec0 DELETE verifies that the validity bit is 1 before clearing
    db.commit()
    db.execute("begin")
    db.execute("UPDATE t1_chunks SET validity = zeroblob(1)")
    with _raises(
        "vec0 deletion error: validity bit is not set for main.t1_chunks.1 at 0"
    ):
        db.execute("delete from t1 where rowid = 1")
    db.rollback()
    # only the row's own bit counts, not a higher one in the same byte
    db.execute("begin")
    db.execute("UPDATE t1_chunks SET validity = x'02'")
    with _raises(
        "vec0 deletion error: validity bit is not set for main.t1_chunks.1 at 0"
    ):
        db.execute("delete from t1 where rowid = 1")
    db.rollback()

    # EVIDENCE-OF: V21193_05263 vec0 DELETE raises error on validity blob error
    db.commit()
    db.execute("begin")
    db.execute("UPDATE t1_chunks SET validity = zeroblob(0)")
    with _raises("could not read validity blob for main.t1_chunks.1 at 0"):
        db.execute("delete from t1 where rowid = 1")
    db.rollback()

    if False:  # TODO
        with _raises("XXX"):
            db.execute("DELETE FROM t1 WHERE rowid = 999")
    if False:  # TODO
        db.commit()
        db.execute("begin")
        db.execute("DELETE FROM t1_rowids WHERE rowid = 1")
        with _raises("XXX"):
            db.execute("DELETE FROM t1 where rowid = 1")
        db.rollback()


def test_vec0_updates():
    db = connect(EXT_PATH)
    db.execute(
        """
          create virtual table t3 using vec0(
            aaa float[8],
            bbb int8[8],
            ccc bit[8]
          );
        """
    )
    db.execute(
        """
               INSERT INTO t3 VALUES
                (1, :x, vec_quantize_int8(:x, 'unit') ,vec_quantize_binary(:x)),
                (2, :y, vec_quantize_int8(:y, 'unit') ,vec_quantize_binary(:y)),
                (3, :z, vec_quantize_int8(:z, 'unit') ,vec_quantize_binary(:z));
        """,
        {
            "x": "[.1, .1, .1, .1, -.1, -.1, -.1, -.1]",
            "y": "[-.2, .2, .2, .2, .2, .2, -.2, .2]",
            "z": "[.3, .3, .3, .3, .3, .3, .3, .3]",
        },
    )
    assert execute_all(db, "select * from t3") == [
        {
            "rowid": 1,
            "aaa": _f32([0.1, 0.1, 0.1, 0.1, -0.1, -0.1, -0.1, -0.1]),
            "bbb": _int8([12, 12, 12, 12, -13, -13, -13, -13]),
            "ccc": bitmap("00001111"),
        },
        {
            "rowid": 2,
            "aaa": _f32([-0.2, 0.2, 0.2, 0.2, 0.2, 0.2, -0.2, 0.2]),
            "bbb": _int8([-26, 24, 24, 24, 24, 24, -26, 24]),
            "ccc": bitmap("10111110"),
        },
        {
            "rowid": 3,
            "aaa": _f32([0.3, 0.3, 0.3, 0.3, 0.3, 0.3, 0.3, 0.3]),
            "bbb": _int8(
                [
                    37,
                    37,
                    37,
                    37,
                    37,
                    37,
                    37,
                    37,
                ]
            ),
            "ccc": bitmap("11111111"),
        },
    ]

    db.execute("UPDATE t3 SET aaa = ? WHERE rowid = 1", ["[.9,.9,.9,.9,.9,.9,.9,.9]"])
    assert execute_all(db, "select * from t3") == [
        {
            "rowid": 1,
            "aaa": _f32([0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9]),
            "bbb": _int8([12, 12, 12, 12, -13, -13, -13, -13]),
            "ccc": bitmap("00001111"),
        },
        {
            "rowid": 2,
            "aaa": _f32([-0.2, 0.2, 0.2, 0.2, 0.2, 0.2, -0.2, 0.2]),
            "bbb": _int8([-26, 24, 24, 24, 24, 24, -26, 24]),
            "ccc": bitmap("10111110"),
        },
        {
            "rowid": 3,
            "aaa": _f32([0.3, 0.3, 0.3, 0.3, 0.3, 0.3, 0.3, 0.3]),
            "bbb": _int8(
                [
                    37,
                    37,
                    37,
                    37,
                    37,
                    37,
                    37,
                    37,
                ]
            ),
            "ccc": bitmap("11111111"),
        },
    ]

    # EVIDENCE-OF: V15203_32042 vec0 UPDATE validates vector
    with _raises(
        'Updated vector for the "aaa" column is invalid: invalid float32 vector BLOB length. Must be divisible by 4, found 1'
    ):
        db.execute("UPDATE t3 SET aaa = X'AB' WHERE rowid = 1")

    # EVIDENCE-OF: V25739_09810 vec0 UPDATE validates dimension length
    with _raises(
        'Dimension mismatch for new updated vector for the "aaa" column. Expected 8 dimensions but received 1.'
    ):
        db.execute("UPDATE t3 SET aaa = vec_bit(X'AABBCCDD') WHERE rowid = 1")

    # EVIDENCE-OF: V03643_20481 vec0 UPDATE validates vector column type
    with _raises(
        'Updated vector for the "bbb" column is expected to be of type int8, but a float32 vector was provided.'
    ):
        db.execute("UPDATE t3 SET bbb = X'ABABABAB' WHERE rowid = 1")

    db.execute("CREATE VIRTUAL TABLE t2 USING vec0(a float[2], b float[2])")
    db.execute("INSERT INTO t2(rowid, a, b) VALUES (1, '[.1, .1]', '[.2, .2]')")
    assert execute_all(db, "select * from t2") == [
        {
            "rowid": 1,
            "a": _f32([0.1, 0.1]),
            "b": _f32([0.2, 0.2]),
        }
    ]
    # sanity check: the 1st column UPDATE "works", but since the 2nd one fails,
    # then aaa should remain unchanged.
    with _raises(
        'Dimension mismatch for new updated vector for the "b" column. Expected 2 dimensions but received 3.'
    ):
        db.execute(
            "UPDATE t2 SET a = '[.11, .11]', b = '[.22, .22, .22]' WHERE rowid = 1"
        )
    assert execute_all(db, "select * from t2") == [
        {
            "rowid": 1,
            "a": _f32([0.1, 0.1]),
            "b": _f32([0.2, 0.2]),
        }
    ]
    # TODO: set UPDATEs on int8/bit columns

    # db.execute("UPDATE t3 SET ccc = vec_bit(?) WHERE rowid = 3", [bitmap('01010101')])
    # assert execute_all(db, "select * from t3") == [
    #     {
    #         "rowid": 1,
    #         "aaa": _f32([0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9, 0.9]),
    #         "bbb": _int8([12, 12, 12, 12, -13, -13, -13, -13]),
    #         "ccc": bitmap("00001111"),
    #     },
    #     {
    #         "rowid": 2,
    #         "aaa": _f32([-0.2, 0.2, 0.2, 0.2, 0.2, 0.2, -0.2, 0.2]),
    #         "bbb": _int8([-26, 24,  24,  24,  24,  24,  -26,  24]),
    #         "ccc": bitmap("10111110"),
    #     },
    #     {
    #         "rowid": 3,
    #         "aaa": _f32([0.3, 0.3, 0.3, 0.3, 0.3, 0.3, 0.3, 0.3]),
    #         "bbb": _int8([37, 37, 37, 37, 37, 37, 37, 37, ]),
    #         "ccc": bitmap("11111111"),
    #     },
    # ]


def test_vec0_point():
    db = connect(EXT_PATH)
    db.execute("CREATE VIRTUAL TABLE t USING vec0(a float[1], b float[1])")
    db.execute(
        "INSERT INTO t VALUES (1, X'AABBCCDD', X'00112233'), (2, X'AABBCCDD', X'99887766');"
    )

    assert execute_all(db, "select * from t where rowid = 1") == [
        {
            "a": b"\xaa\xbb\xcc\xdd",
            "b": b'\x00\x11"3',
            "rowid": 1,
        }
    ]
    assert execute_all(db, "select * from t where rowid = 999") == []

    db.execute(
        "CREATE VIRTUAL TABLE t2 USING vec0(id text primary key, a float[1], b float[1])"
    )
    db.execute(
        "INSERT INTO t2 VALUES ('A', X'AABBCCDD', X'00112233'), ('B', X'AABBCCDD', X'99887766');"
    )

    assert execute_all(db, "select * from t2 where id = 'A'") == [
        {
            "a": b"\xaa\xbb\xcc\xdd",
            "b": b'\x00\x11"3',
            "id": "A",
        }
    ]

    assert execute_all(db, "select * from t2 where id = 'xxx'") == []


def test_vec0_text_pk():
    db = connect(EXT_PATH)
    db.execute(
        """
          create virtual table t using vec0(
            t_id text primary key,
            aaa float[1],
            bbb float[1],
            chunk_size=8
          );
        """
    )
    assert execute_all(db, "select * from t") == []

    with _raises(
        "The t virtual table was declared with a TEXT primary key, but a non-TEXT value was provided in an INSERT."
    ):
        db.execute("INSERT INTO t VALUES (1, X'AABBCCDD', X'AABBCCDD')")

    db.executemany(
        "INSERT INTO t VALUES (:t_id, :aaa, :bbb)",
        [
            {
                "t_id": "t_1",
                "aaa": "[.1]",
                "bbb": "[-.1]",
            },
            {
                "t_id": "t_2",
                "aaa": "[.2]",
                "bbb": "[-.2]",
            },
            {
                "t_id": "t_3",
                "aaa": "[.3]",
                "bbb": "[-.3]",
            },
        ],
    )
    assert execute_all(db, "select t_id from t") == [
        {"t_id": "t_1"},
        {"t_id": "t_2"},
        {"t_id": "t_3"},
    ]
    assert execute_all(db, "select * from t") == [
        {"t_id": "t_1", "aaa": _f32([0.1]), "bbb": _f32([-0.1])},
        {"t_id": "t_2", "aaa": _f32([0.2]), "bbb": _f32([-0.2])},
        {"t_id": "t_3", "aaa": _f32([0.3]), "bbb": _f32([-0.3])},
    ]

    # EVIDENCE-OF: V09901_26739 vec0 full scan catches _rowid prep error
    db.set_authorizer(authorizer_deny_on(sqlite3.SQLITE_READ, "t_rowids", "rowid"))
    with _raises(
        "Error preparing rowid scan: access to t_rowids.rowid is prohibited",
        sqlite3.DatabaseError,
    ):
        db.execute("select * from t")
    db.set_authorizer(None)

    assert execute_all(
        db, "select t_id, distance from t where aaa match ? and k = 3", ["[.01]"]
    ) == [
        {
            "t_id": "t_1",
            "distance": 0.09000000357627869,
        },
        {
            "t_id": "t_2",
            "distance": 0.1899999976158142,
        },
        {
            "t_id": "t_3",
            "distance": 0.2900000214576721,
        },
    ]

    if SUPPORTS_VTAB_IN:
        assert re.match(
            ("SCAN (TABLE )?t VIRTUAL TABLE INDEX 0:3{___}___\[___"),
            explain_query_plan(
                "select t_id, distance from t where aaa match '' and k = 3 and t_id in ('t_2', 't_3')",
                db=db,
            ),
        )
        assert execute_all(
            db,
            "select t_id, distance from t where aaa match ? and k = 3 and t_id in ('t_2', 't_3')",
            ["[.01]"],
        ) == [
            {
                "t_id": "t_2",
                "distance": 0.1899999976158142,
            },
            {
                "t_id": "t_3",
                "distance": 0.2900000214576721,
            },
        ]

    # test deletes on text primary keys
    db.execute("delete from t where t_id = 't_1'")
    assert execute_all(db, "select * from t") == [
        {"t_id": "t_2", "aaa": _f32([0.2]), "bbb": _f32([-0.2])},
        {"t_id": "t_3", "aaa": _f32([0.3]), "bbb": _f32([-0.3])},
    ]

    # test updates on text primary keys
    db.execute("update t set aaa = '[999]' where t_id = 't_2'")
    assert execute_all(db, "select * from t") == [
        {"t_id": "t_2", "aaa": _f32([999]), "bbb": _f32([-0.2])},
        {"t_id": "t_3", "aaa": _f32([0.3]), "bbb": _f32([-0.3])},
    ]

    # EVIDENCE-OF: V08886_25725 vec0 primary keys don't allow updates on PKs
    with _raises("UPDATEs on vec0 primary key values are not allowed."):
        db.execute("update t set t_id = 'xxx' where t_id = 't_2'")


def test_vec0_best_index():
    db = connect(EXT_PATH)
    db.execute(
        """
          create virtual table t using vec0(
            aaa float[1],
            bbb float[1]
          );
        """
    )

    with _raises("only 1 MATCH operator is allowed in a single vec0 query"):
        db.execute("select * from t where aaa match NULL and bbb match NULL")

    if SUPPORTS_VTAB_IN:
        with _raises(
            "only 1 'rowid in (..)' operator is allowed in a single vec0 query"
        ):
            db.execute("select * from t where rowid in(4,5,6) and rowid in (1, 2,3)")

    with _raises("A LIMIT or 'k = ?' constraint is required on vec0 knn queries."):
        db.execute("select * from t where aaa MATCH ?")

    if SUPPORTS_VTAB_LIMIT:
        with _raises("Only LIMIT or 'k =?' can be provided, not both"):
            db.execute("select * from t where aaa MATCH ? and k = 10 limit 20")

        with _raises(
            "Only a single 'ORDER BY distance' clause is allowed on vec0 KNN queries"
        ):
            db.execute(
                "select * from t where aaa MATCH NULL and k = 10 order by distance, distance"
            )

    with _raises(
        "Only ascending in ORDER BY distance clause is supported, DESC is not supported yet."
    ):
        db.execute(
            "select * from t where aaa MATCH NULL and k = 10 order by distance desc"
        )


def authorizer_deny_on(operation, x1, x2=None):
    def _auth(op, p1, p2, p3, p4):
        if op == operation and p1 == x1 and p2 == x2:
            return sqlite3.SQLITE_DENY
        return sqlite3.SQLITE_OK

    return _auth


def authorizer_debug(op, p1, p2, p3, p4):
    print(op, p1, p2, p3, p4)
    return sqlite3.SQLITE_OK


from contextlib import contextmanager


@contextmanager
def _raises(message, error=sqlite3.OperationalError):
    with pytest.raises(error, match=re.escape(message)):
        yield


def test_vec_each():
    vec_each_f32 = lambda *args: execute_all(
        db, "select rowid, * from vec_each(vec_f32(?))", args
    )
    assert vec_each_f32(_f32([1.0, 2.0, 3.0])) == [
        {"rowid": 0, "value": 1.0},
        {"rowid": 1, "value": 2.0},
        {"rowid": 2, "value": 3.0},
    ]

    with _raises("Input must have type BLOB (compact format) or TEXT (JSON), found NULL"):
      vec_each_f32(None)


@pytest.mark.parametrize(
    "vector, transform, expected",
    [
        (b"\x01\x80", "vec_bit(?)", [1] + [0] * 14 + [1]),
        (
            "[1,-1,0,2,-2,0,3,-3]",
            "vec_quantize_binary(?)",
            [1, 0, 0, 1, 0, 0, 1, 0],
        ),
    ],
)
def test_vec_each_bit(vector, transform, expected):
    assert execute_all(
        db, f"select rowid, value from vec_each({transform})", [vector]
    ) == [{"rowid": i, "value": value} for i, value in enumerate(expected)]


def test_vec0_constructor():
    vec_constructor_error_prefix = "vec0 constructor error: {}"
    vec_col_error_prefix = "vec0 constructor error: could not parse vector column '{}'"
    with _raises(
        vec_col_error_prefix.format("aaa float[0]"),
        sqlite3.DatabaseError,
    ):
        db.execute("create virtual table v using vec0(aaa float[0])")

    with _raises(
        vec_col_error_prefix.format("aaa float[-1]"),
        sqlite3.DatabaseError,
    ):
        db.execute("create virtual table v using vec0(aaa float[-1])")

    with _raises(
        "vec0 constructor error: More than one primary key definition was provided, vec0 only suports a single primary key column",
        sqlite3.DatabaseError,
    ):
        db.execute(
            "create virtual table v using vec0(aaa float[1], a int primary key, b int primary key)"
        )

    with _raises(
        "vec0 constructor error: Too many provided vector columns, maximum 16",
        sqlite3.DatabaseError,
    ):
        db.execute(
            "create virtual table v using vec0( a1 float[1], a2 float[1], a3 float[1], a4 float[1], a5 float[1], a6 float[1], a7 float[1], a8 float[1], a9 float[1], a10 float[1], a11 float[1], a12 float[1], a13 float[1], a14 float[1], a15 float[1], a16 float[1], a17 float[1])"
        )

    with _raises(
        "vec0 constructor error: At least one vector column is required",
        sqlite3.DatabaseError,
    ):
        db.execute("create virtual table v using vec0( )")

    with _raises(
        "vec0 constructor error: could not declare virtual table, 'duplicate column name: a'",
        sqlite3.DatabaseError,
    ):
        db.execute("create virtual table v using vec0(a float[1], a float[1] )")

    # EVIDENCE-OF: V27642_11712 vec0 table option key validate
    with _raises(
        "Unknown table option: chunk_sizex",
        sqlite3.DatabaseError,
    ):
        db.execute("create virtual table v using vec0(chunk_sizex=8)")

    # EVIDENCE-OF: V01931_18769 vec0 chunk_size option positive
    with _raises(
        "vec0 constructor error: chunk_size must be a non-zero positive integer",
        sqlite3.DatabaseError,
    ):
        db.execute("create virtual table v using vec0(chunk_size=0)")

    # EVIDENCE-OF: V14110_30948 vec0 chunk_size divisble by 8
    with _raises(
        "vec0 constructor error: chunk_size must be divisible by 8",
        sqlite3.DatabaseError,
    ):
        db.execute("create virtual table v using vec0(chunk_size=7)")

    table_option_errors = ["chunk_size=", "chunk_size=8 x"]

    for x in table_option_errors:
        with _raises(
            f"vec0 constructor error: could not parse table option '{x}'",
            sqlite3.DatabaseError,
        ):
            db.execute(f"create virtual table v using vec0({x})")

    with _raises(
        "vec0 constructor error: Could not parse '4'",
        sqlite3.DatabaseError,
    ):
        db.execute("create virtual table v using vec0(4)")


def test_vec0_indexed_by_flat():
    db.execute("drop table if exists t_ibf")
    db.execute("drop table if exists t_ibf2")
    db.execute("drop table if exists t_ibf3")
    db.execute("drop table if exists t_ibf4")

    # indexed by flat() should succeed and behave identically to no index clause
    db.execute("create virtual table t_ibf using vec0(emb float[4] indexed by flat())")
    db.execute(
        "insert into t_ibf(rowid, emb) values (1, X'00000000000000000000000000000000')"
    )
    rows = db.execute("select rowid from t_ibf where emb match X'00000000000000000000000000000000' and k = 1").fetchall()
    assert len(rows) == 1
    assert rows[0][0] == 1
    db.execute("drop table t_ibf")

    # indexed by flat() with distance_metric
    db.execute(
        "create virtual table t_ibf2 using vec0(emb float[4] distance_metric=cosine indexed by flat())"
    )
    db.execute("drop table t_ibf2")

    # indexed by flat() on int8
    db.execute("create virtual table t_ibf3 using vec0(emb int8[4] indexed by flat())")
    db.execute("drop table t_ibf3")

    # indexed by flat() on bit
    db.execute("create virtual table t_ibf4 using vec0(emb bit[8] indexed by flat())")
    db.execute("drop table t_ibf4")

    # Error: unknown index type
    with _raises(
        "vec0 constructor error: could not parse vector column 'emb float[4] indexed by unknown()'",
        sqlite3.DatabaseError,
    ):
        db.execute("create virtual table v using vec0(emb float[4] indexed by unknown())")

    # Error: indexed by (missing type)
    with _raises(
        "vec0 constructor error: could not parse vector column 'emb float[4] indexed by'",
        sqlite3.DatabaseError,
    ):
        db.execute("create virtual table v using vec0(emb float[4] indexed by)")

    if db.in_transaction:
        db.rollback()


def test_vec0_create_errors():
    # EVIDENCE-OF: V17740_01811 vec0 create _chunks error handling
    db.set_authorizer(authorizer_deny_on(sqlite3.SQLITE_CREATE_TABLE, "t1_chunks"))
    with _raises(
        "Could not create '_chunks' shadow table: not authorized",
    ):
        db.execute("create virtual table t1 using vec0(a float[1])")
    db.set_authorizer(None)

    # EVIDENCE-OF: V11631_28470 vec0 create _rowids error handling
    db.set_authorizer(authorizer_deny_on(sqlite3.SQLITE_CREATE_TABLE, "t1_rowids"))
    with _raises(
        "Could not create '_rowids' shadow table: not authorized",
    ):
        db.execute("create virtual table t1 using vec0(a float[1])")
    db.set_authorizer(None)

    # EVIDENCE-OF: V25919_09989 vec0 create _vectorchunks error handling
    db.set_authorizer(
        authorizer_deny_on(sqlite3.SQLITE_CREATE_TABLE, "t1_vector_chunks00")
    )
    with _raises(
        "Could not create '_vector_chunks00' shadow table: not authorized",
    ):
        db.execute("create virtual table t1 using vec0(a float[1])")
    db.set_authorizer(None)

    # EVIDENCE-OF: V21406_05476 vec0 init raises error on 'latest chunk' init error
    db.execute("BEGIN")
    db.set_authorizer(authorizer_deny_on(sqlite3.SQLITE_READ, "t1_chunks", ""))
    with _raises(
        "Internal sqlite-vec error: could not initialize 'latest chunk' statement",
        sqlite3.DatabaseError,
    ):
        db.execute("create virtual table t1 using vec0(a float[1])")
        db.execute("insert into t1(a) values (X'AABBCCDD')")
    db.set_authorizer(None)
    db.rollback()

    db.execute("BEGIN")
    db.set_authorizer(authorizer_deny_on(sqlite3.SQLITE_INSERT, "t1_rowids"))
    with _raises(
        "Internal sqlite-vec error: could not initialize 'insert rowids id' statement",
        sqlite3.DatabaseError,
    ):
        db.execute("create virtual table t1 using vec0(a float[1])")
        db.execute("insert into t1(a) values (X'AABBCCDD')")
    db.set_authorizer(None)
    db.rollback()

    db.commit()
    db.execute("BEGIN")
    db.set_authorizer(
        authorizer_deny_on(sqlite3.SQLITE_UPDATE, "t1_rowids", "chunk_id")
    )
    with _raises(
        "Internal sqlite-vec error: could not initialize 'update rowids position' statement",
        sqlite3.DatabaseError,
    ):
        db.execute("create virtual table t1 using vec0(a float[1])")
        db.execute("insert into t1(a) values (X'AABBCCDD')")
    db.set_authorizer(None)
    db.rollback()

    # TODO wut
    # db.commit()
    # db.execute("BEGIN")
    # db.set_authorizer(authorizer_deny_on(sqlite3.SQLITE_UPDATE, "t1_rowids", "id"))
    # with _raises(
    #    "Internal sqlite-vec error: could not initialize 'rowids get chunk position' statement", sqlite3.DatabaseError
    # ):
    #    db.execute("create virtual table t1 using vec0(a float[1])")
    #    db.execute("insert into t1(a) values (X'AABBCCDD')")
    # db.set_authorizer(None)
    # db.rollback()


@pytest.mark.skipif(
    not SUPPORTS_VTAB_IN, reason="requires vtab `x in (...)` support in SQLite >=3.38"
)
def test_vec0_knn_rowid_in_far_apart():
    # 2**32 + 1 and 1 differ by exactly 2**32, which narrows to 0 as an int,
    # so a comparator that returns the difference reads them as equal.
    db = connect(EXT_PATH)
    db.execute("create virtual table v using vec0(a float[1], chunk_size=8)")
    db.executemany(
        "insert into v(rowid, a) values (?, ?)",
        [(1, "[1]"), (2, "[2]"), (2**32 + 1, "[3]")],
    )
    rows = execute_all(
        db, "select rowid from v where a match '[0]' and k = 10 and rowid in (1, 2)"
    )
    assert [row["rowid"] for row in rows] == [1, 2]

    # Differences that overflow an int sort the list out of order, and the
    # search then misses rowids that are in it.
    ids = [(-1) ** i * (i + 1) * 3_000_000_000 + i for i in range(5)]
    db.execute("delete from v")
    db.executemany(
        "insert into v(rowid, a) values (?, ?)",
        [(rowid, f"[{i}]") for i, rowid in enumerate(ids)],
    )
    rows = execute_all(
        db,
        "select rowid from v where a match '[0]' and k = 10 and rowid in (select value from json_each(?))",
        [json.dumps(ids)],
    )
    assert sorted(row["rowid"] for row in rows) == sorted(ids)


def test_vec0_knn():
    db = connect(EXT_PATH)
    db.execute(
        """
          create virtual table v using vec0(
            aaa float[8],
            bbb int8[8],
            ccc bit[8],
            chunk_size=8
          );
        """
    )

    with _raises(
        'Query vector on the "aaa" column is invalid: Input must have type BLOB (compact format) or TEXT (JSON), found NULL'
    ):
        db.execute("select * from v where aaa match NULL and k = 10")

    with _raises(
        'Query vector for the "aaa" column is expected to be of type float32, but a bit vector was provided.'
    ):
        db.execute("select * from v where aaa match vec_bit(X'AA') and k = 10")

    with _raises(
        'Dimension mismatch for query vector for the "aaa" column. Expected 8 dimensions but received 1.'
    ):
        db.execute("select * from v where aaa match vec_f32('[.1]') and k = 10")

    qaaa = json.dumps([0.01, 0.01, 0.01, 0.01, 0.01, 0.01, 0.01, 0.01])
    with _raises("k value in knn queries must be greater than or equal to 0."):
        db.execute("select * from v where aaa match vec_f32(?) and k = -1", [qaaa])

    assert (
        execute_all(db, "select * from v where aaa match vec_f32(?) and k = 0", [qaaa])
        == []
    )

    # EVIDENCE-OF: V06942_23781
    db.set_authorizer(authorizer_deny_on(sqlite3.SQLITE_READ, "v_chunks", "chunk_id"))
    with _raises(
        "Error preparing stmtChunk: access to v_chunks.chunk_id is prohibited",
        sqlite3.DatabaseError,
    ):
        db.execute("select * from v where aaa match vec_f32(?) and k = 5", [qaaa])
    db.set_authorizer(None)

    assert (
        execute_all(db, "select * from v where aaa match vec_f32(?) and k = 5", [qaaa])
        == []
    )

    db.executemany(
        """
               INSERT INTO v VALUES
                (:id, :vector, vec_quantize_int8(:vector, 'unit') ,vec_quantize_binary(:vector));
        """,
        [
            {
                "id": i,
                "vector": json.dumps(
                    [
                        i * 0.01,
                        i * 0.01,
                        i * 0.01,
                        i * 0.01,
                        i * 0.01,
                        i * 0.01,
                        i * 0.01,
                        i * 0.01,
                    ]
                ),
            }
            for i in range(24)
        ],
    )

    assert execute_all(
        db, "select rowid from v where aaa match vec_f32(?) and k = 9", [qaaa]
    ) == [
        {"rowid": 1},
        {"rowid": 2},  # ordering of 2 and 0 here depends on if min_idx uses < or <=
        {"rowid": 0},  #
        {"rowid": 3},
        {"rowid": 4},
        {"rowid": 5},
        {"rowid": 6},
        {"rowid": 7},
        {"rowid": 8},
    ]
    # TODO separate test, DELETE FROM WHERE rowid in (...) is fullscan that calls vec0Rowid. try on text PKs
    db.execute("delete from v where rowid in (1, 0, 8, 9)")
    assert execute_all(
        db, "select rowid from v where aaa match vec_f32(?) and k = 9", [qaaa]
    ) == [
        {"rowid": 2},
        {"rowid": 3},
        {"rowid": 4},
        {"rowid": 5},
        {"rowid": 6},
        {"rowid": 7},
        {"rowid": 10},
        {"rowid": 11},
        {"rowid": 12},
    ]

    # EVIDENCE-OF: V05271_22109 vec0 knn validates chunk size
    db.commit()
    db.execute("BEGIN")
    db.execute("update v_chunks set validity = zeroblob(100)")
    with _raises("chunk validity size doesn't match - expected 1, found 100"):
        db.execute("select * from v where aaa match ? and k = 2", [qaaa])
    db.rollback()

    # EVIDENCE-OF: V02796_19635 vec0 knn validates rowids size
    db.commit()
    db.execute("BEGIN")
    db.execute("update v_chunks set rowids = zeroblob(100)")
    with _raises("chunk rowids size doesn't match - expected 64, found 100"):
        db.execute("select * from v where aaa match ? and k = 2", [qaaa])
    db.rollback()

    # EVIDENCE-OF: V16465_00535 vec0 knn validates vector chunk size
    db.commit()
    db.execute("BEGIN")
    db.execute("update v_vector_chunks00 set vectors = zeroblob(100)")
    with _raises("vectors blob size doesn't match - expected 256, found 100"):
        db.execute("select * from v where aaa match ? and k = 2", [qaaa])
    db.rollback()


import numpy.typing as npt


def np_distance_l2(
    vec: npt.NDArray[np.float32], mat: npt.NDArray[np.float32]
) -> npt.NDArray[np.float32]:
    return np.sqrt(np.sum((mat - vec) ** 2, axis=1))


def np_topk(
    vec: npt.NDArray[np.float32],
    mat: npt.NDArray[np.float32],
    k: int = 5,
) -> tuple[npt.NDArray[np.int32], npt.NDArray[np.float32]]:
    distances = np_distance_l2(vec, mat)
    # Rather than sorting all similarities and taking the top K, it's faster to
    # argpartition and then just sort the top K.
    # The difference is O(N logN) vs O(N + k logk)
    indices = np.argpartition(distances, kth=k)[:k]
    top_indices = indices[np.argsort(distances[indices])]
    return top_indices, distances[top_indices]


# import faiss
@pytest.mark.skip(reason="TODO")
def test_correctness_npy():
    db = connect(EXT_PATH)
    np.random.seed(420 + 1 + 2)
    mat = np.random.uniform(low=-1.0, high=1.0, size=(10000, 24)).astype(np.float32)
    queries = np.random.uniform(low=-1.0, high=1.0, size=(1000, 24)).astype(np.float32)

    # sqlite-vec with vec0
    db.execute("create virtual table v using vec0(a float[24], chunk_size=8)")
    for v in mat:
        db.execute("insert into v(a) values (?)", [v])

    # sqlite-vec with scalar functions
    db.execute("create table t(a float[24])")
    for v in mat:
        db.execute("insert into t(a) values (?)", [v])

    faiss_index = faiss.IndexFlatL2(24)
    faiss_index.add(mat)

    k = 10000 - 1
    for idx, q in enumerate(queries):
        print(idx)
        result = execute_all(
            db,
            "select rowid - 1 as idx, distance from v where a match ? and k = ?",
            [q, k],
        )
        vec_vtab_rowids = [row["idx"] for row in result]
        vec_vtab_distances = [row["distance"] for row in result]

        result = execute_all(
            db,
            "select rowid - 1 as idx, vec_distance_l2(a, ?) as distance from t order by 2 limit ?",
            [q, k],
        )
        vec_scalar_rowids = [row["idx"] for row in result]
        vec_scalar_distances = [row["distance"] for row in result]
        assert vec_scalar_rowids == vec_vtab_rowids
        assert vec_scalar_distances == vec_vtab_distances

        faiss_distances, faiss_rowids = faiss_index.search(np.array([q]), k)
        faiss_distances = np.sqrt(faiss_distances)
        assert faiss_rowids[0].tolist() == vec_scalar_rowids
        assert faiss_distances[0].tolist() == vec_scalar_distances

        assert faiss_distances[0].tolist() == vec_vtab_distances
        assert faiss_rowids[0].tolist() == vec_vtab_rowids

        np_rowids, np_distances = np_topk(mat, q, k=k)
        # assert vec_vtab_rowids == np_rowids.tolist()
        # assert vec_vtab_distances == np_distances.tolist()


def test_smoke():
    db.execute("drop table if exists vec_xyz")
    db.execute("create virtual table vec_xyz using vec0( a float[2] )")
    assert execute_all(
        db,
        "select name from sqlite_master where name like 'vec_xyz%' order by name;",
    ) == [
        {
            "name": "vec_xyz",
        },
        {
            "name": "vec_xyz_chunks",
        },
        {
            "name": "vec_xyz_info",
        },
        {
            "name": "vec_xyz_rowids",
        },
        {
            "name": "vec_xyz_vector_chunks00",
        },
    ]
    chunk = db.execute("select * from vec_xyz_chunks").fetchone()
    # as of TODO, no initial row is inside the chunks table
    assert chunk is None
    # assert chunk["chunk_id"] == 1
    # assert chunk["validity"] == bytearray(int(1024 / 8))
    # assert chunk["rowids"] == bytearray(int(1024 * 8))
    # vchunk = db.execute("select * from vec_xyz_vector_chunks00").fetchone()
    # assert vchunk["rowid"] == 1
    # assert vchunk["vectors"] == bytearray(int(1024 * 4 * 2))

    assert re.match(
        "SCAN (TABLE )?vec_xyz VIRTUAL TABLE INDEX 0:3{___}___",
        explain_query_plan(
            "select * from vec_xyz where a match X'' and k = 10 order by distance"
        ),
    )
    if SUPPORTS_VTAB_LIMIT:
        assert re.match(
            "SCAN (TABLE )?vec_xyz VIRTUAL TABLE INDEX 0:3{___}___",
            explain_query_plan(
                "select * from vec_xyz where a match X'' order by distance limit 10"
            ),
        )
    assert re.match(
        "SCAN (TABLE )?vec_xyz VIRTUAL TABLE INDEX 0:1",
        explain_query_plan("select * from vec_xyz"),
    )
    assert re.match(
        "SCAN (TABLE )?vec_xyz VIRTUAL TABLE INDEX 3:2",
        explain_query_plan("select * from vec_xyz where rowid = 4"),
    )

    db.execute("insert into vec_xyz(rowid, a) select 1, X'000000000000803f'")
    chunk = db.execute("select * from vec_xyz_chunks").fetchone()
    assert chunk["chunk_id"] == 1
    assert chunk["validity"] == b"\x01" + bytearray(int(1024 / 8) - 1)
    assert chunk["rowids"] == b"\x01\x00\x00\x00\x00\x00\x00\x00" + bytearray(
        int(1024 * 8) - 8
    )
    db.execute("select rowid from vec_xyz").fetchall()
    vchunk = db.execute("select * from vec_xyz_vector_chunks00").fetchone()
    assert vchunk["rowid"] == 1
    assert vchunk["vectors"] == b"\x00\x00\x00\x00\x00\x00\x80\x3f" + bytearray(
        int(1024 * 4 * 2) - (2 * 4)
    )

    db.execute("insert into vec_xyz(rowid, a) select 2, X'0000000000000040'")
    chunk = db.execute("select * from vec_xyz_chunks").fetchone()
    assert (
        chunk["rowids"]
        == b"\x01\x00\x00\x00\x00\x00\x00\x00"
        + b"\x02\x00\x00\x00\x00\x00\x00\x00"
        + bytearray(int(1024 * 8) - 8 * 2)
    )
    assert chunk["chunk_id"] == 1
    assert chunk["validity"] == b"\x03" + bytearray(int(1024 / 8) - 1)
    db.execute("select rowid from vec_xyz").fetchall()
    vchunk = db.execute("select * from vec_xyz_vector_chunks00").fetchone()
    assert vchunk["rowid"] == 1
    assert (
        vchunk["vectors"]
        == b"\x00\x00\x00\x00\x00\x00\x80\x3f"
        + b"\x00\x00\x00\x00\x00\x00\x00\x40"
        + bytearray(int(1024 * 4 * 2) - (2 * 4 * 2))
    )

    db.execute("insert into vec_xyz(rowid, a) select 3, X'00000000000080bf'")
    chunk = db.execute("select * from vec_xyz_chunks").fetchone()
    assert chunk["chunk_id"] == 1
    assert chunk["validity"] == b"\x07" + bytearray(int(1024 / 8) - 1)
    db.execute("select rowid from vec_xyz").fetchall()
    assert (
        chunk["rowids"]
        == b"\x01\x00\x00\x00\x00\x00\x00\x00"
        + b"\x02\x00\x00\x00\x00\x00\x00\x00"
        + b"\x03\x00\x00\x00\x00\x00\x00\x00"
        + bytearray(int(1024 * 8) - 8 * 3)
    )
    vchunk = db.execute("select * from vec_xyz_vector_chunks00").fetchone()
    assert vchunk["rowid"] == 1
    assert (
        vchunk["vectors"]
        == b"\x00\x00\x00\x00\x00\x00\x80\x3f"
        + b"\x00\x00\x00\x00\x00\x00\x00\x40"
        + b"\x00\x00\x00\x00\x00\x00\x80\xbf"
        + bytearray(int(1024 * 4 * 2) - (2 * 4 * 3))
    )

    # db.execute("select * from vec_xyz")
    assert execute_all(db, "select * from vec_xyz") == [
        {"rowid": 1, "a": b"\x00\x00\x00\x00\x00\x00\x80?"},
        {"rowid": 2, "a": b"\x00\x00\x00\x00\x00\x00\x00@"},
        {"rowid": 3, "a": b"\x00\x00\x00\x00\x00\x00\x80\xbf"},
    ]


def test_vec0_stress_small_chunks():
    data = np.zeros((1000, 8), dtype=np.float32)
    for i in range(1000):
        data[i] = np.array([(i + 1) * 0.1] * 8)
    db.execute("drop table if exists vec_small")
    db.execute("create virtual table vec_small using vec0(chunk_size=8, a float[8])")
    assert execute_all(db, "select rowid, * from vec_small") == []
    with db:
        for row in data:
            db.execute("insert into vec_small(a) values (?) ", [row])
    assert execute_all(db, "select rowid, * from vec_small limit 8") == [
        {"rowid": 1, "a": _f32([0.1] * 8)},
        {"rowid": 2, "a": _f32([0.2] * 8)},
        {"rowid": 3, "a": _f32([0.3] * 8)},
        {"rowid": 4, "a": _f32([0.4] * 8)},
        {"rowid": 5, "a": _f32([0.5] * 8)},
        {"rowid": 6, "a": _f32([0.6] * 8)},
        {"rowid": 7, "a": _f32([0.7] * 8)},
        {"rowid": 8, "a": _f32([0.8] * 8)},
    ]
    assert db.execute("select count(*) from vec_small").fetchone()[0] == 1000
    assert execute_all(
        db, "select rowid, * from vec_small order by rowid desc limit 8"
    ) == [
        {"rowid": 1000, "a": _f32([100.0] * 8)},
        {"rowid": 999, "a": _f32([99.9] * 8)},
        {"rowid": 998, "a": _f32([99.8] * 8)},
        {"rowid": 997, "a": _f32([99.7] * 8)},
        {"rowid": 996, "a": _f32([99.6] * 8)},
        {"rowid": 995, "a": _f32([99.5] * 8)},
        {"rowid": 994, "a": _f32([99.4] * 8)},
        {"rowid": 993, "a": _f32([99.3] * 8)},
    ]
    assert execute_all(
        db,
        """
              select rowid, a, distance
              from vec_small
              where a match ?
                and k = 9
              order by distance
            """,
        [_f32([50.0] * 8)],
    ) == [
        {
            "a": _f32([500 * 0.1] * 8),
            "distance": 0.0,
            "rowid": 500,
        },
        {
            "a": _f32([501 * 0.1] * 8),
            "distance": 0.2828384041786194,
            "rowid": 501,
        },
        {
            "a": _f32([499 * 0.1] * 8),
            "distance": 0.2828384041786194,
            "rowid": 499,
        },
        {
            "a": _f32([502 * 0.1] * 8),
            "distance": 0.5656875967979431,
            "rowid": 502,
        },
        {
            "a": _f32([498 * 0.1] * 8),
            "distance": 0.5656875967979431,
            "rowid": 498,
        },
        {
            "a": _f32([503 * 0.1] * 8),
            "distance": 0.8485260009765625,
            "rowid": 503,
        },
        {
            "a": _f32([497 * 0.1] * 8),
            "distance": 0.8485260009765625,
            "rowid": 497,
        },
        {
            "a": _f32([496 * 0.1] * 8),
            "distance": 1.1313751935958862,
            "rowid": 496,
        },
        {
            "a": _f32([504 * 0.1] * 8),
            "distance": 1.1313751935958862,
            "rowid": 504,
        },
    ]


def test_vec0_distance_metric():
    base = "('[1, 2]'), ('[3, 4]'), ('[5, 6]')"
    q = "[-1, -2]"

    db = connect(EXT_PATH)
    db.execute("create virtual table v1 using vec0( a float[2])")
    db.execute(f"insert into v1(a) values {base}")

    db.execute("create virtual table v2 using vec0( a float[2] distance_metric=l2)")
    db.execute(f"insert into v2(a) values {base}")

    db.execute("create virtual table v3 using vec0( a float[2] distance_metric=l1)")
    db.execute(f"insert into v3(a) values {base}")

    db.execute("create virtual table v4 using vec0( a float[2] distance_metric=cosine)")
    db.execute(f"insert into v4(a) values {base}")

    # default (L2)
    assert execute_all(
        db, "select rowid, distance from v1 where a match ? and k = 3", [q]
    ) == [
        {"rowid": 1, "distance": 4.4721360206604},
        {"rowid": 2, "distance": 7.211102485656738},
        {"rowid": 3, "distance": 10.0},
    ]

    # l2
    assert execute_all(
        db, "select rowid, distance from v2 where a match ? and k = 3", [q]
    ) == [
        {"rowid": 1, "distance": 4.4721360206604},
        {"rowid": 2, "distance": 7.211102485656738},
        {"rowid": 3, "distance": 10.0},
    ]
    # l1
    assert execute_all(
        db, "select rowid, distance from v3 where a match ? and k = 3", [q]
    ) == [
        {"rowid": 1, "distance": 6},
        {"rowid": 2, "distance": 10},
        {"rowid": 3, "distance": 14},
    ]
    # consine
    assert execute_all(
        db, "select rowid, distance from v4 where a match ? and k = 3", [q]
    ) == [
        {"rowid": 3, "distance": 1.9734171628952026},
        {"rowid": 2, "distance": 1.9838699102401733},
        {"rowid": 1, "distance": 2},
    ]


def test_vec0_column_option_malformed_value():
    # vec0_parse_vector_column's "option value" guard used to be:
    #   if (rc != VEC0_TOKEN_RESULT_SOME && token.token_type != TOKEN_TYPE_IDENTIFIER)
    # With && instead of ||, hitting EOF right after "distance_metric=" left
    # `token` uninitialised and the guard could spuriously not fire, falling
    # through to use token.start/token.end (uninitialised) as the option value.
    # Fixed to || so any non-identifier token (including EOF, where rc !=
    # VEC0_TOKEN_RESULT_SOME) deterministically rejects the column definition.
    with pytest.raises(sqlite3.DatabaseError):
        db.execute("create virtual table t using vec0(a float[2] distance_metric=)")


def test_vec0_cosine_extreme_magnitudes():
    # tiny or huge nonzero vectors used to get +-Inf, NaN or wrong cosine
    # distances, which ranked them ahead of (or behind) the true nearest
    # neighbors
    # https://github.com/asg017/sqlite-vec/issues/324
    db = connect(EXT_PATH)
    db.execute("create virtual table v using vec0(a float[2] distance_metric=cosine)")
    db.executemany(
        "insert into v(rowid, a) values (?, ?)",
        [
            (1, _f32([0.9, 0.1])),
            (2, _f32([1e-25, 0])),
            (3, _f32([1e-25, 1e-25])),
            (4, _f32([-1e-25, 0])),
            (5, _f32([1e-30, 0])),
            (6, _f32([3e38, 3e38])),
        ],
    )

    expected = [
        {"rowid": 2, "distance": 0.0},
        {"rowid": 5, "distance": 0.0},
        {"rowid": 1, "distance": 0.006116265896707773},
        {"rowid": 3, "distance": 0.2928932309150696},
        {"rowid": 6, "distance": 0.2928932309150696},
        {"rowid": 4, "distance": 2.0},
    ]
    for query in ([1, 0], [1e-25, 0], [3e38, 0]):
        rows = execute_all(
            db,
            "select rowid, distance from v where a match ? and k = 6",
            [_f32(query)],
        )
        # the order of equidistant rows is unspecified
        assert sorted(rows, key=lambda r: (r["distance"], r["rowid"])) == expected
        assert [r["distance"] for r in rows] == [r["distance"] for r in expected]


def test_vec0_vacuum():
    db = connect(EXT_PATH)
    db.execute("create virtual table vec_t using vec0(a float[1]);")
    db.execute("begin")
    db.execute("insert into vec_t(a) values (X'AABBCCDD')")
    db.commit()
    db.execute("vacuum")


def rowids_value(buffer: bytearray) -> List[int]:
    assert (len(buffer) % 8) == 0
    n = int(len(buffer) / 8)
    return list(struct.unpack_from(f"<{n}q", buffer))


import numpy.typing as npt


def cosine_similarity(
    vec: npt.NDArray[np.float32], mat: npt.NDArray[np.float32], do_norm: bool = True
) -> npt.NDArray[np.float32]:
    sim = vec @ mat.T
    if do_norm:
        sim /= np.linalg.norm(vec) * np.linalg.norm(mat, axis=1)
    return sim


def topk(
    vec: npt.NDArray[np.float32],
    mat: npt.NDArray[np.float32],
    k: int = 5,
    do_norm: bool = True,
) -> tuple[npt.NDArray[np.int32], npt.NDArray[np.float32]]:
    sim = cosine_similarity(vec, mat, do_norm=do_norm)
    # Rather than sorting all similarities and taking the top K, it's faster to
    # argpartition and then just sort the top K.
    # The difference is O(N logN) vs O(N + k logk)
    indices = np.argpartition(-sim, kth=k)[:k]
    top_indices = np.argsort(-sim[indices])
    return indices[top_indices], sim[top_indices]


def test_stress1():
    np.random.seed(1234)
    data = np.random.uniform(-1.0, 1.0, (8000, 128)).astype(np.float32)
    db.execute("drop table if exists vec_stress1")
    db.execute(
        "create virtual table vec_stress1 using vec0( a float[128] distance_metric=cosine)"
    )
    with db:
        for idx, row in enumerate(data):
            db.execute("insert into vec_stress1 values (?, ?)", [idx, row])
    queries = np.random.uniform(-1.0, 1.0, (100, 128)).astype(np.float32)
    for q in queries:
        ids, distances = topk(q, data, k=10)
        rows = db.execute(
            """
              select rowid, distance
              from vec_stress1
              where a match ? and k = ?
              order by distance
             """,
            [q, 10],
        ).fetchall()
        assert len(ids) == 10
        assert len(rows) == 10
        vec_ids = [row[0] for row in rows]
        assert ids.tolist() == vec_ids


@pytest.mark.skip(reason="slow")
def test_stress():
    db.execute("create virtual table vec_t1 using vec0( a float[1536])")

    def rand_vec(n):
        return struct.pack("%sf" % n, *list(map(lambda x: random(), range(n))))

    for i in range(1025):
        db.execute("insert into vec_t1(a) values (?)", [rand_vec(1536)])
    rows = db.execute("select validity, rowids from vec_t1_chunks").fetchall()
    assert len(rows) == 2

    assert len(rows[0]["validity"]) == 1024 / CHAR_BIT
    assert len(rows[0]["rowids"]) == 1024 * CHAR_BIT
    assert rows[0]["validity"] == bitmap_full(1024)
    assert rowids_value(rows[0]["rowids"]) == [x + 1 for x in range(1024)]

    assert len(rows[1]["validity"]) == 1024 / CHAR_BIT
    assert len(rows[1]["rowids"]) == 1024 * CHAR_BIT
    assert rows[1]["validity"] == bytes([0b0000_0001]) + bitmap_zerod(1024)[1:]
    assert rowids_value(rows[1]["rowids"])[0] == 1025


def test_coverage():
    current_module = inspect.getmodule(inspect.currentframe())
    test_methods = [
        member[0]
        for member in inspect.getmembers(current_module)
        if member[0].startswith("test_")
    ]
    funcs_with_tests = set([x.replace("test_", "", 1) for x in test_methods])
    for func in [*FUNCTIONS, *MODULES]:
        assert func in funcs_with_tests, f"{func} is not tested"


def _one(sql, *args):
    return db.execute(sql, args).fetchone()[0]


def _f32_pack(v):
    return struct.pack("%sf" % len(v), *v)


def test_vec_distance_dot():
    assert _one("select vec_distance_dot('[1,2,3]', '[4,5,6]')") == -32.0
    # NEON path (>=16 dims) plus scalar tail
    import random as _random

    rng = _random.Random(0)
    a = [rng.uniform(-1, 1) for _ in range(37)]
    b = [rng.uniform(-1, 1) for _ in range(37)]
    got = _one("select vec_distance_dot(?, ?)", _f32_pack(a), _f32_pack(b))
    assert got == pytest.approx(-sum(x * y for x, y in zip(a, b)), rel=1e-5)
    assert _one("select vec_distance_dot(vec_int8('[1,2]'), vec_int8('[3,-4]'))") == 5.0
    with pytest.raises(sqlite3.OperationalError, match="bitvectors"):
        _one("select vec_distance_dot(vec_bit(X'FF'), vec_bit(X'0F'))")


def test_vec_distance_jaccard():
    # 0b11110000 vs 0b00110011: inter 2, union 6
    assert _one("select vec_distance_jaccard(vec_bit(X'F0'), vec_bit(X'33'))") == pytest.approx(1 - 2 / 6)
    assert _one("select vec_distance_jaccard(vec_bit(X'00'), vec_bit(X'00'))") == 0.0
    with pytest.raises(sqlite3.OperationalError, match="bitvectors"):
        _one("select vec_distance_jaccard('[1]', '[1]')")


def test_vec_concat():
    assert _one("select vec_to_json(vec_concat('[1,2]', '[3]'))") == "[1.000000,2.000000,3.000000]"
    assert _one("select vec_type(vec_concat(vec_int8('[1]'), vec_int8('[2]')))") == "int8"
    assert _one("select vec_length(vec_concat(vec_bit(X'FF'), vec_bit(X'00')))") == 16
    with pytest.raises(sqlite3.OperationalError, match="different types"):
        _one("select vec_concat('[1]', vec_int8('[1]'))")


def test_vec_sparse():
    assert _one("select vec_sparse_to_json(vec_sparse('{\"7\": 2, \"3\": 0.5, \"9\": 0}'))") == '{"3":0.5,"7":2.0}'
    # dense input keeps nonzero elements with their positions
    assert _one("select vec_sparse_to_json(vec_sparse('[0, 1.5, 0, -2]'))") == '{"1":1.5,"3":-2.0}'
    assert _one("select length(vec_sparse('{}'))") == 0
    for bad in ['{"-1": 1}', '{"a": 1}', '{"1": 1, "1": 2}', '{"1" 1}']:
        with pytest.raises(sqlite3.OperationalError):
            _one("select vec_sparse(?)", bad)


def test_vec_sparse_to_json():
    assert _one("select vec_sparse_to_json(vec_sparse('{\"4294967295\": 1}'))") == '{"4294967295":1.0}'
    with pytest.raises(sqlite3.OperationalError, match="malformed"):
        _one("select vec_sparse_to_json(X'0102')")


def test_vec_sparse_distance_dot():
    a = "vec_sparse('{\"1\": 2, \"5\": 3, \"9\": 1}')"
    b = "vec_sparse('{\"5\": 4, \"9\": -1, \"12\": 7}')"
    assert _one(f"select vec_sparse_distance_dot({a}, {b})") == -11.0
    assert _one(f"select vec_sparse_distance_dot({a}, vec_sparse('{{}}'))") == 0.0


def test_vec_sparse_distance_cosine():
    a = "vec_sparse('{\"1\": 1, \"2\": 1}')"
    assert _one(f"select vec_sparse_distance_cosine({a}, {a})") == pytest.approx(0.0)
    assert _one(f"select vec_sparse_distance_cosine({a}, vec_sparse('{{\"3\": 1}}'))") == pytest.approx(1.0)
    assert _one(f"select vec_sparse_distance_cosine({a}, vec_sparse('{{}}'))") is None


def test_vec_file_each(tmp_path):
    path = str(tmp_path / "data.fvecs")
    with open(path, "wb") as f:
        for v in ([1.0, 2.0], [3.0, 4.0]):
            f.write(struct.pack("<i", len(v)))
            f.write(struct.pack("<2f", *v))
    rows = db.execute(
        "select rowid, vec_to_json(vector) from vec_file_each(?)", [path]
    ).fetchall()
    assert [tuple(r) for r in rows] == [
        (0, "[1.000000,2.000000]"),
        (1, "[3.000000,4.000000]"),
    ]


def test_vec_sparse_each():
    rows = db.execute(
        "select idx, value from vec_sparse_each(vec_sparse('{\"10\": 0.25, \"2\": 4}'))"
    ).fetchall()
    assert [tuple(r) for r in rows] == [(2, 4.0), (10, 0.25)]
    # an inverted index over sparse vectors is a plain SQLite table
    d = connect(EXT_PATH)
    d.execute("create table docs(id integer primary key, sv blob)")
    d.executemany("insert into docs values (?, vec_sparse(?))",
                  [(1, '{"1": 1, "2": 1}'), (2, '{"2": 3}'), (3, '{"7": 5}')])
    d.execute("create table postings(term, doc, w, primary key (term, doc)) without rowid")
    d.execute("insert into postings select e.idx, docs.id, e.value from docs, vec_sparse_each(docs.sv) e")
    got = d.execute("""
      select p.doc, sum(p.w * q.value) as score
      from vec_sparse_each(vec_sparse('{"2": 1, "7": 0.1}')) q
      join postings p on p.term = q.idx
      group by p.doc order by score desc
    """).fetchall()
    assert [tuple(r) for r in got] == [(2, 3.0), (1, 1.0), (3, pytest.approx(0.5))]


def test_vec_rrf():
    assert _one("select vec_rrf(1, 1)") == pytest.approx(2 / 61)
    assert _one("select vec_rrf(1, null)") == pytest.approx(1 / 61)
    assert _one("select vec_rrf()") == 0.0
    with pytest.raises(sqlite3.OperationalError, match="start at 1"):
        _one("select vec_rrf(0)")


def test_vec_rrf_fts5_hybrid():
    # FTS5 supplies BM25 ranking; vec_rrf fuses it with a vec0 KNN query
    d = connect(EXT_PATH)
    d.execute("create virtual table fts_docs using fts5(body)")
    d.execute("create virtual table vec_docs using vec0(embedding float[2])")
    docs = {
        1: ("apple pie recipe", "[1, 0]"),
        2: ("apple apple orchard", "[0, 1]"),
        3: ("banana bread", "[0.9, 0.1]"),
        4: ("cherry tart", "[-1, 0]"),
    }
    for rowid, (body, emb) in docs.items():
        d.execute("insert into fts_docs(rowid, body) values (?, ?)", [rowid, body])
        d.execute("insert into vec_docs(rowid, embedding) values (?, ?)", [rowid, emb])
    got = d.execute("""
      with knn as (
        select rowid, row_number() over (order by distance) as r
        from vec_docs where embedding match '[1, 0]' and k = 3
      ),
      fts as (
        select rowid, row_number() over (order by rank) as r
        from fts_docs where fts_docs match 'apple' limit 3
      )
      select coalesce(knn.rowid, fts.rowid) as rowid, vec_rrf(knn.r, fts.r) as score
      from knn full outer join fts on knn.rowid = fts.rowid
      order by score desc, rowid
    """).fetchall()
    # knn ranks: 1, 3, 2; fts (bm25) ranks: 2, 1
    assert [r[0] for r in got] == [1, 2, 3]
    assert got[0][1] == pytest.approx(1 / 61 + 1 / 62)
    assert got[1][1] == pytest.approx(1 / 63 + 1 / 61)
    assert got[2][1] == pytest.approx(1 / 62)
    # weighted RRF needs no new function: weight each term in SQL
    w = d.execute("""
      with knn as (select rowid, row_number() over (order by distance) as r
                   from vec_docs where embedding match '[1, 0]' and k = 3)
      select rowid, 0.3 / (60 + r) from knn where rowid = 1
    """).fetchone()
    assert w[1] == pytest.approx(0.3 / 61)


def test_vec_rrf_scoped_hybrid_recipe():
    d = connect(EXT_PATH)
    d.executescript("""
      create table doc_scope(id integer primary key, tenant text, valid_from integer,
                             valid_to integer, invalidated_at integer, source_id text);
      create virtual table vec_docs using vec0(embedding float[2]);
      create virtual table fts_docs using fts5(body);
    """)
    rows = [
        (1, "other", 0, None, None, "episode:other", "[0,0]"),
        (2, "ours", 0, None, 90, "episode:invalidated", "[0.1,0]"),
        (3, "ours", 0, 100, None, "episode:expired", "[0.2,0]"),
        (4, "ours", 110, None, None, "episode:future", "[0.3,0]"),
        (5, "ours", 0, 101, None, "episode:valid-a", "[2,0]"),
        (6, "ours", 100, None, None, "episode:valid-b", "[3,0]"),
    ]
    for row in rows:
        d.execute("insert into doc_scope values (?,?,?,?,?,?)", row[:6])
        d.execute("insert into vec_docs(rowid,embedding) values (?,?)", [row[0], row[6]])
        d.execute("insert into fts_docs(rowid,body) values (?, 'deploy procedure')", [row[0]])
    # Scoped hybrid query (see Wiki Hybrid-Search-Guide) verified so
    # eligibility and branch limits cannot drift.
    sql = """
with eligible as materialized (
  select id from doc_scope
  where tenant = :tenant and invalidated_at is null
    and valid_from <= :as_of
    and (valid_to is null or valid_to > :as_of)
),
knn as (
  select rowid, distance, row_number() over (order by distance) as r
  from vec_docs
  where embedding match :q_vec and k = :branch_limit
    and rowid in (select id from eligible)
),
fts as (
  select rowid, row_number() over (order by rank, rowid) as r
  from fts_docs
  where fts_docs match :q_text
    and exists (select 1 from eligible where eligible.id = fts_docs.rowid)
  order by rank, rowid limit :branch_limit
)
select coalesce(knn.rowid, fts.rowid) as id,
       vec_rrf(knn.r, fts.r) as score,
       knn.r as vector_rank, fts.r as keyword_rank,
       knn.distance as vector_distance, scope.source_id
from knn full outer join fts on knn.rowid = fts.rowid
join doc_scope scope on scope.id = coalesce(knn.rowid, fts.rowid)
order by score desc, id
limit 10;
"""
    params = dict(tenant="ours", as_of=100, q_vec="[0,0]", q_text="deploy", branch_limit=2)
    result = d.execute(sql, params).fetchall()
    assert [r[0] for r in result] == [5, 6]
    assert [r[1] for r in result] == pytest.approx([2 / 61, 2 / 62])
    assert [tuple(r[2:]) for r in result] == [
        (1, 1, 2.0, "episode:valid-a"), (2, 2, 3.0, "episode:valid-b")]
    assert [r[0] for r in d.execute(sql, dict(params, as_of=101))] == [6]
    # Global top-2 is occupied by ineligible rows in both branches.
    late = d.execute("""
      with knn as materialized (
        select rowid from vec_docs where embedding match :q_vec and k=:branch_limit
      ), fts as materialized (
        select rowid from fts_docs where fts_docs match :q_text
        order by rank,rowid limit :branch_limit
      ), candidates as (select rowid from knn union select rowid from fts)
      select c.rowid from candidates c join doc_scope s on s.id=c.rowid
      where s.tenant=:tenant and s.invalidated_at is null and s.valid_from<=:as_of
        and (s.valid_to is null or s.valid_to>:as_of)
    """, params).fetchall()
    assert late == []
    d.execute("savepoint invalidate")
    d.execute("update doc_scope set invalidated_at=100 where id=5")
    assert [r[0] for r in d.execute(sql, params)] == [6]
    d.execute("rollback to invalidate")
    d.execute("release invalidate")
    assert [r[0] for r in d.execute(sql, params)] == [5, 6]
    d.execute("update fts_docs set body='other text' where rowid=6")
    vector_only = d.execute(sql, params).fetchall()[1]
    assert tuple(vector_only[2:]) == (2, None, 3.0, "episode:valid-b")
    assert vector_only[1] == pytest.approx(1 / 62)

    # A keyword-only candidate keeps its rank, NULL distance and source provenance.
    d.execute("insert into doc_scope values (7,'ours',0,null,null,'episode:keyword-only')")
    d.execute("insert into vec_docs(rowid,embedding) values (7,'[99,0]')")
    d.execute("insert into fts_docs(rowid,body) values (7,'deploy procedure')")
    result = d.execute(sql, params).fetchall()
    assert [r[0] for r in result] == [5, 6, 7]
    assert tuple(result[2][2:]) == (None, 2, None, "episode:keyword-only")
    assert result[2][1] == pytest.approx(1 / 62)
    assert d.execute(sql, dict(params, tenant="absent")).fetchall() == []



if __name__ == "__main__":
    unittest.main()


def test_graph_bfs():
    db.execute("create temp table graph_smoke(src, dst)")
    db.execute("insert into graph_smoke values (1, 2), (2, 3)")
    rows = db.execute("select node, depth from graph_bfs('graph_smoke', 'src', 'dst', 1)").fetchall()
    assert [tuple(r) for r in rows] == [(1, 0), (2, 1), (3, 2)]
    db.execute("drop table graph_smoke")


def test_graph_shortest_path():
    db.execute("create temp table graph_smoke(src, dst)")
    db.execute("insert into graph_smoke values (1, 2), (2, 3), (1, 3)")
    rows = db.execute("select step, node from graph_shortest_path('graph_smoke', 'src', 'dst', 1, 3)").fetchall()
    assert [tuple(r) for r in rows] == [(0, 1), (1, 3)]
    db.execute("drop table graph_smoke")


def test_graph_cache_bytes():
    db = sqlite3.connect(":memory:")
    db.enable_load_extension(True)
    db.load_extension(EXT_PATH)
    assert db.execute("select graph_cache_bytes()").fetchone() == (0,)
