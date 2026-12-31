//! The library's database schema and [`migrate`].
//!
//! [`migrate`] brings a database up to date: bmlib's publication tables
//! (`ensure_schema`, run every time so columns a newer bmlib adds appear),
//! then BMLibrarian's own [`migrations`] through bmlib's runner, which records
//! applied versions in `schema_version`. Each migration runs its statements
//! one per `execute` call, so bmlib's SQL splitter (which knows no `$$`
//! blocks) is never involved, and choices such as BM25 or tsvector are plain
//! Rust.

use std::time::{Duration, Instant};

use bmlib::db::{execute, fetch_one, run_migrations, Db, DbError, Migration, Value};
use bmlib::embed::EMBEDDING_DIM;
use bmlib::publications::schema::{ensure_schema, existing_columns, ADDED_COLUMNS};

/// Session advisory lock key held while migrating, so two setups never apply
/// the same migration at once (an arbitrary constant owned by BMLibrarian).
pub const MIGRATION_LOCK_KEY: i64 = 0x424D_4C5F_4442; // "BML_DB"

/// How long [`migrate`] waits for another session's migration before it gives
/// up; a hung setup would otherwise hold every other one for good.
const LOCK_WAIT: Duration = Duration::from_secs(120);

/// The wait between tries for the lock.
const LOCK_RETRY_DELAY: Duration = Duration::from_millis(200);

/// Per-paper full-text state: which form is held, or why only the abstract.
pub const PUBLICATION_FULLTEXT: &str = "publication_fulltext";
/// Chunks of a paper's title + abstract and canonical full text.
pub const CHUNKS: &str = "chunks";
/// One `halfvec` embedding per chunk.
pub const CHUNK_EMBEDDINGS: &str = "chunk_embeddings";
/// Per-paper indexing state and the label of its chunk set.
pub const PUBLICATION_INDEX: &str = "publication_index";
/// One row of library-wide state: the medRxiv rate limit, the last complete
/// update, the first posting day the library covers.
pub const LIBRARY_STATE: &str = "library_state";
/// Cache entries to delete, written in the transaction that stops using them
/// and removed once the files are gone (so a crash in between is finished by
/// the next run, and no file is deleted only because no row names it).
pub const CACHE_DELETIONS: &str = "cache_deletions";
/// The pg_search BM25 index on chunk text (where pg_search is installed).
pub const CHUNKS_BM25_INDEX: &str = "chunks_text_bm25";
/// The GIN index on the chunk text's tsvector (where pg_search is not).
pub const CHUNKS_TSV_INDEX: &str = "chunks_text_tsv_gin";
/// The HNSW index on chunk embeddings.
pub const CHUNK_EMBEDDINGS_HNSW_INDEX: &str = "chunk_embeddings_hnsw";
/// HNSW `m` (Rust plan §3.3, measured).
pub const HNSW_M: u32 = 16;
/// HNSW `ef_construction` (Rust plan §3.3, measured).
pub const HNSW_EF_CONSTRUCTION: u32 = 64;

/// Which lexical index the chunk text has.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LexicalIndex {
    /// pg_search BM25: query `text ||| $1 ORDER BY pdb.score(id) DESC`.
    Bm25,
    /// `tsvector` + GIN: query `text_tsv @@ plainto_tsquery('english', $1)`.
    TsVector,
}

/// The `chunk_embeddings` table and its HNSW index.
fn vector_ddl() -> String {
    format!(
        "CREATE TABLE IF NOT EXISTS {CHUNK_EMBEDDINGS} (\
         chunk_id BIGINT PRIMARY KEY REFERENCES {CHUNKS}(id) ON DELETE CASCADE, \
         embedding halfvec({EMBEDDING_DIM}) NOT NULL)"
    )
}

