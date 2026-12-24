"""Verified, opt-in immutable flat retrieval with a separate SQLite authority."""

from __future__ import annotations

from contextlib import closing, contextmanager
from dataclasses import asdict, dataclass
import hashlib
import json
import math
import os
from pathlib import Path
import sqlite3
import struct
import sys
import tempfile


_SCAN = "SELECT rowid, v FROM flat ORDER BY rowid"
_QUERY = (
    "SELECT rowid, distance, exact_rank FROM flat "
    "WHERE v MATCH ? AND exact_k = ? AND rowid IN (SELECT value FROM json_each(?)) "
    "ORDER BY exact_rank"
)
_QUERY_ALL = (
    "SELECT rowid, distance, exact_rank FROM flat "
    "WHERE v MATCH ? AND exact_k = ? ORDER BY exact_rank"
)
_MAX_IMAGE = 64 * 1024 * 1024
_MAX_MASK = 100_000


class AdmissionError(ValueError):
    """Publication or retrieval could not verify the requested generation."""


def _int(value, low, high):
    return type(value) is int and low <= value <= high


def _digest(data):
    return hashlib.sha256(data).hexdigest()


def _is_digest(value):
    return isinstance(value, str) and len(value) == 64 and all(
        char in "0123456789abcdef" for char in value
    )


def _json(value):
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode("ascii")


@dataclass(frozen=True)
class Generation:
    """Expected source, encoding and rows for one publication."""

    scope: str
    serial: int
    cutoff: int
    source_sha256: str
    model: str
    dimension: int
    rows_sha256: str

    def __post_init__(self):
        if any(not isinstance(value, str) or not 0 < len(value) <= 256
               for value in (self.scope, self.model)):
            raise AdmissionError("invalid scope or model")
        if not _int(self.serial, 1, 2**63 - 1) or not _int(self.cutoff, 0, 2**63 - 1):
            raise AdmissionError("invalid serial or cutoff")
        if not _int(self.dimension, 1, 4096):
            raise AdmissionError("invalid dimension")
        if not all(map(_is_digest, (self.source_sha256, self.rows_sha256))):
            raise AdmissionError("invalid generation digest")


def _vector(value, dimension):
    if (type(value) is not bytes or len(value) != 4 * dimension
            or not all(math.isfinite(v) for (v,) in struct.iter_unpack("<f", value))):
        raise AdmissionError("expected a finite little-endian float32 vector")


def _row_hash(rows, dimension):
    digest = hashlib.sha256()
    digest.update(struct.pack("<I", dimension))
    prior = None
    for rowid, vector in rows:
        if not _int(rowid, -(2**63), 2**63 - 1) or (prior is not None and rowid <= prior):
            raise AdmissionError("rowids must be unique, increasing signed 64-bit integers")
        _vector(vector, dimension)
        digest.update(struct.pack("<q", rowid))
        digest.update(vector)
        prior = rowid
    return digest.hexdigest()


def canonical_rows_sha256(rows, dimension):
    """Hash independently verified canonical rows in increasing rowid order."""
    if not _int(dimension, 1, 4096):
        raise AdmissionError("invalid dimension")
    return _row_hash(rows, dimension)


@dataclass(frozen=True)
class _Receipt:
    generation: Generation
    image_sha256: str
    extension_sha256: str
    sqlite_source_id: str
    route_sha256: str

    def encode(self):
        return _json({"version": 1, **asdict(self)})

    @classmethod
    def decode(cls, data):
        try:
            value = json.loads(data)
            version = value.pop("version")
            if type(version) is not int or version != 1:
                raise AdmissionError("unsupported authority version")
            generation = Generation(**value.pop("generation"))
            receipt = cls(generation, **value)
            if not all(map(_is_digest, (receipt.image_sha256, receipt.extension_sha256,
                                        receipt.route_sha256))):
                raise AdmissionError("invalid authority digest")
            if not isinstance(receipt.sqlite_source_id, str):
                raise AdmissionError("invalid authority runtime")
            return receipt
        except (ValueError, TypeError, KeyError, AttributeError) as error:
            raise AdmissionError("invalid authority record") from error


