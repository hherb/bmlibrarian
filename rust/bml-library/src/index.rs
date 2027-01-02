//! The index phase: every paper's title + abstract chunk and, when full text
//! is held, its canonical text cut by bmlib's chunker, embedded and stored in
//! `chunks` + `chunk_embeddings`, one transaction per paper.
//!
//! "Already indexed" is the paper's `publication_index` label: its model,
//! embedding recipe and chunker must be the running ones, and its converter
//! the one its full-text form implies. A new full text or version sets the
//! row `pending` (full-text phase), so its text hash need not be compared.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use bml_db::{CHUNKS, CHUNK_EMBEDDINGS, PUBLICATION_FULLTEXT, PUBLICATION_INDEX};
use bmlib::db::{execute, fetch_one, Db, Row, Value};
use bmlib::embed::{verify_model, Embedder, ARCTIC_EMBED_L_V2_F16, EMBEDDING_RECIPE_VERSION};
use bmlib::fulltext::cache::FullTextCache;
use bmlib::fulltext::canonical::chunk::{
    chunk_canonical, CHUNKER_VERSION, DEFAULT_MAX_CHARS, DEFAULT_OVERLAP_CHARS,
};
use bmlib::fulltext::canonical::model::SourceFormat;
use bmlib::fulltext::canonical::{
    canonical_from_jats, canonical_from_segmented, CanonicalText, JATS_CANONICAL_VERSION,
    PDF_CANONICAL_VERSION,
};
use bmlib::fulltext::jats_reader;
use bmlib::fulltext::pdf_text::{PdfErrorKind, PdfLimit, PdfTextExtractor};
use bmlib::fulltext::segmenter::SectionSegmenter;
use bmlib::fulltext::MupdfExtractor;
use sha2::{Digest, Sha256};

use crate::fulltext::{finish_cache_deletions, queue_cache_deletion, LASTING_RETRY};
use crate::{Phase, PipelineError, Progress};

/// How many chunks are embedded per call.
pub const EMBED_BATCH_SIZE: usize = 16;
/// The converter label of a chunk set made from the title + abstract alone.
pub const ABSTRACT_CONVERTER: &str = "abstract";
/// How long reading one cached PDF may take before it is given up for this
/// run (a pathological page must not hold the worker lock for good).
pub const PDF_READ_DEADLINE: Duration = Duration::from_secs(10 * 60);
/// After this many papers in a row fail to index, the phase stops: the
/// cause is then likely the model or the database, not the papers.
pub const MAX_FAILURES_IN_A_ROW: usize = 3;

/// Turns chunk texts into vectors (bmlib's [`Embedder`]; a stub in tests).
pub trait ChunkEmbedder {
    /// The sha256 of the model file, recorded in each chunk set's label.
    fn model_sha256(&self) -> &str;
    /// One normalised vector per text, in order.
    ///
    /// # Errors
    ///
    /// The model failed, in plain words.
    fn embed(&mut self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String>;

    /// The vector of a search query: [`embed`](Self::embed) of the query with
    /// the model's query prefix (bmlib's `query_text`), as bmlib's
    /// `Embedder::embed_query` does.
    ///
    /// # Errors
    ///
    /// The model failed, in plain words.
    fn embed_query(&mut self, query: &str) -> Result<Vec<f32>, String> {
        let text = bmlib::embed::query_text(query);
        self.embed(&[&text])?
            .pop()
            .ok_or_else(|| "the embedding model returned no vector".to_string())
    }
}

/// bmlib's in-process [`Embedder`] over the setup's Arctic GGUF file.
pub struct ModelEmbedder {
    embedder: Embedder,
}

impl ChunkEmbedder for ModelEmbedder {
    fn model_sha256(&self) -> &str {
        self.embedder
            .model()
            .map_or(ARCTIC_EMBED_L_V2_F16.sha256, |m| m.sha256)
    }