/// Migration 1: the library tables.
fn library_tables(db: &mut dyn Db) -> bmlib::db::Result<()> {
    let statements = [
        format!(
            "CREATE TABLE IF NOT EXISTS {PUBLICATION_FULLTEXT} (\
             publication_id INTEGER PRIMARY KEY REFERENCES publications(id) ON DELETE CASCADE, \
             form TEXT NOT NULL CHECK (form IN ('jats', 'pdf', 'html', 'abstract')), \
             version_held TEXT, \
             cache_key TEXT, \
             cache_path TEXT, \
             attempts INTEGER NOT NULL DEFAULT 0, \
             last_error TEXT, \
             last_error_kind TEXT CHECK (last_error_kind IN ('lasting', 'passing')), \
             retry_after TIMESTAMPTZ, \
             updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), \
             CHECK (form = 'abstract' OR cache_path IS NOT NULL))"
        ),
        format!(
            "CREATE INDEX IF NOT EXISTS {PUBLICATION_FULLTEXT}_retry \
             ON {PUBLICATION_FULLTEXT} (retry_after) WHERE form = 'abstract'"
        ),
        format!(
            "CREATE TABLE IF NOT EXISTS {CHUNKS} (\
             id BIGSERIAL PRIMARY KEY, \
             publication_id INTEGER NOT NULL REFERENCES publications(id) ON DELETE CASCADE, \
             ordinal INTEGER NOT NULL, \
             kind TEXT NOT NULL CHECK (kind IN ('abstract', 'fulltext')), \
             text TEXT NOT NULL, \
             span_start INTEGER, \
             span_end INTEGER, \
             UNIQUE (publication_id, ordinal), \
             CHECK (kind = 'abstract' OR (span_start IS NOT NULL AND span_end IS NOT NULL \
               AND span_start >= 0 AND span_end >= span_start)))"
        ),
        vector_ddl(),
        format!(
            "CREATE INDEX IF NOT EXISTS {CHUNK_EMBEDDINGS_HNSW_INDEX} ON {CHUNK_EMBEDDINGS} \
             USING hnsw (embedding halfvec_cosine_ops) \
             WITH (m = {HNSW_M}, ef_construction = {HNSW_EF_CONSTRUCTION})"
        ),
        format!(
            "CREATE TABLE IF NOT EXISTS {PUBLICATION_INDEX} (\
             publication_id INTEGER PRIMARY KEY REFERENCES publications(id) ON DELETE CASCADE, \
             status TEXT NOT NULL CHECK (status IN ('pending', 'complete')), \
             model_sha256 TEXT, \
             recipe_version INTEGER, \
             chunker_version INTEGER, \
             converter_version TEXT, \
             text_sha256 TEXT, \
             chunk_count INTEGER, \
             updated_at TIMESTAMPTZ NOT NULL DEFAULT now(), \
             CHECK (status <> 'complete' OR (model_sha256 IS NOT NULL \
               AND recipe_version IS NOT NULL AND chunker_version IS NOT NULL \
               AND converter_version IS NOT NULL AND text_sha256 IS NOT NULL \
               AND chunk_count IS NOT NULL)))"
        ),
    ];
    for sql in &statements {
        execute(db, sql, &[])?;
    }
    // shortcut: decided once, here; pg_search installed after this migration
    // ran is not picked up (needs a later migration that switches indexes).
    let pg_search = fetch_one(
        db,
        "SELECT 1 AS present FROM pg_extension WHERE extname = 'pg_search'",
        &[],
    )?
    .is_some();
    let lexical = if pg_search {
        vec![format!(
            "CREATE INDEX IF NOT EXISTS {CHUNKS_BM25_INDEX} ON {CHUNKS} USING bm25 \
             (id, (text::pdb.simple('stemmer=english', 'stopwords_language=English'))) \
             WITH (key_field = 'id')"
        )]
    } else {
        vec![
            format!(
                "ALTER TABLE {CHUNKS} ADD COLUMN IF NOT EXISTS text_tsv tsvector \
                 GENERATED ALWAYS AS (to_tsvector('english', text)) STORED"
            ),
            format!(
                "CREATE INDEX IF NOT EXISTS {CHUNKS_TSV_INDEX} ON {CHUNKS} USING gin (text_tsv)"
            ),
        ]
    };
    for sql in &lexical {
        execute(db, sql, &[])?;
    }
    Ok(())
}