def _current(db):
    row = db.execute("SELECT receipt FROM current_generation WHERE id=1").fetchone()
    return _Receipt.decode(row[0]) if row else None


def _sync_directory(path):
    fd = os.open(path, os.O_RDONLY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


class ImmutableFlat:
    """Publisher and reader for one scope, with separately provisioned paths."""

    def __init__(self, authority, images, extension):
        if os.name != "posix" or sys.byteorder != "little":
            raise AdmissionError("immutable flat requires a little-endian POSIX host")
        self.authority = Path(authority).resolve()
        self.images = Path(images).resolve()
        self.extension = Path(extension).resolve()
        if self.authority.is_relative_to(self.images):
            raise AdmissionError("authority must be outside the image directory")
        self.route = _digest(_json([_QUERY, _QUERY_ALL, _SCAN]))

    @contextmanager
    def _connection(self):
        with closing(sqlite3.connect(":memory:")) as db:
            if not hasattr(db, "deserialize") or not hasattr(db, "enable_load_extension"):
                raise AdmissionError("SQLite deserialize and extension loading are required")
            identity = _digest(self.extension.read_bytes())
            db.enable_load_extension(True)
            try:
                db.load_extension(str(self.extension))
            finally:
                db.enable_load_extension(False)
            if _digest(self.extension.read_bytes()) != identity:
                raise AdmissionError("extension changed while loading")
            yield db, identity, db.execute("SELECT sqlite_source_id()").fetchone()[0]

    def _head(self):
        with closing(sqlite3.connect(self.authority.as_uri() + "?mode=ro", uri=True)) as db:
            value = _current(db)
        if value is None:
            raise AdmissionError("generation authority is empty")
        return value

    def _image_path(self, receipt):
        return self.images / (receipt.image_sha256 + ".db")

    def _restore(self, db, receipt, extension, runtime):
        if (receipt.extension_sha256, receipt.sqlite_source_id, receipt.route_sha256) != (
            extension, runtime, self.route
        ):
            raise AdmissionError("generation runtime or route mismatch")
        with self._image_path(receipt).open("rb") as stream:
            image = stream.read(_MAX_IMAGE + 1)
        if len(image) > _MAX_IMAGE or _digest(image) != receipt.image_sha256:
            raise AdmissionError("generation image failed verification")
        db.deserialize(image)
        generation = receipt.generation
        if _row_hash(db.execute(_SCAN), generation.dimension) != generation.rows_sha256:
            raise AdmissionError("generation rows failed verification")

    def _store(self, image, receipt):
        if len(image) > _MAX_IMAGE:
            raise AdmissionError("generation image exceeds 64 MiB")
        path = None
        try:
            with tempfile.NamedTemporaryFile(dir=self.images, prefix=".generation-", delete=False) as f:
                path = Path(f.name)
                f.write(image)
                f.flush()
                os.fsync(f.fileno())
            os.replace(path, self._image_path(receipt))
            _sync_directory(self.images)
        finally:
            if path is not None:
                path.unlink(missing_ok=True)

    @staticmethod
    def _write_authority(path, previous, receipt):
        with closing(sqlite3.connect(path.as_uri() + "?mode=rw", uri=True)) as db, db:
            db.execute("PRAGMA synchronous=FULL")
            db.execute("BEGIN IMMEDIATE")
            if previous is None:
                db.execute(
                    "CREATE TABLE current_generation"
                    "(id INTEGER PRIMARY KEY CHECK(id=1), receipt BLOB NOT NULL)"
                )
            if _current(db) != previous:
                raise AdmissionError("generation authority changed during publication")
            db.execute("INSERT OR REPLACE INTO current_generation VALUES(1,?)", (receipt.encode(),))

    def _commit(self, previous, receipt):
        if previous is None:
            # An interrupted first publication never leaves an empty authority
            # at the live name. The hard link is an atomic create-if-absent.
            with tempfile.NamedTemporaryFile(dir=self.authority.parent, prefix=".authority-") as f:
                self._write_authority(Path(f.name), previous, receipt)
                os.link(f.name, self.authority)
        else:
            self._write_authority(self.authority, previous, receipt)
        _sync_directory(self.authority.parent)

    def publish(self, generation, rows, *, previous=None, reuse=False):
        """Publish canonical rows using an operator supplied generation and compare-and-set.

        Return the image digest. Reuse requires an unchanged, verified prefix.
        Explicit full rebuilds may revise history.
        """
        try:
            return self._publish(generation, list(rows), previous, reuse)
        except (OSError, sqlite3.Error) as error:
            raise AdmissionError("could not publish verified flat generation") from error

    def _publication_head(self, generation, previous):
        current = self._head() if self.authority.exists() else None
        if (current.generation if current else None) != previous:
            raise AdmissionError("generation authority does not match expected previous generation")
        if previous and (generation.scope != previous.scope or generation.serial <= previous.serial
                         or generation.cutoff < previous.cutoff):
            raise AdmissionError("publication must advance the current scope")
        return current

    def _prefix_suffix(self, db, current, generation, extension, runtime, rows):
        if current is None or (generation.dimension, generation.model) != (
            current.generation.dimension, current.generation.model
        ):
            raise AdmissionError("reuse requires a previous generation with the same encoding")
        self._restore(db, current, extension, runtime)
        old_rows = db.execute(_SCAN).fetchall()
        if rows[:len(old_rows)] != old_rows:
            raise AdmissionError("published rows are not an unchanged prefix")
        return rows[len(old_rows):]

    def _publish(self, generation, rows, previous, reuse):
        if _row_hash(rows, generation.dimension) != generation.rows_sha256:
            raise AdmissionError("input rows differ from independently expected rows")
        current = self._publication_head(generation, previous)
        with self._connection() as (db, extension, runtime):
            if reuse:
                suffix = self._prefix_suffix(db, current, generation, extension, runtime, rows)
            else:
                db.execute(f"CREATE VIRTUAL TABLE flat USING vec0(v float[{generation.dimension}])")
                suffix = rows
            with db:
                db.executemany("INSERT INTO flat(rowid,v) VALUES (?,?)", suffix)
            self._search(db, bytes(generation.dimension * 4), 1, None)
            if _row_hash(db.execute(_SCAN), generation.dimension) != generation.rows_sha256:
                raise AdmissionError("built rows differ from expected rows")
            image = db.serialize()
        receipt = _Receipt(generation, _digest(image), extension, runtime, self.route)
        self._store(image, receipt)
        self._commit(current, receipt)
        return receipt.image_sha256

    @staticmethod
    def _search(db, vector, k, rowids):
        if rowids is None:
            return db.execute(_QUERY_ALL, (vector, k)).fetchall()
        return db.execute(_QUERY, (vector, k, _json(rowids).decode("ascii"))).fetchall()

    def search(self, generation, vector, *, k=5, rowids=None):
        """Return complete ranked (rowid, distance, exact_rank) tuples or raise."""
        _vector(vector, generation.dimension)
        if not _int(k, 1, 4096):
            raise AdmissionError("k must be in 1–4096")
        if rowids is not None:
            mask = []
            for rowid in rowids:
                if len(mask) >= _MAX_MASK or not _int(rowid, -(2**63), 2**63 - 1):
                    raise AdmissionError("invalid or oversized rowid mask")
                mask.append(rowid)
            rowids = mask
        try:
            receipt = self._head()
            if receipt.generation != generation:
                raise AdmissionError("requested generation is unavailable")
            with self._connection() as (db, extension, runtime):
                self._restore(db, receipt, extension, runtime)
                result = self._search(db, vector, k, rowids)
            if self._head() != receipt:
                raise AdmissionError("generation authority changed during retrieval")
            return result
        except (OSError, sqlite3.Error) as error:
            raise AdmissionError("could not read verified flat generation") from error
