//! Exact retrieval from one independently approved immutable flat generation.

use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    fs::{self, File},
    io::{Read, Write},
    path::{Path, PathBuf},
};
use tempfile::NamedTempFile;

pub const MAX_DIMENSION: usize = 4096;
pub const MAX_MASK: usize = 100_000;
const MAX_IMAGE: usize = 64 * 1024 * 1024;
const MAX_RECEIPT: usize = 4096;
const VERSION: u8 = 2;
const SCAN: &str = "SELECT rowid,v FROM flat ORDER BY rowid";
const ALL: &str =
    "SELECT rowid,distance,exact_rank FROM flat WHERE v MATCH ? AND exact_k=? ORDER BY exact_rank";
const MASK: &str = "SELECT rowid,distance,exact_rank FROM flat WHERE v MATCH ? AND exact_k=?                    AND rowid IN (SELECT value FROM json_each(?)) ORDER BY exact_rank";

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("invalid immutable flat input: {0}")]
    Invalid(&'static str),
    #[error("immutable generation refused: {0}")]
    Refused(&'static str),
    #[error("immutable flat storage failed while {0}")]
    Storage(&'static str),
}
type Result<T> = std::result::Result<T, Error>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Generation {
    pub scope: String,
    pub serial: i64,
    pub cutoff: i64,
    pub source_sha256: String,
    pub model: String,
    pub dimension: usize,
    pub rows_sha256: String,
}

impl Generation {
    fn validate(&self) -> Result<()> {
        let label_ok = |s: &str| !s.is_empty() && s.len() <= 256;
        if !label_ok(&self.scope)
            || !label_ok(&self.model)
            || self.serial <= 0
            || self.cutoff < 0
            || !(1..=MAX_DIMENSION).contains(&self.dimension)
            || !is_digest(&self.source_sha256)
            || !is_digest(&self.rows_sha256)
        {
            return Err(Error::Invalid("invalid generation identity"));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Row {
    pub rowid: i64,
    pub vector: Vec<f32>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Search {
    pub generation: Generation,
    pub vector: Vec<f32>,
    #[serde(default = "default_k")]
    pub k: usize,
    pub rowids: Option<Vec<i64>>,
}

fn default_k() -> usize {
    5
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Hit {
    pub rowid: i64,
    pub distance: f64,
    pub exact_rank: i64,
}

#[derive(Debug, Serialize)]
pub struct Answer {
    pub generation: Generation,
    pub hits: Vec<Hit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Receipt {
    version: u8,
    pub generation: Generation,
    pub image_sha256: String,
    native_build: String,
    sqlite_source: String,
    route: String,
}

#[derive(Debug, Clone)]
pub struct Store {
    authority: PathBuf,
    images: PathBuf,
}

fn digest(bytes: &[u8]) -> String {
    format!("{:x}", Sha256::digest(bytes))
}

fn is_digest(s: &str) -> bool {
    s.len() == 64
        && s.bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn vector_bytes(vector: &[f32], dimension: usize) -> Result<Vec<u8>> {
    if vector.len() != dimension || vector.iter().any(|v| !v.is_finite()) {
        return Err(Error::Invalid(
            "expected a finite float32 vector of the declared dimension",
        ));
    }
    Ok(vector.iter().flat_map(|v| v.to_le_bytes()).collect())
}

fn start_hash(dimension: usize) -> Sha256 {
    let mut hash = Sha256::new();
    hash.update((dimension as u32).to_le_bytes());
    hash
}

/// Hash canonical rows supplied by the independent publisher, in signed rowid order.
pub fn canonical_rows_sha256(rows: &[Row], dimension: usize) -> Result<String> {
    Ok(prepare_rows(rows, dimension)?.0)
}

type BytesRow = (i64, Vec<u8>);

fn prepare_rows(rows: &[Row], dimension: usize) -> Result<(String, Vec<BytesRow>)> {
    if !(1..=MAX_DIMENSION).contains(&dimension)
        || rows.len() > MAX_IMAGE / (dimension * 4 + 8)
        || rows.windows(2).any(|pair| pair[0].rowid >= pair[1].rowid)
    {
        return Err(Error::Invalid("invalid dimension, row size or rowid order"));
    }
    let mut hash = start_hash(dimension);
    let mut out = Vec::with_capacity(rows.len());
    for row in rows {
        let vector = vector_bytes(&row.vector, dimension)?;
        hash.update(row.rowid.to_le_bytes());
        hash.update(&vector);
        out.push((row.rowid, vector));
    }
    Ok((format!("{:x}", hash.finalize()), out))
}

fn storage<T, E>(result: std::result::Result<T, E>, action: &'static str) -> Result<T> {
    result.map_err(|_| Error::Storage(action))
}

fn connection() -> Result<Connection> {
    let db = storage(Connection::open_in_memory(), "opening private SQLite")?;
    // The connection is live and the statically linked initializer accepts null extension pointers.
    let rc = unsafe {
        sqlite_vec::sqlite3_vec_init(
            db.handle().cast(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    if rc != rusqlite::ffi::SQLITE_OK {
        return Err(Error::Storage("registering exact-flat SQLite extension"));
    }
    Ok(db)
}

fn current(db: &Connection) -> Result<Option<Receipt>> {
    let bytes: Option<Vec<u8>> = storage(
        db.query_row(
            "SELECT CASE WHEN length(receipt)<=4096 THEN receipt END FROM current_generation WHERE id=1",
            [],
            |row| row.get(0),
        ).optional(),
        "reading authority",
    )?;
    bytes
        .map(|data| {
            if data.len() > MAX_RECEIPT {
                return Err(Error::Refused("authority record exceeds its size limit"));
            }
            let receipt: Receipt = serde_json::from_slice(&data)
                .map_err(|_| Error::Refused("invalid authority record"))?;
            if receipt.version != VERSION || !is_digest(&receipt.image_sha256) {
                return Err(Error::Refused("unsupported authority record"));
            }
            receipt.generation.validate()?;
            Ok(receipt)
        })
        .transpose()
}

fn source_id(db: &Connection) -> Result<String> {
    storage(
        db.query_row("SELECT sqlite_source_id()", [], |r| r.get(0)),
        "identifying SQLite",
    )
}

fn route_id() -> String {
    digest([ALL, MASK, SCAN].join("\n").as_bytes())
}

fn scan_rows(db: &Connection, mut visit: impl FnMut(i64, &[u8]) -> Result<()>) -> Result<()> {
    let mut stmt = storage(db.prepare(SCAN), "preparing canonical row scan")?;
    let mut cursor = storage(stmt.query([]), "reading canonical rows")?;
    while let Some(row) = storage(cursor.next(), "reading canonical row")? {
        let id = storage(row.get(0), "reading rowid")?;
        let vector = storage(row.get_ref(1), "reading vector")?
            .as_blob()
            .map_err(|_| Error::Refused("expected a stored float32 blob"))?;
        visit(id, vector)?;
    }
    Ok(())
}

fn verify_rows(db: &Connection, generation: &Generation) -> Result<()> {
    let mut observed = start_hash(generation.dimension);
    scan_rows(db, |id, vector| {
        if vector.len() != 4 * generation.dimension {
            return Err(Error::Refused("image vector dimension mismatch"));
        }
        observed.update(id.to_le_bytes());
        observed.update(vector);
        Ok(())
    })?;
    if format!("{:x}", observed.finalize()) != generation.rows_sha256 {
        return Err(Error::Refused(
            "image rows do not match the approved generation",
        ));
    }
    Ok(())
}

fn nearest(db: &Connection, vector: &[u8], k: usize, ids: Option<&[i64]>) -> Result<Vec<Hit>> {
    let mut stmt = storage(
        db.prepare(if ids.is_some() { MASK } else { ALL }),
        "preparing exact flat retrieval",
    )?;
    let mut cursor = match ids {
        Some(ids) => {
            let mask =
                serde_json::to_string(ids).map_err(|_| Error::Invalid("invalid rowid mask"))?;
            storage(
                stmt.query(params![vector, k as i64, mask]),
                "opening the exact flat cursor",
            )?
        }
        None => storage(
            stmt.query(params![vector, k as i64]),
            "opening the exact flat cursor",
        )?,
    };
    let mut hits = Vec::new();
    while let Some(row) = storage(cursor.next(), "retrieving exact flat results")? {
        let hit = Hit {
            rowid: storage(row.get(0), "decoding rowid")?,
            distance: storage(row.get(1), "decoding distance")?,
            exact_rank: storage(row.get(2), "decoding rank")?,
        };
        if !hit.distance.is_finite() || hit.exact_rank != hits.len() as i64 + 1 {
            return Err(Error::Refused("invalid exact flat result"));
        }
        hits.push(hit);
    }
    Ok(hits)
}

impl Store {
    /// Host-selected paths. The authority must be provisioned outside the image store.
    pub fn new(authority: &Path, images: &Path) -> Result<Self> {
        // sqlite-vec.c compiles the exact-flat route only for this target.
        if !cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            return Err(Error::Invalid("immutable flat requires macOS arm64"));
        }
        let images = storage(images.canonicalize(), "locating the image directory")?;
        let parent = authority
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        let name = authority
            .file_name()
            .ok_or(Error::Invalid("authority requires a file path"))?;
        let authority =
            storage(parent.canonicalize(), "locating the authority directory")?.join(name);
        if !images.is_dir() || authority.starts_with(&images) {
            return Err(Error::Invalid(
                "the authority and image directory must be separate",
            ));
        }
        Ok(Self { authority, images })
    }

    fn head(&self) -> Result<Receipt> {
        let db = storage(
            Connection::open_with_flags(&self.authority, OpenFlags::SQLITE_OPEN_READ_ONLY),
            "opening generation authority",
        )?;
        current(&db)?.ok_or(Error::Refused("no approved generation"))
    }

    fn image_path(&self, receipt: &Receipt) -> PathBuf {
        self.images.join(format!("{}.db", receipt.image_sha256))
    }

    fn restore(&self, receipt: &Receipt, read_only: bool) -> Result<Connection> {
        let mut db = connection()?;
        if receipt.native_build != sqlite_vec::EXACT_FLAT_BUILD_ID
            || receipt.sqlite_source != source_id(&db)?
            || receipt.route != route_id()
        {
            return Err(Error::Refused("generation build or route mismatch"));
        }
        let file = storage(
            File::open(self.image_path(receipt)),
            "opening the approved image",
        )?;
        let mut image = Vec::new();
        storage(
            file.take((MAX_IMAGE + 1) as u64).read_to_end(&mut image),
            "copying the approved image",
        )?;
        if image.is_empty() || image.len() > MAX_IMAGE || digest(&image) != receipt.image_sha256 {
            return Err(Error::Refused("image digest or size mismatch"));
        }
        storage(
            db.deserialize_read_exact("main", image.as_slice(), image.len(), read_only),
            "opening verified image bytes",
        )?;
        verify_rows(&db, &receipt.generation)?;
        Ok(db)
    }

    /// Read a single expected generation and refuse the entire answer if authority changes.
    pub fn search(&self, request: &Search) -> Result<Answer> {
        request.generation.validate()?;
        let vector = vector_bytes(&request.vector, request.generation.dimension)?;
        if !(1..=4096).contains(&request.k)
            || request
                .rowids
                .as_ref()
                .is_some_and(|ids| ids.len() > MAX_MASK)
        {
            return Err(Error::Invalid("invalid k or oversized rowid mask"));
        }
        let receipt = self.head()?;
        if receipt.generation != request.generation {
            return Err(Error::Refused("requested generation is unavailable"));
        }
        let db = self.restore(&receipt, true)?;
        let hits = nearest(&db, &vector, request.k, request.rowids.as_deref())?;
        self.complete(receipt, hits)
    }

    fn complete(&self, receipt: Receipt, hits: Vec<Hit>) -> Result<Answer> {
        if self.head()? != receipt {
            return Err(Error::Refused(
                "generation authority changed during retrieval",
            ));
        }
        Ok(Answer {
            generation: receipt.generation,
            hits,
        })
    }

    /// Only the trusted publisher calls this after independently verifying source coverage.
    /// A changed prefix requires an explicit fresh build.
    pub fn publish(
        &self,
        generation: Generation,
        rows: &[Row],
        previous: Option<&Generation>,
        reuse: bool,
    ) -> Result<Receipt> {
        generation.validate()?;
        let (logical, rows) = prepare_rows(rows, generation.dimension)?;
        if logical != generation.rows_sha256 {
            return Err(Error::Refused(
                "input rows do not match the approved digest",
            ));
        }
        let current = self.publication_head(&generation, previous)?;
        let (mut db, offset) = self.prepare_image(&generation, current.as_ref(), reuse, &rows)?;
        write_rows(&mut db, &rows[offset..])?;
        verify_rows(&db, &generation)?;
        nearest(&db, &vec![0; generation.dimension * 4], 1, None)?;
        let image = storage(db.serialize("main"), "serializing generation")?;
        if image.len() > MAX_IMAGE {
            return Err(Error::Refused("generation image exceeds 64 MiB"));
        }
        let receipt = Receipt {
            version: VERSION,
            generation,
            image_sha256: digest(&image),
            native_build: sqlite_vec::EXACT_FLAT_BUILD_ID.into(),
            sqlite_source: source_id(&db)?,
            route: route_id(),
        };
        self.stage(&receipt, &image)?;
        self.commit(current.as_ref(), &receipt)?;
        Ok(receipt)
    }

    fn publication_head(
        &self,
        generation: &Generation,
        previous: Option<&Generation>,
    ) -> Result<Option<Receipt>> {
        let current = if previous.is_some() || self.authority.exists() {
            Some(self.head()?)
        } else {
            None
        };
        if current.as_ref().map(|r| &r.generation) != previous
            || previous.is_some_and(|p| {
                p.scope != generation.scope
                    || p.serial >= generation.serial
                    || p.cutoff > generation.cutoff
            })
        {
            return Err(Error::Refused(
                "publication must advance the expected authority and scope",
            ));
        }
        Ok(current)
    }

    fn prepare_image(
        &self,
        generation: &Generation,
        current: Option<&Receipt>,
        reuse: bool,
        rows: &[BytesRow],
    ) -> Result<(Connection, usize)> {
        if !reuse {
            let db = connection()?;
            bound_image(&db)?;
            storage(
                db.execute(
                    &format!(
                        "CREATE VIRTUAL TABLE flat USING vec0(v float[{}])",
                        generation.dimension
                    ),
                    [],
                ),
                "creating exact flat image",
            )?;
            return Ok((db, 0));
        }
        let current = current
            .filter(|r| {
                (r.generation.dimension, &r.generation.model)
                    == (generation.dimension, &generation.model)
            })
            .ok_or(Error::Refused(
                "reuse requires an approved generation with the same encoding",
            ))?;
        let db = self.restore(current, false)?;
        bound_image(&db)?;
        let mut offset = 0;
        scan_rows(&db, |id, vector| {
            if rows
                .get(offset)
                .is_none_or(|(old_id, old)| (id, vector) != (*old_id, old.as_slice()))
            {
                return Err(Error::Refused(
                    "requested rows do not extend the approved prefix",
                ));
            }
            offset += 1;
            Ok(())
        })?;
        Ok((db, offset))
    }

    fn stage(&self, receipt: &Receipt, image: &[u8]) -> Result<()> {
        let mut temp = storage(staged_file(&self.images), "creating image stage")?;
        storage(temp.write_all(image), "writing image stage")?;
        storage(temp.as_file().sync_all(), "syncing image stage")?;
        storage(
            temp.persist(self.image_path(receipt)).map_err(|e| e.error),
            "installing image",
        )?;
        sync_dir(&self.images)
    }

    fn commit(&self, previous: Option<&Receipt>, receipt: &Receipt) -> Result<()> {
        let directory = self
            .authority
            .parent()
            .ok_or(Error::Invalid("missing authority directory"))?;
        if previous.is_some() {
            update_authority(&self.authority, previous, receipt)?;
        } else {
            let temp = storage(staged_file(directory), "creating authority stage")?;
            update_authority(temp.path(), None, receipt)?;
            // Publish an initialized authority at a previously absent path.
            storage(
                fs::hard_link(temp.path(), &self.authority),
                "installing authority",
            )?;
        }
        sync_dir(directory)
    }
}

/// Published files keep the stage's mode. Private 0600 temporary files would lock out
/// a separate reader account. The publisher's umask can narrow access further.
fn staged_file(directory: &Path) -> std::io::Result<NamedTempFile> {
    let mut builder = tempfile::Builder::new();
    #[cfg(unix)]
    builder.permissions(std::os::unix::fs::PermissionsExt::from_mode(0o644));
    builder.tempfile_in(directory)
}

fn sync_dir(directory: &Path) -> Result<()> {
    storage(
        File::open(directory).and_then(|f| f.sync_all()),
        "syncing publication directory",
    )
}

fn bound_image(db: &Connection) -> Result<()> {
    let page_size: u32 = storage(
        db.query_row("PRAGMA page_size", [], |r| r.get(0)),
        "reading page size",
    )?;
    storage(
        db.pragma_update(
            None,
            "max_page_count",
            (MAX_IMAGE / page_size as usize) as i64,
        ),
        "bounding image size",
    )
}

fn write_rows(db: &mut Connection, rows: &[BytesRow]) -> Result<()> {
    let tx = storage(db.transaction(), "starting flat append")?;
    {
        let mut stmt = storage(
            tx.prepare("INSERT INTO flat(rowid,v) VALUES (?,?)"),
            "preparing flat append",
        )?;
        for (id, v) in rows {
            storage(stmt.execute(params![id, v]), "appending flat row")?;
        }
    }
    storage(tx.commit(), "committing flat append")
}

fn update_authority(path: &Path, previous: Option<&Receipt>, receipt: &Receipt) -> Result<()> {
    let mut db = storage(
        Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_WRITE),
        "opening authority for publication",
    )?;
    storage(
        db.pragma_update(None, "synchronous", "FULL"),
        "setting authority durability",
    )?;
    let tx = storage(
        db.transaction_with_behavior(TransactionBehavior::Immediate),
        "starting authority transaction",
    )?;
    write_authority(&tx, previous, receipt)?;
    storage(tx.commit(), "committing authority")
}

fn write_authority(tx: &Connection, previous: Option<&Receipt>, receipt: &Receipt) -> Result<()> {
    if previous.is_none() {
        storage(tx.execute("CREATE TABLE current_generation(id INTEGER PRIMARY KEY CHECK(id=1),receipt BLOB NOT NULL)", []), "initializing authority")?;
    }
    if current(tx)?.as_ref() != previous {
        return Err(Error::Refused(
            "generation authority changed during publication",
        ));
    }
    let record = serde_json::to_vec(receipt)
        .map_err(|_| Error::Invalid("cannot encode authority record"))?;
    if record.len() > MAX_RECEIPT {
        return Err(Error::Invalid("authority record exceeds its size limit"));
    }
    storage(
        tx.execute(
            "INSERT OR REPLACE INTO current_generation VALUES (1,?)",
            [record],
        ),
        "advancing authority",
    )?;
    Ok(())
}

#[cfg(test)]
mod tests;