    fn embed(&mut self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
        self.embedder
            .embed_documents(texts)
            .map_err(|e| e.to_string())
    }
}

/// Load the embedding model at `path`, checking it is the approved file.
///
/// # Errors
///
/// The file is missing, damaged or cannot be loaded, with the setup hint.
pub fn load_model_embedder(path: &Path) -> Result<Box<dyn ChunkEmbedder>, String> {
    let hint = "run `bml setup` to download it again";
    verify_model(path, &ARCTIC_EMBED_L_V2_F16).map_err(|e| {
        format!(
            "the embedding model {} is missing or damaged ({e}); {hint}",
            path.display()
        )
    })?;
    let embedder = Embedder::load_model(&ARCTIC_EMBED_L_V2_F16, path)
        .map_err(|e| format!("the embedding model could not be loaded ({e}); {hint}"))?;
    Ok(Box::new(ModelEmbedder { embedder }))
}

/// The converter label of a JATS chunk set.
#[must_use]
pub fn jats_converter() -> String {
    SourceFormat::Jats.converter_version(JATS_CANONICAL_VERSION)
}

/// The converter label of a PDF chunk set.
#[must_use]
pub fn pdf_converter() -> String {
    SourceFormat::Pdf.converter_version(PDF_CANONICAL_VERSION)
}

/// What the index phase did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct IndexReport {
    /// Papers indexed.
    pub indexed: u64,
    /// Of those, with full-text chunks.
    pub fulltext: u64,
    /// Full texts that could not be read, so the paper became abstract-only.
    pub unreadable: u64,
    /// Chunks stored.
    pub chunks: u64,
    /// `stop` was set before every paper was indexed.
    pub stopped: bool,
    /// Papers that could not be indexed, one line each by publication id
    /// (they stay due and are tried again).
    pub failed: BTreeMap<i64, String>,
    /// Why the phase stopped after [`MAX_FAILURES_IN_A_ROW`], if it did.
    pub gave_up: Option<String>,
}

impl IndexReport {
    /// Add a later index run of the same update: the counts add up. A run
    /// that reached its end names every paper that still fails (also those it
    /// passed over), so its failures replace the earlier ones; one that did
    /// not adds its own.
    pub fn add(&mut self, other: IndexReport) {
        self.indexed += other.indexed;
        self.fulltext += other.fulltext;
        self.unreadable += other.unreadable;
        self.chunks += other.chunks;
        if !other.stopped && other.gave_up.is_none() {
            self.failed.clear();
        }
        self.failed.extend(other.failed);
        self.stopped |= other.stopped;
        if !other.stopped {
            self.gave_up = other.gave_up;
        }
    }
}

/// One paper due for indexing.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Due {
    id: i64,
    title: String,
    abstract_text: String,
    form: Option<String>,
    cache_key: Option<String>,
}

fn opt_text(row: &Row, name: &str) -> Result<Option<String>, PipelineError> {
    Ok(row.get(name)?.as_str().map(str::to_string))
}

/// The first paper after `after_id` (a cursor, so a paper that fails does
/// not block the ones after it, and the query does not walk the papers
/// already done) whose index is missing, pending or stale.
fn next_due(
    db: &mut dyn Db,
    model_sha256: &str,
    after_id: i64,
) -> Result<Option<Due>, PipelineError> {
    let sql = format!(
        "SELECT p.id AS id, p.title AS title, p.abstract AS abstract, f.form AS form, \
                f.cache_key AS cache_key \
         FROM publications p \
         LEFT JOIN {PUBLICATION_FULLTEXT} f ON f.publication_id = p.id \
         LEFT JOIN {PUBLICATION_INDEX} i ON i.publication_id = p.id \
         WHERE p.id > ? AND (i.publication_id IS NULL OR i.status = 'pending' \
            OR i.model_sha256 IS DISTINCT FROM ? OR i.recipe_version IS DISTINCT FROM ? \
            OR i.chunker_version IS DISTINCT FROM ? \
            OR i.converter_version IS DISTINCT FROM \
               (CASE f.form WHEN 'jats' THEN ? WHEN 'pdf' THEN ? ELSE ? END)) \
         ORDER BY p.id LIMIT 1"
    );
    let row = fetch_one(
        db,
        &sql,
        &[
            Value::Int(after_id),
            Value::Text(model_sha256.into()),
            Value::Int(EMBEDDING_RECIPE_VERSION.into()),
            Value::Int(CHUNKER_VERSION.into()),
            Value::Text(jats_converter()),
            Value::Text(pdf_converter()),
            Value::Text(ABSTRACT_CONVERTER.into()),
        ],
    )?;
    let Some(row) = row else { return Ok(None) };
    Ok(Some(Due {
        id: row.get_i64("id")?,
        title: row.get_str("title")?.to_string(),
        abstract_text: opt_text(&row, "abstract")?.unwrap_or_default(),
        form: opt_text(&row, "form")?,
        cache_key: opt_text(&row, "cache_key")?,
    }))
}

