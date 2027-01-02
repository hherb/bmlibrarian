//! `bml library …`: bring the library up to date (medRxiv, or its Europe PMC
//! topic), show what it holds, and schedule updates.

use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use bml_db::library::{load_library, Library};
use bml_library::fulltext::FulltextEnd;
use bml_library::status::library_status;
use bml_library::topics::{library_source, set_topic, topic, LibrarySource, Topic, TOPICS};
use bml_library::{
    try_lock_worker, updated_within, Phase, PhaseSet, Pipeline, UpdateOptions, UpdateReport,
};
use bml_pgserver::envfile::{read_conn_info, APP_ENV_FILE_NAME};
use bml_pgserver::error::PgServerError;
use bml_pgserver::init::connect;
use bml_pgserver::schedule::{
    schedule_updates, unschedule_updates, update_log_path, DAILY_RUN_HOUR, WEEKLY_DAYS,
};
use chrono::NaiveDate;
use clap::{Subcommand, ValueEnum};
use postgres::error::SqlState;
use postgres::Client;

use crate::server::{say, EXIT_FAILED, EXIT_HEALTHY, EXIT_NOT_SET_UP};

/// Exit code of `update`: it stopped before its work was done (Ctrl-C, the
/// server asked us to slow down, no network, or another update holds the
/// lock); running it again carries on.
pub const EXIT_STOPPED_EARLY: u8 = 4;

/// `bml library …` subcommands.
#[derive(Subcommand)]
pub enum LibraryCommand {
    /// Bring the library up to date with medRxiv, or with its Europe PMC topic
    /// (safe to stop and run again).
    Update {
        /// The first day to download (default: the day last given with
        /// --from, else medRxiv's first day, or 1 January of the first topic year,
        /// 2021, for a topic library).
        /// The day given is remembered.
        #[arg(long, value_name = "YYYY-MM-DD")]
        from: Option<NaiveDate>,
        /// Make a new, empty library a Europe PMC topic library (an id from
        /// `bml_library::topics::TOPICS`); a library keeps the topic it has.
        #[arg(long, value_name = "TOPIC", value_parser = parse_topic)]
        topic: Option<&'static Topic>,
        /// Leave out a phase; repeatable.
        #[arg(long = "skip", value_enum, value_name = "PHASE")]
        skip: Vec<SkipPhase>,
        /// Do nothing if the last complete update is younger than DAYS days
        /// (what a scheduled run passes).
        #[arg(long, value_name = "DAYS",
              value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_SCHEDULE_DAYS)))]
        if_older_than: Option<u32>,
    },
    /// Show what the library holds and how the last update went.
    Status,
    /// Run updates automatically, or only when asked.
    #[command(subcommand)]
    Schedule(ScheduleWhen),
}

/// The longest schedule interval accepted, in days.
pub const MAX_SCHEDULE_DAYS: u32 = 365;

/// How long a scheduled update waits for the database to answer: at login it
/// may start before the server's own login entry has the server up (launchd
/// starts them in no order).
const SCHEDULED_CONNECT_WAIT: Duration = Duration::from_secs(2 * 60);
/// The pause between two of its tries.
const CONNECT_RETRY_PAUSE: Duration = Duration::from_secs(2);

/// `bml library schedule …`.
#[derive(Subcommand)]
pub enum ScheduleWhen {
    /// Once a week (the default schedule).
    Weekly,
    /// Every DAYS days.
    Every {
        /// Days between updates (1 is daily).
        #[arg(value_parser = clap::value_parser!(u32).range(1..=i64::from(MAX_SCHEDULE_DAYS)))]
        days: u32,
    },
    /// Only when you run `bml library update` (removes the schedule).
    Manual,
}

/// Phases a person may leave out.
#[derive(Clone, Copy, ValueEnum)]
pub enum SkipPhase {
    /// Paper details (medRxiv, or the topic's Europe PMC search), day by day.
    Metadata,
    /// Full text (JATS XML or PDF), paper by paper.
    Fulltext,
    /// Chunking and embedding for search.
    Index,
}

