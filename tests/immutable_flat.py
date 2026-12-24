"""Exercise the public opt-in Python binding with an exact-flat loadable build."""

from dataclasses import replace
import hashlib
import math
import os
from pathlib import Path
import sqlite3
import struct
import subprocess
import sys
import tempfile
from unittest.mock import patch

from sqlite_vec.immutable_flat import (
    AdmissionError, Generation, ImmutableFlat, canonical_rows_sha256,
)

EXTENSION = Path(sys.argv[1]).resolve()


def blob(value):
    return struct.pack("<f", value)


OLD = [(-9, blob(5)), (-7, blob(1)), (-1, blob(1)), (5, blob(4))]
NEW = OLD + [(6, blob(1)), (9, blob(8))]


def generation(serial, rows):
    return Generation("test", serial, serial, hashlib.sha256(b"source").hexdigest(),
                      "float32", 1, canonical_rows_sha256(rows, 1))


FIRST, SECOND = generation(1, OLD), generation(2, NEW)


def setup(root):
    images = root / "images"
    images.mkdir(exist_ok=True)
    authority = root / "authority"
    authority.mkdir(exist_ok=True)
    return ImmutableFlat(authority / "current.db", images, EXTENSION)


def denied(call, *args, **kwargs):
    try:
        call(*args, **kwargs)
    except AdmissionError:
        return
    raise AssertionError("expected admission failure")


def child(root, point):
    index = setup(root)
    if point == "before_stage":
        def before_stage(*args):
            os._exit(29)
        index._store = before_stage
    elif point == "partial_image":
        def interrupt(image, receipt):
            with (index.images / ".interrupted").open("wb") as stream:
                stream.write(image[:len(image) // 2])
                stream.flush()
                os.fsync(stream.fileno())
            os._exit(29)
        index._store = interrupt
    original = index._commit

    def commit(*args):
        if point == "after_image":
            os._exit(29)
        original(*args)
        if point == "after_commit":
            os._exit(29)

    index._commit = commit
    real_connect = sqlite3.connect

    def connect(*args, **kwargs):
        db = real_connect(*args, **kwargs)
        if point == "before_commit":
            db.set_trace_callback(lambda sql: os._exit(29) if sql == "COMMIT" else None)
        return db

    with patch("sqlite3.connect", connect):
        index.publish(SECOND, NEW, previous=FIRST, reuse=True)
    raise AssertionError("child did not exit")


def crash(root, point):
    index = setup(root)
    index.publish(FIRST, OLD)
    assert subprocess.run([sys.executable, __file__, str(EXTENSION), str(root), point],
                          timeout=20).returncode == 29
    if point != "after_commit":
        denied(index.search, SECOND, blob(1))
        assert index.search(FIRST, blob(1), k=1)[0][0] == -7
        index.publish(SECOND, NEW, previous=FIRST, reuse=True)
    assert index.search(SECOND, blob(1), k=3) == [(-7, 0, 1), (-1, 0, 2), (6, 0, 3)]


def faults(root):
    index = setup(root)
    denied(index.search, FIRST, blob(1))
    denied(index.publish, FIRST, OLD[:-1])
    denied(index.publish, FIRST, list(reversed(OLD)))
    index.publish(FIRST, OLD)
    old_authority = index.authority.read_bytes()
    denied(index.publish, SECOND, NEW)
    changed = [(-9, blob(6)), *NEW[1:]]
    denied(index.publish, generation(2, changed), changed, previous=FIRST, reuse=True)

    original = index._search

    def advance(*args):
        setup(root).publish(SECOND, NEW, previous=FIRST, reuse=True)
        return original(*args)

    with patch.object(index, "_search", advance):
        denied(index.search, FIRST, blob(1))
    denied(index.publish, FIRST, OLD, previous=SECOND)
    denied(index.search, replace(SECOND, source_sha256="a" * 64), blob(1))
    denied(index.search, FIRST, blob(1))
    denied(index.search, SECOND, blob(math.nan))
    denied(index.search, SECOND, blob(1), k=0)
    denied(index.search, SECOND, blob(1), rowids=[True])
    assert index.search(SECOND, blob(1), rowids=[]) == []
    assert index.search(SECOND, blob(1), rowids=[6, 6, 99]) == [(6, 0, 1)]

    selected = index._image_path(index._head())
    verified = selected.read_bytes()
    selected.write_bytes(verified[:-1])
    denied(index.search, SECOND, blob(1))
    selected.write_bytes(verified)

    def replace_image(*args):
        selected.write_bytes(b"bad")
        return original(*args)

    with patch.object(index, "_search", replace_image):
        assert index.search(SECOND, blob(1), k=1) == [(-7, 0, 1)]
    denied(index.search, SECOND, blob(1))
    selected.write_bytes(verified)

    index.authority.write_bytes(old_authority)
    denied(index.search, SECOND, blob(1))
    assert index.search(FIRST, blob(1), k=1) == [(-7, 0, 1)]
    rebuilt = generation(2, changed)
    index.publish(rebuilt, changed, previous=FIRST)
    assert index.search(rebuilt, blob(6), k=1) == [(-9, 0, 1)]


if __name__ == "__main__":
    if len(sys.argv) == 4:
        child(Path(sys.argv[2]), sys.argv[3])
    else:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "faults").mkdir()
            faults(root / "faults")
            for point in ("before_stage", "partial_image", "after_image", "before_commit", "after_commit"):
                case = root / point
                case.mkdir()
                crash(case, point)
        print("Immutable flat admission, ranking and publication recovery passed")