/// The paper's canonical full text from the cache, or why it cannot be read.
fn canonical(
    cache: &FullTextCache,
    form: &str,
    key: &str,
    title: &str,
) -> Result<CanonicalText, ReadFailure> {
    use ReadFailure::{Lasting, Passing};
    match form {
        "jats" => {
            let bytes = cache
                .get_jats(key)
                .map_err(|e| Passing(format!("the JATS XML could not be read ({e})")))?
                .ok_or_else(|| Lasting("the JATS XML is missing from the library folder".into()))?;
            let xml = std::str::from_utf8(&bytes)
                .map_err(|e| Lasting(format!("the JATS XML is not UTF-8 ({e})")))?;
            let article = jats_reader::parse(xml)
                .map_err(|e| Lasting(format!("the JATS XML does not parse ({e})")))?;
            Ok(canonical_from_jats(&article))
        }
        "pdf" => {
            let path = cache
                .get_pdf(key)
                .ok_or_else(|| Lasting("the PDF is missing from the library folder".into()))?;
            let limit = PdfLimit {
                cancel: None,
                deadline: Some(Instant::now() + PDF_READ_DEADLINE),
            };
            let blocks = MupdfExtractor::new()
                .extract_blocks_with_warnings(&path, &limit)
                .map_err(|e| {
                    let reason = format!("the PDF could not be read ({e})");
                    match e.kind {
                        PdfErrorKind::Encrypted | PdfErrorKind::Unreadable => Lasting(reason),
                        _ => Passing(reason),
                    }
                })?;
            let document = SectionSegmenter::default().segment_document(
                &blocks.blocks,
                &path.display().to_string(),
                blocks.metadata_title.as_deref().or(Some(title)),
                serde_json::Value::Object(serde_json::Map::new()),
            );
            Ok(canonical_from_segmented(&document))
        }
        other => Err(Lasting(format!("unknown full-text form {other}"))),
    }
}

/// A paper's readable text, for showing it (the app's reader view).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PaperText {
    /// The title.
    pub title: String,
    /// One line of where and when: "Journal · 2024", plus a note when a held
    /// full text could not be read.
    pub meta: String,
    /// The full text when one is held and readable, else the abstract.
    pub text: String,
}

/// The readable text of paper `publication_id`: its held full text, else its
/// abstract (also when the held file cannot be read).
///
/// # Errors
///
/// The database fails, or there is no such paper.
pub fn paper_text(
    cache: &FullTextCache,
    db: &mut dyn Db,
    publication_id: i64,
) -> Result<PaperText, PipelineError> {
    let row = fetch_one(
        db,
        &format!(
            "SELECT p.title AS title, p.abstract AS abstract, p.journal AS journal, \
             p.publication_date AS publication_date, f.form AS form, f.cache_key AS cache_key \
             FROM publications p LEFT JOIN {PUBLICATION_FULLTEXT} f ON f.publication_id = p.id \
             WHERE p.id = ?"
        ),
        &[Value::Int(publication_id)],
    )?
    .ok_or_else(|| {
        PipelineError::Other(format!(
            "there is no paper {publication_id} in this library"
        ))
    })?;
    let title = opt_text(&row, "title")?.unwrap_or_default();
    let year = opt_text(&row, "publication_date")?.and_then(|d| d.get(..4).map(str::to_string));
    let meta = [opt_text(&row, "journal")?, year]
        .into_iter()
        .flatten()
        .collect::<Vec<_>>()
        .join(" · ");
    let mut meta = meta;
    let held = match (opt_text(&row, "form")?, opt_text(&row, "cache_key")?) {
        (Some(form), Some(key)) if form != ABSTRACT_CONVERTER => {
            match canonical(cache, &form, &key, &title) {
                Ok(canonical) => Some(canonical.text),
                Err(ReadFailure::Lasting(why) | ReadFailure::Passing(why)) => {
                    // Shown, not hidden: the library says it holds the text.
                    let note = format!("full text could not be read ({why}); showing the abstract");
                    meta = if meta.is_empty() {
                        note
                    } else {
                        format!("{meta} · {note}")
                    };
                    None
                }
            }
        }
        _ => None,
    };
    let text = match held {
        Some(text) => text,
        None => opt_text(&row, "abstract")?.unwrap_or_default(),
    };
    Ok(PaperText { title, meta, text })
}