impl SkipPhase {
    fn phase(self) -> Phase {
        match self {
            SkipPhase::Metadata => Phase::Metadata,
            SkipPhase::Fulltext => Phase::Fulltext,
            SkipPhase::Index => Phase::Index,
        }
    }
}

/// Why a library command could not run.
#[derive(Debug, thiserror::Error)]
pub enum LibraryCliError {
    /// The library record could not be read.
    #[error(transparent)]
    Library(#[from] bml_db::library::LibraryError),
    /// The database settings could not be read.
    #[error(transparent)]
    PgServer(#[from] bml_pgserver::error::PgServerError),
    /// The worker lock could not be taken.
    #[error("could not take the library's update lock: {0}")]
    Lock(std::io::Error),
    /// Updating the schema failed.
    #[error("updating the library's database failed: {0}.")]
    Migrate(bml_db::MigrateError),
    /// A status query failed.
    #[error(transparent)]
    Pipeline(#[from] bml_library::PipelineError),
}

/// Run `command` with configuration in `config_dir`.
pub fn run(command: LibraryCommand, config_dir: &Path) -> Result<ExitCode, LibraryCliError> {
    let Some(library) = load_library(config_dir)? else {
        eprintln!("No library is set up yet. Run `bml setup` first.");
        return Ok(ExitCode::from(EXIT_NOT_SET_UP));
    };
    match command {
        LibraryCommand::Update {
            from,
            topic,
            skip,
            if_older_than,
        } => {
            let phases = skip
                .iter()
                .fold(PhaseSet::all(), |set, s| set.without(s.phase()));
            update(&library, config_dir, from, topic, phases, if_older_than)
        }
        LibraryCommand::Status => status(&library, config_dir),
        LibraryCommand::Schedule(when) => schedule(when, config_dir),
    }
}

fn schedule(when: ScheduleWhen, config_dir: &Path) -> Result<ExitCode, LibraryCliError> {
    let days = match when {
        ScheduleWhen::Weekly => WEEKLY_DAYS,
        ScheduleWhen::Every { days } => days,
        ScheduleWhen::Manual => {
            unschedule_updates()?;
            say!("Updates now run only when you run `bml library update`.");
            return Ok(ExitCode::from(EXIT_HEALTHY));
        }
    };
    let exe = std::env::current_exe().map_err(bml_pgserver::error::PgServerError::Io)?;
    schedule_updates(&exe, config_dir, days)?;
    say!(
        "The library will be brought up to date every {days} day(s) by {} (checked daily at \
         {DAILY_RUN_HOUR}:00{}; an unfinished update carries on the next day).",
        exe.display(),
        if cfg!(target_os = "macos") {
            " and at login"
        } else {
            ""
        }
    );
    match update_log_path(config_dir) {
        Some(log) => say!("Output goes to {}.", log.display()),
        None => say!("Scheduled runs keep no log here; `bml library status` shows how they went."),
    }
    Ok(ExitCode::from(EXIT_HEALTHY))
}

/// How long `update` waits for the database: `--if-older-than` is what the
/// schedulers pass; without it a person is told at once.
fn connect_wait(if_older_than: Option<u32>) -> Duration {
    if_older_than.map_or(Duration::ZERO, |_| SCHEDULED_CONNECT_WAIT)
}

/// Run `attempt` until it succeeds, pausing `pause` between tries; its last
/// error once `wait` has passed or `may_pass` says that waiting is no use.
fn try_for<T, E>(
    wait: Duration,
    pause: Duration,
    mut attempt: impl FnMut() -> Result<T, E>,
    mut may_pass: impl FnMut(&E) -> bool,
) -> Result<T, E> {
    let started = Instant::now();
    loop {
        match attempt() {
            Err(e) if started.elapsed() < wait && may_pass(&e) => std::thread::sleep(pause),
            result => return result,
        }
    }
}

/// Whether the server may only be starting: it did not answer, or said so
/// itself. Any other answer (a wrong password, no such database) is final.
fn may_be_starting(error: &PgServerError) -> bool {
    matches!(error, PgServerError::Connect { source, .. }
        if source.code().is_none_or(|code| *code == SqlState::CANNOT_CONNECT_NOW))
}

/// The library's database connection, or the exit code to return, after
/// waiting up to `wait` for the database to answer.
pub(crate) fn database(
    config_dir: &Path,
    wait: Duration,
) -> Result<Result<Client, ExitCode>, LibraryCliError> {
    let Some(info) =
        read_conn_info(&config_dir.join(APP_ENV_FILE_NAME)).map_err(PgServerError::from)?
    else {
        eprintln!("No database is set up yet. Run `bml setup` first.");
        return Ok(Err(ExitCode::from(EXIT_NOT_SET_UP)));
    };
    let mut told = false;
    let connected = try_for(
        wait,
        CONNECT_RETRY_PAUSE,
        || connect(&info),
        |error| {
            let starting = may_be_starting(error);
            if starting && !told {
                told = true;
                say!(
                    "The database does not answer yet; waiting up to {} seconds.",
                    wait.as_secs()
                );
            }
            starting
        },
    );
    match connected {
        Ok(client) => Ok(Ok(client)),
        Err(e) => {
            eprintln!("error: {e}. Is the database running? Try `bml server start`.");
            Ok(Err(ExitCode::from(EXIT_FAILED)))
        }
    }
}

fn update(
    library: &Library,
    config_dir: &Path,
    from: Option<NaiveDate>,
    topic: Option<&'static Topic>,
    phases: PhaseSet,
    if_older_than: Option<u32>,
) -> Result<ExitCode, LibraryCliError> {
    let Some(_lock) = try_lock_worker(&library.dir).map_err(LibraryCliError::Lock)? else {
        say!("An update is already running; this one stops (run it again later).");
        return Ok(ExitCode::from(EXIT_STOPPED_EARLY));
    };
    let mut db = match database(config_dir, connect_wait(if_older_than))? {
        Ok(db) => db,
        Err(code) => return Ok(code),
    };
    bml_db::migrate(&mut db).map_err(LibraryCliError::Migrate)?;
    if let Some(topic) = topic {
        if let Err(e) = set_topic(&mut db, topic) {
            eprintln!("{e}");
            return Ok(ExitCode::from(EXIT_FAILED));
        }
    }
    if let Some(days) = if_older_than {
        if updated_within(&mut db, days)? {
            say!("The library was brought up to date less than {days} day(s) ago; nothing to do.");
            return Ok(ExitCode::from(EXIT_HEALTHY));
        }
    }

    let stop = Arc::new(AtomicBool::new(false));
    let flag = stop.clone();
    // Ctrl-C, and (the `termination` feature) SIGTERM from a scheduler.
    if let Err(e) = ctrlc::set_handler(move || {
        flag.store(true, Ordering::Relaxed);
        eprintln!("Stopping after the paper in flight…");
    }) {
        eprintln!("warning: Ctrl-C will stop the update at once ({e})");
    }
    let pipeline = Pipeline::new(library.cache(), bml_setup::gguf_path(config_dir));
    let options = UpdateOptions {
        from,
        phases,
        stop: &stop,
    };
    let report = pipeline.update(&mut db, &options, &mut |p| {
        say!("[{}] {}", p.phase.as_str(), p.message);
    });
    summarise(&report);
    Ok(ExitCode::from(exit_code(&report)))
}

/// `update`'s exit code: a failure outranks stopping early.
fn exit_code(report: &UpdateReport) -> u8 {
    if report.failed() {
        EXIT_FAILED
    } else if report.stopped_early() {
        EXIT_STOPPED_EARLY
    } else {
        EXIT_HEALTHY
    }
}

fn summarise(report: &UpdateReport) {
    if let Some(m) = &report.metadata {
        say!(
            "Metadata: {} day(s) fetched, {} new, {} updated{}",
            m.days,
            m.added,
            m.merged,
            if m.stopped { " (stopped)" } else { "" }
        );
        for line in &m.errors {
            eprintln!("  {line} (fetched again next time)");
        }
        if m.rate_limited {
            say!("  The server asked us to slow down; the metadata carries on next run.");
        }
    }
    if let Some(f) = &report.fulltext {
        say!(
            "Full text: {} tried, {} JATS, {} PDF, {} abstract only ({} may pass, {} lasting), {} new version(s)",
            f.tried,
            f.jats,
            f.pdf,
            f.lasting + f.passing,
            f.passing,
            f.lasting,
            f.replaced
        );
        match &f.end {
            FulltextEnd::Done => {}
            FulltextEnd::Stopped | FulltextEnd::SliceOver => {
                say!("  Stopped; run again to carry on.");
            }
            FulltextEnd::NoNetwork => {
                say!(
                    "  No answer from the server several times; check the internet and run again."
                );
            }
            FulltextEnd::RateLimited { until } => {
                say!("  The server asked us to slow down; full text resumes after {until}.");
            }
        }
    }
    if let Some(i) = &report.index {
        say!(
            "Index: {} paper(s) indexed ({} with full text, {} whose full text could not be read), {} chunks{}",
            i.indexed,
            i.fulltext,
            i.unreadable,
            i.chunks,
            if i.stopped { " (stopped)" } else { "" }
        );
        for line in i.failed.values() {
            eprintln!("  {line} (tried again next time)");
        }
    }
    for (phase, message) in &report.failures {
        eprintln!("error: {} phase: {message}", phase.as_str());
    }
    if let Some(message) = &report.last_update_error {
        eprintln!("error: {message}");
    }
}

/// `--topic`'s parser: a preset id, else the list of ids.
fn parse_topic(id: &str) -> Result<&'static Topic, String> {
    topic(id).ok_or_else(|| {
        let ids: Vec<&str> = TOPICS.iter().map(|t| t.id).collect();
        format!("no topic {id:?}; the topics are: {}", ids.join(", "))
    })
}

/// The status line naming where the library downloads from.
fn source_line(source: &LibrarySource) -> String {
    match source {
        LibrarySource::Medrxiv => "Source: medRxiv".to_string(),
        LibrarySource::EuropePmc { topic_id, .. } => {
            let name = topic(topic_id).map_or(topic_id.as_str(), |t| t.name);
            format!("Source: Europe PMC, topic \"{name}\"")
        }
    }
}

fn status(library: &Library, config_dir: &Path) -> Result<ExitCode, LibraryCliError> {
    let mut db = match database(config_dir, Duration::ZERO)? {
        Ok(db) => db,
        Err(code) => return Ok(code),
    };
    bml_db::migrate(&mut db).map_err(LibraryCliError::Migrate)?;
    let s = library_status(&mut db, &library.cache())?;
    say!("Library: {}", library.dir.display());
    say!("{}", source_line(&library_source(&mut db)?));
    say!("Papers: {}", s.papers);
    say!(
        "Full text: {} JATS, {} PDF, {} abstract only, {} not tried yet, {} none offered",
        s.jats,
        s.pdf,
        s.abstract_only,
        s.not_tried,
        s.no_link
    );
    for r in &s.reasons {
        say!("  {:>7} {} ({})", r.papers, r.reason, r.kind);
    }
    say!(
        "Index: {} paper(s) indexed, {} to do, {} chunks",
        s.indexed,
        s.to_index,
        s.chunks
    );
    say!(
        "Metadata days: {} complete, {} to fetch again",
        s.days_complete,
        s.days_failed
    );
    say!(
        "Last complete update: {}",
        s.last_update.as_deref().unwrap_or("never")
    );
    if let Some(until) = &s.rate_limited_until {
        say!("Full text paused after a rate limit until {until}");
    }
    if s.pending_deletions > 0 {
        say!(
            "{} old file(s) waiting to be deleted (the next update tries again; check the documents folder if this stays)",
            s.pending_deletions
        );
    }
    if s.unreferenced_files > 0 {
        say!(
            "{} file(s) in the documents folder belong to no paper (kept)",
            s.unreferenced_files
        );
    }
    Ok(ExitCode::from(EXIT_HEALTHY))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_scheduled_run_tries_again_until_the_database_answers() {
        let mut tries = 0;
        let mut up_at_the_third = || {
            tries += 1;
            if tries == 3 {
                Ok(tries)
            } else {
                Err("refused")
            }
        };
        let wait = Duration::from_secs(60);
        assert_eq!(
            try_for(wait, Duration::ZERO, &mut up_at_the_third, |_| true),
            Ok(3)
        );
        // How often a database that stays down is tried.
        let tries = |wait, may_pass: bool| {
            let mut tries = 0;
            let down = try_for(
                wait,
                Duration::from_millis(1),
                || {
                    tries += 1;
                    Err::<(), _>("refused")
                },
                |_| may_pass,
            );
            assert_eq!(down, Err("refused"));
            tries
        };
        assert_eq!(tries(Duration::ZERO, true), 1, "no wait");
        assert_eq!(tries(wait, false), 1, "waiting is no use");
        assert!(tries(Duration::from_millis(50), true) > 1, "but it ends");
    }

    #[test]
    fn only_a_scheduled_update_waits_for_the_database() {
        assert_eq!(connect_wait(None), Duration::ZERO);
        assert_eq!(connect_wait(Some(7)), SCHEDULED_CONNECT_WAIT);
    }

    #[test]
    fn source_line_names_the_topic_or_medrxiv() {
        use bml_library::topics::LibrarySource;
        assert_eq!(source_line(&LibrarySource::Medrxiv), "Source: medRxiv");
        assert_eq!(
            source_line(&LibrarySource::EuropePmc {
                topic_id: "stroke".into(),
                query: "q".into(),
            }),
            "Source: Europe PMC, topic \"Stroke\""
        );
        assert_eq!(
            source_line(&LibrarySource::EuropePmc {
                topic_id: "retired-topic".into(),
                query: "q".into(),
            }),
            "Source: Europe PMC, topic \"retired-topic\""
        );
    }
    use bml_library::fulltext::FulltextReport;
    use bml_library::index::IndexReport;
    use bml_library::metadata::MetadataReport;

    #[test]
    fn a_failure_outranks_stopping_early() {
        let stopped = || FulltextReport {
            end: FulltextEnd::Stopped,
            ..FulltextReport::default()
        };
        assert_eq!(exit_code(&UpdateReport::default()), EXIT_HEALTHY);
        let early = UpdateReport {
            fulltext: Some(FulltextReport {
                end: FulltextEnd::RateLimited { until: "t".into() },
                ..FulltextReport::default()
            }),
            ..UpdateReport::default()
        };
        assert_eq!(exit_code(&early), EXIT_STOPPED_EARLY);
        let both = UpdateReport {
            fulltext: Some(stopped()),
            index: Some(IndexReport {
                failed: [(1, "paper 1".into())].into(),
                ..IndexReport::default()
            }),
            ..UpdateReport::default()
        };
        assert_eq!(exit_code(&both), EXIT_FAILED);
        let lasting = UpdateReport {
            fulltext: Some(FulltextReport {
                lasting: 3,
                ..FulltextReport::default()
            }),
            metadata: Some(MetadataReport {
                rate_limited: true,
                stopped: true,
                ..MetadataReport::default()
            }),
            ..UpdateReport::default()
        };
        assert_eq!(
            exit_code(&lasting),
            EXIT_STOPPED_EARLY,
            "abstract-only is not a failure"
        );
    }
}