/// Migration 2: [`LIBRARY_STATE`] (a single row, `id = 1`) and
/// [`CACHE_DELETIONS`].
fn library_state(db: &mut dyn Db) -> bmlib::db::Result<()> {
    let statements = [
        format!(
            "CREATE TABLE IF NOT EXISTS {LIBRARY_STATE} (\
             id INTEGER PRIMARY KEY CHECK (id = 1), \
             rate_limited_until TIMESTAMPTZ, \
             last_update_at TIMESTAMPTZ, \
             from_day TEXT)"
        ),
        format!("CREATE TABLE IF NOT EXISTS {CACHE_DELETIONS} (cache_key TEXT PRIMARY KEY)"),
    ];
    for sql in &statements {
        execute(db, sql, &[])?;
    }
    Ok(())
}

/// Migration 3: `publication_fulltext.version_tried`, the version the last
/// try fetched (null on rows from before it), so a newly posted version is
/// tried without waiting for the old version's retry time.
fn version_tried(db: &mut dyn Db) -> bmlib::db::Result<()> {
    execute(
        db,
        &format!(
            "ALTER TABLE {PUBLICATION_FULLTEXT} ADD COLUMN IF NOT EXISTS version_tried INTEGER"
        ),
        &[],
    )?;
    Ok(())
}

/// Migration 4: `library_state.topic_id` and `topic_query`, the Europe PMC
/// topic a library downloads (both null for a medRxiv library).
fn library_topic(db: &mut dyn Db) -> bmlib::db::Result<()> {
    for column in ["topic_id", "topic_query"] {
        execute(
            db,
            &format!("ALTER TABLE {LIBRARY_STATE} ADD COLUMN IF NOT EXISTS {column} TEXT"),
            &[],
        )?;
    }
    Ok(())
}

/// BMLibrarian's migrations, in version order.
#[must_use]
pub fn migrations() -> Vec<Migration> {
    vec![
        Migration::new(1, "library_tables", library_tables),
        Migration::new(2, "library_state", library_state),
        Migration::new(3, "version_tried", version_tried),
        Migration::new(4, "library_topic", library_topic),
    ]
}