/// Why a held full text could not be read in the index phase.
enum ReadFailure {
    /// The file's own fault (missing, not UTF-8, does not parse, no text):
    /// the paper falls back to its abstract and the file is deleted.
    Lasting(String),
    /// Not the file's (an I/O error, the PDF engine, a time-out): the file
    /// and its row are kept and the paper is tried again next run.
    Passing(String),
}

/// PostgreSQL text cannot hold it; extracted text (a PDF's) may.
const NUL: char = '\0';

/// One chunk to store: `None` span for the abstract chunk.
struct Piece {
    text: String,
    span: Option<(usize, usize)>,
}

/// The full-text chunks of `canonical`, or why there are none.
fn fulltext_pieces(canonical: &CanonicalText) -> Result<Vec<Piece>, ReadFailure> {
    // A chunker error is ours (a bug, a version bump), not the file's.
    let chunks = chunk_canonical(canonical, DEFAULT_MAX_CHARS, DEFAULT_OVERLAP_CHARS)
        .map_err(|e| ReadFailure::Passing(format!("the full text could not be chunked ({e})")))?;
    if chunks.is_empty() {
        return Err(ReadFailure::Lasting(
            "the full text holds no text to index".into(),
        ));
    }
    let chars: Vec<char> = canonical.text.chars().collect();
    Ok(chunks
        .iter()
        .map(|c| Piece {
            text: chars[c.span.start..c.span.end]
                .iter()
                .filter(|&&ch| ch != NUL)
                .collect(),
            span: Some((c.span.start, c.span.end)),
        })
        .collect())
}

fn sha256_hex(text: &str) -> String {
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// `vector` as pgvector's text form, `[a,b,…]` (bound as text and cast to
/// `halfvec` in SQL).
#[must_use]
pub fn halfvec_literal(vector: &[f32]) -> String {
    let parts: Vec<String> = vector.iter().map(f32::to_string).collect();
    format!("[{}]", parts.join(","))
}

fn int(n: usize) -> Value {
    Value::Int(i64::try_from(n).unwrap_or(i64::MAX))
}

/// Index one paper; returns (chunks stored, had full text, full text unreadable).
fn index_paper(
    db: &mut dyn Db,
    cache: &FullTextCache,
    embedder: &mut dyn ChunkEmbedder,
    due: &Due,
) -> Result<(usize, bool, bool), PipelineError> {
    let abstract_chunk = [due.title.trim(), due.abstract_text.trim()]
        .iter()
        .filter(|s| !s.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n\n")
        .replace(NUL, "");
    let fulltext = match (due.form.as_deref(), due.cache_key.as_deref()) {
        (Some(form @ ("jats" | "pdf")), Some(key)) => Some(
            canonical(cache, form, key, &due.title)
                .and_then(|c| fulltext_pieces(&c).map(|pieces| (c, pieces))),
        ),
        _ => None,
    };
    let (converter, text_sha256, mut pieces, unreadable) = match fulltext {
        Some(Ok((canonical, pieces))) => (
            canonical.converter_version.clone(),
            sha256_hex(&canonical.text),
            pieces,
            None,
        ),
        // Not the file's fault: keep it and its row, and try again next run.
        Some(Err(ReadFailure::Passing(reason))) => {
            return Err(PipelineError::Other(format!(
                "its full text could not be read now ({reason})"
            )));
        }
        Some(Err(ReadFailure::Lasting(reason))) => (
            ABSTRACT_CONVERTER.to_string(),
            sha256_hex(&abstract_chunk),
            Vec::new(),
            Some(reason),
        ),
        None => (
            ABSTRACT_CONVERTER.to_string(),
            sha256_hex(&abstract_chunk),
            Vec::new(),
            None,
        ),
    };
    let has_fulltext = !pieces.is_empty();
    if !abstract_chunk.is_empty() {
        pieces.insert(
            0,
            Piece {
                text: abstract_chunk,
                span: None,
            },
        );
    }
    let mut vectors = Vec::with_capacity(pieces.len());
    for batch in pieces.chunks(EMBED_BATCH_SIZE) {
        let texts: Vec<&str> = batch.iter().map(|p| p.text.as_str()).collect();
        vectors.extend(embedder.embed(&texts).map_err(PipelineError::Embed)?);
    }
    if vectors.len() != pieces.len() {
        return Err(PipelineError::Embed(format!(
            "the model returned {} vectors for {} chunks",
            vectors.len(),
            pieces.len()
        )));
    }

    let mut tx = db.begin()?;
    if let Some(reason) = &unreadable {
        execute(
            &mut *tx,
            &format!(
                "UPDATE {PUBLICATION_FULLTEXT} SET form = 'abstract', version_held = NULL, \
                 cache_key = NULL, cache_path = NULL, attempts = attempts + 1, last_error = ?, \
                 last_error_kind = 'lasting', retry_after = now() + make_interval(secs => ?), \
                 updated_at = now() WHERE publication_id = ?"
            ),
            &[
                Value::Text(reason.clone()),
                Value::Int(i64::try_from(LASTING_RETRY.as_secs()).unwrap_or(i64::MAX)),
                Value::Int(due.id),
            ],
        )?;
    }
    execute(
        &mut *tx,
        &format!("DELETE FROM {CHUNKS} WHERE publication_id = ?"),
        &[Value::Int(due.id)],
    )?;
    for (ordinal, (piece, vector)) in pieces.iter().zip(&vectors).enumerate() {
        let (kind, start, end) = match piece.span {
            Some((s, e)) => ("fulltext", int(s), int(e)),
            None => ("abstract", Value::Null, Value::Null),
        };
        let row = fetch_one(
            &mut *tx,
            &format!(
                "INSERT INTO {CHUNKS} (publication_id, ordinal, kind, text, span_start, span_end) \
                 VALUES (?, ?, ?, ?, CAST(? AS INTEGER), CAST(? AS INTEGER)) RETURNING id"
            ),
            &[
                Value::Int(due.id),
                int(ordinal),
                Value::Text(kind.into()),
                Value::Text(piece.text.clone()),
                start,
                end,
            ],
        )?
        .ok_or_else(|| PipelineError::Other("a chunk insert returned no id".into()))?;
        execute(
            &mut *tx,
            &format!(
                "INSERT INTO {CHUNK_EMBEDDINGS} (chunk_id, embedding) \
                 VALUES (?, CAST(CAST(? AS TEXT) AS halfvec))"
            ),
            &[
                Value::Int(row.get_i64("id")?),
                Value::Text(halfvec_literal(vector)),
            ],
        )?;
    }
    execute(
        &mut *tx,
        &format!(
            "INSERT INTO {PUBLICATION_INDEX} (publication_id, status, model_sha256, recipe_version, \
             chunker_version, converter_version, text_sha256, chunk_count) \
             VALUES (?, 'complete', ?, ?, ?, ?, ?, ?) \
             ON CONFLICT (publication_id) DO UPDATE SET status = 'complete', \
             model_sha256 = excluded.model_sha256, recipe_version = excluded.recipe_version, \
             chunker_version = excluded.chunker_version, \
             converter_version = excluded.converter_version, text_sha256 = excluded.text_sha256, \
             chunk_count = excluded.chunk_count, updated_at = now()"
        ),
        &[
            Value::Int(due.id),
            Value::Text(embedder.model_sha256().into()),
            Value::Int(EMBEDDING_RECIPE_VERSION.into()),
            Value::Int(CHUNKER_VERSION.into()),
            Value::Text(converter),
            Value::Text(text_sha256),
            int(pieces.len()),
        ],
    )?;
    if unreadable.is_some() {
        if let Some(key) = &due.cache_key {
            queue_cache_deletion(&mut *tx, key)?;
        }
    }
    tx.commit()?;
    if unreadable.is_some() {
        finish_cache_deletions(db, cache)?;
    }
    Ok((pieces.len(), has_fulltext, unreadable.is_some()))
}

/// Run the index phase (see the module docs). `failed_before` holds the
/// failures of this update's earlier runs. Those papers are passed over
/// unless `retry_failed` (one may cost [`PDF_READ_DEADLINE`] each time);
/// tried again, they say nothing new about the model or the database, so they
/// do not count towards [`MAX_FAILURES_IN_A_ROW`].
///
/// # Errors
///
/// A database failure between papers; papers already indexed stay indexed. A
/// paper's own failure is in the report ([`IndexReport::failed`],
/// [`IndexReport::gave_up`]).
pub fn run(
    db: &mut dyn Db,
    cache: &FullTextCache,
    embedder: &mut dyn ChunkEmbedder,
    failed_before: &BTreeMap<i64, String>,
    retry_failed: bool,
    stop: &AtomicBool,
    progress: &mut dyn FnMut(Progress),
) -> Result<IndexReport, PipelineError> {
    let mut report = IndexReport::default();
    let model = embedder.model_sha256().to_string();
    let mut after_id = 0;
    let mut in_a_row = 0;
    while let Some(due) = next_due(db, &model, after_id)? {
        after_id = due.id;
        if stop.load(Ordering::Relaxed) {
            report.stopped = true;
            break;
        }
        let earlier = failed_before.get(&due.id);
        if let (Some(line), false) = (earlier, retry_failed) {
            report.failed.insert(due.id, line.clone());
            continue;
        }
        match index_paper(db, cache, embedder, &due) {
            Ok((chunks, fulltext, unreadable)) => {
                in_a_row = 0;
                report.indexed += 1;
                report.chunks += chunks as u64;
                if fulltext {
                    report.fulltext += 1;
                }
                if unreadable {
                    report.unreadable += 1;
                    progress(Progress {
                        phase: Phase::Index,
                        message: format!(
                            "paper {}: its full text could not be read; indexed its abstract",
                            due.id
                        ),
                    });
                }
            }
            Err(error) => {
                let line = format!("paper {} could not be indexed: {error}", due.id);
                if earlier.is_none() {
                    in_a_row += 1;
                }
                progress(Progress {
                    phase: Phase::Index,
                    message: line.clone(),
                });
                report.failed.insert(due.id, line);
                if in_a_row >= MAX_FAILURES_IN_A_ROW {
                    report.gave_up = Some(format!(
                        "{in_a_row} papers in a row could not be indexed, so indexing stopped; \
                         the last: {error}"
                    ));
                    break;
                }
            }
        }
    }
    if report.indexed > 0 {
        progress(Progress {
            phase: Phase::Index,
            message: format!(
                "{} paper(s) ready to search ({} with full text, {} passages)",
                report.indexed, report.fulltext, report.chunks
            ),
        });
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Records what the model was asked to embed.
    struct Recording(Vec<String>);
    impl ChunkEmbedder for Recording {
        fn model_sha256(&self) -> &str {
            "recording"
        }
        fn embed(&mut self, texts: &[&str]) -> Result<Vec<Vec<f32>>, String> {
            self.0.extend(texts.iter().map(|t| (*t).to_string()));
            Ok(texts.iter().map(|_| vec![0.0; 4]).collect())
        }
    }

    #[test]
    fn embed_query_sends_the_models_query_prefix_once() {
        let mut model = Recording(Vec::new());
        model.embed_query("ketamine for depression").unwrap();
        assert_eq!(
            model.0,
            [bmlib::embed::query_text("ketamine for depression")]
        );
        assert_eq!(model.0[0], "query: ketamine for depression");
    }

    #[test]
    fn a_later_run_that_reached_its_end_replaces_the_failures() {
        let run = |failed: &[i64], gave_up: Option<&str>, stopped| IndexReport {
            indexed: 1,
            failed: failed.iter().map(|id| (*id, "why".into())).collect(),
            gave_up: gave_up.map(Into::into),
            stopped,
            ..IndexReport::default()
        };
        let failed = |report: &IndexReport| report.failed.keys().copied().collect::<Vec<_>>();
        let mut report = run(&[1, 2], None, false);
        report.add(run(&[2], None, false));
        assert_eq!(failed(&report), [2], "paper 1 was indexed since");
        report.add(run(&[3], Some("3 in a row"), false));
        assert_eq!(failed(&report), [2, 3], "a run that gave up clears nothing");
        report.add(run(&[], None, true));
        assert_eq!(failed(&report), [2, 3], "nor does a stopped one");
        assert!(report.gave_up.is_some() && report.stopped);
        report.add(run(&[3], None, false));
        assert_eq!((failed(&report), report.gave_up), (vec![3], None));
        assert_eq!(report.indexed, 5);
    }

    #[test]
    fn halfvec_literals_are_bracketed_lists() {
        assert_eq!(halfvec_literal(&[0.5, -1.0, 0.0]), "[0.5,-1,0]");
    }

    #[test]
    fn converter_labels_name_their_format() {
        assert!(
            jats_converter().starts_with("jats-"),
            "{}",
            jats_converter()
        );
        assert!(pdf_converter().starts_with("pdf-"), "{}", pdf_converter());
        assert_ne!(jats_converter(), ABSTRACT_CONVERTER);
    }
}