/// Why [`migrate`] could not finish; each message says what to try.
#[derive(Debug, thiserror::Error)]
pub enum MigrateError {
    /// Another session kept [`MIGRATION_LOCK_KEY`] for the whole wait.
    #[error("Another BMLibrarian program has been updating this database for {} seconds or more. Wait for it to finish, or quit it, then try again", .waited.as_secs())]
    Locked {
        /// How long this one waited.
        waited: Duration,
    },
    /// The database failed, and it no longer belongs to the role bml uses.
    #[error("{}. The database {database} belongs to {owner}, but it must belong to {role}: as a superuser, run `ALTER DATABASE \"{database}\" OWNER TO \"{role}\"`, then try again", without_full_stop(.source))]
    NotOwner {
        /// The database.
        database: String,
        /// The role that owns it.
        owner: String,
        /// The role bml connects as.
        role: String,
        /// What failed.
        source: DbError,
    },
    /// The database failed.
    #[error("{}. Try again; finished updates are kept", without_full_stop(.0))]
    Db(#[from] DbError),
}

/// `error`'s text for the start of a sentence that goes on: a server's DETAIL
/// or HINT, which it may end with, has a full stop already.
fn without_full_stop(error: &DbError) -> String {
    error.to_string().trim_end_matches('.').to_owned()
}

/// Take [`MIGRATION_LOCK_KEY`] for this session, waiting at most `wait`.
fn lock(db: &mut dyn Db, wait: Duration) -> Result<(), MigrateError> {
    let started = Instant::now();
    loop {
        let got = fetch_one(
            db,
            "SELECT 1 AS got WHERE pg_try_advisory_lock(?)",
            &[Value::Int(MIGRATION_LOCK_KEY)],
        )?;
        if got.is_some() {
            return Ok(());
        }
        let waited = started.elapsed();
        if waited >= wait {
            return Err(MigrateError::Locked { waited });
        }
        std::thread::sleep(LOCK_RETRY_DELAY.min(wait - waited));
    }
}

/// How many of bmlib's later columns existing tables lack, which
/// `ensure_schema` is about to add (a table not there yet is created whole).
fn missing_bmlib_columns(db: &mut dyn Db) -> Result<usize, DbError> {
    let mut missing = 0;
    for (table, name, _) in ADDED_COLUMNS {
        let present = existing_columns(db, table)?;
        if !present.is_empty() && !present.iter().any(|c| c == name) {
            missing += 1;
        }
    }
    Ok(missing)
}

/// The error to report for `source`: [`MigrateError::NotOwner`] when the
/// database belongs to a role this session is not a member of (then "try
/// again" cannot help), else [`MigrateError::Db`].
fn explain(db: &mut dyn Db, source: DbError) -> MigrateError {
    let foreign = fetch_one(
        db,
        "SELECT datname::text AS database, pg_get_userbyid(datdba)::text AS owner, \
         current_user::text AS role FROM pg_database \
         WHERE datname = current_database() AND NOT pg_has_role(datdba, 'USAGE')",
        &[],
    );
    // The first failure is the one to report, whatever this query says.
    let Ok(Some(row)) = foreign else {
        return MigrateError::Db(source);
    };
    match (
        row.get_str("database"),
        row.get_str("owner"),
        row.get_str("role"),
    ) {
        (Ok(database), Ok(owner), Ok(role)) => MigrateError::NotOwner {
            database: database.to_owned(),
            owner: owner.to_owned(),
            role: role.to_owned(),
            source,
        },
        _ => MigrateError::Db(source),
    }
}

/// Bring the database up to date (see the module docs); returns how many
/// changes that took: BMLibrarian's migrations applied, plus columns a newer
/// bmlib added to tables already there. Holds [`MIGRATION_LOCK_KEY`] while
/// it runs, and releases it even when a migration fails.
///
/// # Errors
///
/// [`MigrateError::Locked`] when another session keeps the lock for
/// 2 minutes; [`MigrateError::NotOwner`] when the server reports an error and
/// the database belongs to another role; else [`MigrateError::Db`]. A failed
/// BMLibrarian migration leaves neither its tables nor its version row;
/// bmlib's `ensure_schema` runs statement by statement, so it can stop part
/// way (re-running completes it).
pub fn migrate(db: &mut dyn Db) -> Result<usize, MigrateError> {
    migrate_within(db, LOCK_WAIT)
}

/// [`migrate`], waiting at most `lock_wait` for another session's migration.
///
/// # Errors
///
/// As [`migrate`].
pub fn migrate_within(db: &mut dyn Db, lock_wait: Duration) -> Result<usize, MigrateError> {
    lock(db, lock_wait)?;
    let result = missing_bmlib_columns(db).and_then(|columns| {
        ensure_schema(db)?;
        Ok(columns + run_migrations(db, migrations())?)
    });
    let unlocked = execute(
        db,
        "SELECT pg_advisory_unlock(?)",
        &[Value::Int(MIGRATION_LOCK_KEY)],
    );
    let changes = result.map_err(|e| explain(db, e))?;
    unlocked?;
    Ok(changes)
}

/// Which lexical index the chunk text has; `None` before migration 1 ran.
///
/// # Errors
///
/// Whatever the catalog query reports.
pub fn lexical_index(db: &mut dyn Db) -> Result<Option<LexicalIndex>, DbError> {
    let mut has = |index: &str| -> Result<bool, DbError> {
        Ok(fetch_one(
            db,
            "SELECT 1 AS present FROM pg_indexes WHERE schemaname = current_schema() \
             AND tablename = ? AND indexname = ?",
            &[Value::Text(CHUNKS.into()), Value::Text(index.into())],
        )?
        .is_some())
    };
    Ok(if has(CHUNKS_BM25_INDEX)? {
        Some(LexicalIndex::Bm25)
    } else if has(CHUNKS_TSV_INDEX)? {
        Some(LexicalIndex::TsVector)
    } else {
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use bmlib::embed::EMBEDDING_DIM;

    #[test]
    fn migration_versions_are_unique_and_ascending() {
        let versions: Vec<i64> = migrations().iter().map(|m| m.version).collect();
        assert!(!versions.is_empty());
        assert!(versions.windows(2).all(|w| w[0] < w[1]), "{versions:?}");
        assert_eq!(versions[0], 1);
    }

    #[test]
    fn ddl_uses_embedding_dim() {
        assert!(vector_ddl().contains(&format!("halfvec({EMBEDDING_DIM})")));
    }

    #[test]
    fn an_error_ending_in_a_hint_keeps_one_full_stop() {
        let e = MigrateError::Db(DbError::Backend("disk full\nHINT: Free some.".into()));
        assert!(e.to_string().contains("Free some. Try again"), "{e}");
    }
}
