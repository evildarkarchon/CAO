//! The Application Log: the `log` facade's sink owned by `cao-gui` (ADR-0005).
//!
//! Each Profile session writes to `logs/<profile>/yy.MM.dd.hh.mm.html` with a
//! UTF-8 BOM and `<style>` header written only when the file receives its first
//! record, one HTML-escaped `<br><font color=…>` record per write in the info
//! or debug layout (ending with `\n`), and numbered rotation into
//! `name.1.html` … `name.999.html` once the live file passes
//! [`ApplicationLog::MAX_FILE_SIZE`]. One handle serves both layouts, so
//! toggling debug logging between runs keeps logging to the same file.
//!
//! Startup bootstraps the sink with [`ApplicationLog::open`] and
//! [`ApplicationLog::install`]; Profile selection and Optimization Run start
//! call [`ApplicationLog::redirect`], and a run refuses to start when opening
//! its log file fails.
//!
//! Each record is formatted once: HTML goes to the file and a plain [`LogLine`]
//! goes to the Log tab through a [`LogFeed`], which retains the session's
//! newest [`ApplicationLog::MAX_FEED_ROWS`] rows from bootstrap onward.

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::mem;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use chrono::NaiveDateTime;
use log::{Level, LevelFilter, Log, Metadata, Record};

/// The live file plus `name.1.html` … `name.999.html`.
const MAX_FILES: u32 = 1_000;

/// UTF-8 BOM and spacing header, written only into an empty file with its first
/// record.
const HEADER: &str = "\u{feff}<style>html{line-height:1.5rem}pre{line-height:1rem}</style>";

/// The local wall-clock time a record is stamped with.
type Clock = fn() -> NaiveDateTime;

/// The Application Log's path for a Profile selected at `at`:
/// `<app_dir>/logs/<profile>/yy.MM.dd.hh.mm.html`. All runs of that Profile
/// session append to it; two launches in one minute share it.
fn log_path(app_dir: &Path, profile: &str, at: NaiveDateTime) -> PathBuf {
    app_dir
        .join("logs")
        .join(profile)
        .join(format!("{}.html", at.format("%y.%m.%d.%H.%M")))
}

/// [`log_path`] stamped now, called when a Profile is selected or bootstrapped.
pub(crate) fn stamp_log_path(app_dir: &Path, profile: &str) -> PathBuf {
    log_path(app_dir, profile, local_now())
}

fn local_now() -> NaiveDateTime {
    chrono::Local::now().naive_local()
}

/// The Application Log file could not be opened. At bootstrap `main` reports it
/// and exits; at an Optimization Run's redirect the run is not started.
#[derive(Debug, thiserror::Error)]
pub enum LogError {
    /// The file or its `logs/<profile>/` folder could not be created or opened.
    #[error("cannot open the log file at `{}`: {source}", path.display())]
    Open {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
}

/// One Log tab row: the file's line without markup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogLine {
    /// The record's level, which picks the row's colour (`Trace` is formatted
    /// as `VERB`).
    pub(crate) severity: Level,
    /// The line as the file has it, unescaped: timestamp, severity token, the
    /// debug layout's `{module::path@line}`, and the message.
    pub(crate) text: String,
}

/// What a [`LogFeed`] collected since the last drain.
#[derive(Debug, Default)]
pub(crate) struct FeedUpdate {
    /// The tab must drop its log rows before appending `lines`: the feed was
    /// just attached, or a redirect moved to a new file.
    pub(crate) reset: bool,
    /// The rows logged since the last drain, oldest first, at most
    /// [`ApplicationLog::MAX_FEED_ROWS`] of the newest.
    pub(crate) lines: Vec<LogLine>,
}

/// The Log tab's end of the sink, made by [`ApplicationLog::subscribe`].
pub(crate) struct LogFeed {
    subscriber: Arc<Subscriber>,
}

impl LogFeed {
    /// Takes the queued rows. The next queued row signals the wake callback again.
    pub(crate) fn drain(&self) -> FeedUpdate {
        let mut pending = self.subscriber.lock();
        FeedUpdate {
            reset: mem::take(&mut pending.reset),
            lines: mem::take(&mut pending.lines).into(),
        }
    }
}

/// The attached feed's queue.
///
/// Lock order: the sink's state lock, then `pending`. The sink takes `pending`
/// only while holding its state lock; [`LogFeed::drain`] takes `pending` alone
/// and must never reach for the sink's lock.
struct Subscriber {
    pending: Mutex<Pending>,
    wake: Box<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
struct Pending {
    reset: bool,
    lines: VecDeque<LogLine>,
}

impl Subscriber {
    /// A poisoned lock is recovered: every change to the queue is a single
    /// push, clear or take, so a panic cannot leave it half-updated.
    fn lock(&self) -> MutexGuard<'_, Pending> {
        self.pending.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Applies `change` and reports whether the queue just went from empty to
    /// non-empty, which is the only time the wake callback is due.
    fn needs_wake_after(&self, change: impl FnOnce(&mut Pending)) -> bool {
        let mut pending = self.lock();
        let was_idle = !pending.reset && pending.lines.is_empty();
        change(&mut pending);
        was_idle
    }
}

/// The process's Application Log sink: writes rolling HTML log files under
/// `logs/<profile>/yy.MM.dd.hh.mm.html` and retains the newest session rows for
/// the Log tab.
pub struct ApplicationLog {
    state: Mutex<State>,
    clock: Clock,
    /// Whether this is the process's `log` sink, so a redirect also moves the
    /// facade's max level. A sink that isn't installed must not touch it.
    installed: AtomicBool,
}

/// Everything a redirect swaps, under the sink's single lock.
struct State {
    file: RollingFile,
    /// Debug logging: the debug layout at the verbose level, rather than the
    /// info layout at the info level.
    debug: bool,
    /// The session's rows from bootstrap onward, replayed when a feed attaches.
    history: VecDeque<LogLine>,
    subscriber: Option<Arc<Subscriber>>,
}

impl ApplicationLog {
    /// The live file rolls before a write that finds it larger than this,
    /// except on the first write after opening an existing file.
    pub const MAX_FILE_SIZE: u64 = 250_000;

    /// The newest Log tab rows the sink retains and replays across the session.
    pub const MAX_FEED_ROWS: usize = 10_000;

    /// Opens `path` for appending, creating its folder, at the info level or,
    /// with `debug`, the verbose level and debug layout.
    ///
    /// # Errors
    /// [`LogError::Open`] when the folder or file cannot be created or opened.
    pub fn open(path: &Path, debug: bool) -> Result<Self, LogError> {
        Self::open_with_clock(path, debug, local_now)
    }

    /// [`ApplicationLog::open`] with the clock that stamps each record, so tests
    /// can pin the timestamps.
    fn open_with_clock(path: &Path, debug: bool, clock: Clock) -> Result<Self, LogError> {
        Ok(Self {
            state: Mutex::new(State {
                file: RollingFile::open(path)?,
                debug,
                history: VecDeque::new(),
                subscriber: None,
            }),
            clock,
            installed: AtomicBool::new(false),
        })
    }

    /// Makes this the process's `log` sink for the rest of its life and sets
    /// the facade's max level to match.
    ///
    /// # Errors
    /// [`log::SetLoggerError`] when a sink is already installed; this one is
    /// then leaked unused.
    pub(crate) fn install(self) -> Result<&'static Self, log::SetLoggerError> {
        let sink: &'static Self = Box::leak(Box::new(self));
        log::set_logger(sink)?;
        // Under the lock, so a concurrent redirect cannot leave a stale level.
        let state = sink.lock();
        sink.installed.store(true, Ordering::SeqCst);
        log::set_max_level(level_for(state.debug));
        Ok(sink)
    }

    /// Points the log at a Profile session's file and debug choice.
    ///
    /// A new path opens that file first; only then are the handle, layout and
    /// level swapped, and the feed cleared. The same path keeps its handle, so
    /// no header repeats.
    ///
    /// # Errors
    /// [`LogError::Open`] when a new path cannot be opened. Nothing is swapped,
    /// and an Optimization Run must not start.
    pub(crate) fn redirect(&self, path: &Path, debug: bool) -> Result<(), LogError> {
        let mut state = self.lock();
        let mut to_wake = None;
        if state.file.path != path {
            state.file = RollingFile::open(path)?;
            state.history.clear();
            if let Some(subscriber) = &state.subscriber
                && subscriber.needs_wake_after(|pending| {
                    pending.reset = true;
                    pending.lines.clear();
                })
            {
                to_wake = Some(Arc::clone(subscriber));
            }
        }
        state.debug = debug;
        if self.installed.load(Ordering::SeqCst) {
            log::set_max_level(level_for(debug));
        }
        drop(state);
        wake(to_wake);
        Ok(())
    }

    /// The file the log is writing to.
    pub fn path(&self) -> PathBuf {
        self.lock().file.path.clone()
    }

    /// Attaches the Log tab's feed, replacing any earlier one, which then stops
    /// receiving rows. The session's rows are queued at once as a reset.
    ///
    /// `wake` is called, from whichever thread logged, each time the feed's
    /// queue goes from empty to non-empty; the GUI schedules a drain on its
    /// event loop there. It runs outside the sink's locks, so it may log.
    pub(crate) fn subscribe(&self, wake: impl Fn() + Send + Sync + 'static) -> LogFeed {
        let mut state = self.lock();
        let subscriber = Arc::new(Subscriber {
            pending: Mutex::new(Pending {
                reset: true,
                lines: state.history.clone(),
            }),
            wake: Box::new(wake),
        });
        state.subscriber = Some(Arc::clone(&subscriber));
        drop(state);
        (subscriber.wake)();
        LogFeed { subscriber }
    }

    /// A poisoned lock is recovered: the state is only ever replaced whole, so
    /// a panic mid-record cannot leave it half-written, and `log` must not panic.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Log for ApplicationLog {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= level_for(self.lock().debug)
    }

    fn log(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        // Format the message before taking the lock so a `Display` impl that
        // logs cannot deadlock and one that panics cannot poison the lock.
        // A `Display` error keeps what it wrote.
        let mut message = String::new();
        let _ = write!(message, "{}", record.args());

        let mut state = self.lock();
        // Rechecked: a redirect may have lowered the level since `enabled`.
        if record.level() > level_for(state.debug) {
            return;
        }
        // The layout is applied under the lock, so a concurrent redirect cannot
        // put one layout's line into the other's file.
        let line = LogLine {
            severity: record.level(),
            text: plain_text(state.debug, record, &message, (self.clock)()),
        };
        // A failed write or roll is swallowed; the Log tab still gets the row.
        state.file.write(html_line(&line).as_bytes());
        push_capped(&mut state.history, line.clone());
        let to_wake = state
            .subscriber
            .as_ref()
            .filter(|subscriber| {
                subscriber.needs_wake_after(|pending| push_capped(&mut pending.lines, line))
            })
            .cloned();
        drop(state);
        wake(to_wake);
    }

    /// Nothing to do: every record is one unbuffered write.
    fn flush(&self) {}
}

/// Calls a subscriber's wake callback, after the caller has released the
/// sink's locks so a callback that logs cannot deadlock.
fn wake(subscriber: Option<Arc<Subscriber>>) {
    if let Some(subscriber) = subscriber {
        (subscriber.wake)();
    }
}

fn push_capped(rows: &mut VecDeque<LogLine>, line: LogLine) {
    if rows.len() == ApplicationLog::MAX_FEED_ROWS {
        rows.pop_front();
    }
    rows.push_back(line);
}

/// Verbose (`trace!`) and up with debug logging; info and up without.
fn level_for(debug: bool) -> LevelFilter {
    if debug {
        LevelFilter::Trace
    } else {
        LevelFilter::Info
    }
}

/// Severity token and HTML colour for each log level (`Trace` formats as `VERB`).
fn style(level: Level) -> (&'static str, &'static str) {
    match level {
        Level::Error => ("ERROR", "Red"),
        Level::Warn => ("WARN", "Orange"),
        Level::Info => ("INFO", "Green"),
        Level::Debug => ("DEBUG", "Blue"),
        Level::Trace => ("VERB", "Purple"),
    }
}

/// The record's line without markup, in the debug layout or info layout.
fn plain_text(debug: bool, record: &Record<'_>, message: &str, at: NaiveDateTime) -> String {
    let (token, _) = style(record.level());
    if debug {
        // Left-pad the severity token to five characters directly before `{`.
        format!(
            "{} {token:<5}{{{}@{}}} {message}",
            at.format("%Y-%m-%d %H:%M:%S%.3f"),
            record.module_path().unwrap_or(record.target()),
            record.line().unwrap_or(0),
        )
    } else {
        format!("{} [{token}] {message}", at.format("%Y-%m-%d %H:%M:%S"))
    }
}

/// The file's bytes for one row. The timestamp, token and module path hold no
/// markup, so escaping the whole line escapes exactly the message.
fn html_line(line: &LogLine) -> String {
    let (_, colour) = style(line.severity);
    let mut html = format!("<br><font color={colour}>");
    for ch in line.text.chars() {
        match ch {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            _ => html.push(ch),
        }
    }
    html.push_str("</font>\n");
    html
}

/// The live log file and numbered chunk rotation over it.
struct RollingFile {
    path: PathBuf,
    /// `None` after a roll could not reopen the live file; the next record
    /// tries again.
    file: Option<File>,
    size: u64,
    /// Skips the size check on the first write after opening an existing file,
    /// so a reopened oversized file accepts one record before rolling.
    first_write: bool,
}

impl RollingFile {
    /// Creates the file's folder and opens the file immediately so an
    /// unopenable path fails up front rather than on the first record.
    fn open(path: &Path) -> Result<Self, LogError> {
        let mut rolling = Self {
            path: path.to_owned(),
            file: None,
            size: 0,
            first_write: true,
        };
        let opened = match path.parent() {
            Some(folder) => std::fs::create_dir_all(folder),
            None => Ok(()),
        }
        .and_then(|()| rolling.reopen());
        opened.map(|()| rolling).map_err(|source| LogError::Open {
            path: path.to_owned(),
            source,
        })
    }

    /// Opens the live file for appending and takes its size.
    fn reopen(&mut self) -> io::Result<()> {
        let file = OpenOptions::new()
            .append(true)
            .create(true)
            .open(&self.path)?;
        self.size = file.metadata()?.len();
        self.file = Some(file);
        Ok(())
    }

    /// Writes one record in one unbuffered write, so a reader sees it at once
    /// and a crash loses nothing. Failures are swallowed.
    fn write(&mut self, record: &[u8]) {
        if !mem::take(&mut self.first_write)
            && self.file.is_some()
            && self.size > ApplicationLog::MAX_FILE_SIZE
        {
            self.roll();
        }
        // A failed reopen is retried by the next record.
        if self.file.is_none() && self.reopen().is_err() {
            return;
        }
        // Write the header into an empty file together with its first record so
        // a session that logs nothing leaves an empty file, and a failed header
        // write retries with the next record rather than landing mid-file.
        let bytes = if self.size == 0 {
            [HEADER.as_bytes(), record].concat()
        } else {
            record.to_vec()
        };
        if let Some(file) = &mut self.file
            && file.write_all(&bytes).is_ok()
        {
            self.size += bytes.len() as u64;
        }
    }

    /// Shifts `name.N.html` to `name.N+1.html`, dropping the oldest, then
    /// starts a fresh live file. Only files that exist are renamed.
    fn roll(&mut self) {
        self.file = None;
        // A missing oldest chunk is the usual case.
        let _ = std::fs::remove_file(self.numbered(MAX_FILES - 1));
        for n in (0..MAX_FILES - 1).rev() {
            let from = self.numbered(n);
            if from.exists() {
                let _ = std::fs::rename(&from, self.numbered(n + 1));
            }
        }
        // A failure leaves no handle, and the next record retries.
        let _ = self.reopen();
    }

    /// `name.N.html`, or the live file's own path for 0.
    fn numbered(&self, n: u32) -> PathBuf {
        if n == 0 {
            return self.path.clone();
        }
        let mut name = self.path.file_stem().unwrap_or_default().to_owned();
        name.push(format!(".{n}"));
        if let Some(extension) = self.path.extension() {
            name.push(".");
            name.push(extension);
        }
        self.path.with_file_name(name)
    }
}

#[cfg(test)]
mod tests {
    //! Deterministic Application Log sink tests driven through `log::Log` on a
    //! standalone sink (not installed globally), covering HTML formatting,
    //! filtering, rotation, redirects, failure handling, and the Log tab feed.

    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use chrono::{NaiveDate, NaiveDateTime};
    use log::{Level, Log, Record};

    use super::*;

    /// A fresh, empty scratch directory under the system temp directory for one
    /// unit test (`CARGO_TARGET_TMPDIR` is not defined for library unit tests).
    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("cao-gui-unit")
            .join("application_log")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// The fixed instant every record is stamped with: 2026-10-08 14:03:07.042.
    fn fixed_clock() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 10, 8)
            .unwrap()
            .and_hms_milli_opt(14, 3, 7, 42)
            .unwrap()
    }

    fn open(path: &Path, debug: bool) -> ApplicationLog {
        ApplicationLog::open_with_clock(path, debug, fixed_clock).unwrap()
    }

    /// Sends one record from `cao_core::run`, line 42, as a `log!` macro there would.
    fn emit(sink: &ApplicationLog, level: Level, message: &str) {
        sink.log(
            &Record::builder()
                .level(level)
                .target("cao_core::run")
                .module_path(Some("cao_core::run"))
                .line(Some(42))
                .args(format_args!("{message}"))
                .build(),
        );
    }

    fn read(path: &Path) -> String {
        String::from_utf8(std::fs::read(path).unwrap()).unwrap()
    }

    fn texts(lines: &[LogLine]) -> Vec<&str> {
        lines.iter().map(|line| line.text.as_str()).collect()
    }

    /// A subscriber whose wake callback only counts how often it was signalled.
    fn counting_subscriber(sink: &ApplicationLog) -> (LogFeed, Arc<AtomicUsize>) {
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let feed = sink.subscribe(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        (feed, wakes)
    }

    #[test]
    fn the_info_layout_writes_escaped_html_with_a_newline_per_record() {
        let path = scratch_dir("log-golden-info").join("26.10.08.14.03.html");
        let sink = open(&path, false);

        emit(&sink, Level::Error, "a < b & c > d");
        emit(&sink, Level::Warn, "careful");
        emit(&sink, Level::Info, "Profiles found: SSE");

        let expected = [
            HEADER,
            "<br><font color=Red>2026-10-08 14:03:07 [ERROR] a &lt; b &amp; c &gt; d</font>\n",
            "<br><font color=Orange>2026-10-08 14:03:07 [WARN] careful</font>\n",
            "<br><font color=Green>2026-10-08 14:03:07 [INFO] Profiles found: SSE</font>\n",
        ]
        .concat();
        assert_eq!(read(&path), expected);
    }

    #[test]
    fn the_debug_layout_writes_escaped_html_with_the_module_path_and_line() {
        let path = scratch_dir("log-golden-debug").join("26.10.08.14.03.html");
        let sink = open(&path, true);

        emit(&sink, Level::Error, "failed");
        emit(&sink, Level::Warn, "careful");
        emit(&sink, Level::Info, "started");
        emit(&sink, Level::Debug, "detail");
        emit(&sink, Level::Trace, "x<y>");

        // The severity token is left-padded to five characters directly before `{`.
        let expected = [
            HEADER,
            "<br><font color=Red>2026-10-08 14:03:07.042 ERROR{cao_core::run@42} failed</font>\n",
            "<br><font color=Orange>2026-10-08 14:03:07.042 WARN {cao_core::run@42} careful</font>\n",
            "<br><font color=Green>2026-10-08 14:03:07.042 INFO {cao_core::run@42} started</font>\n",
            "<br><font color=Blue>2026-10-08 14:03:07.042 DEBUG{cao_core::run@42} detail</font>\n",
            "<br><font color=Purple>2026-10-08 14:03:07.042 VERB {cao_core::run@42} x&lt;y&gt;</font>\n",
        ]
        .concat();
        assert_eq!(read(&path), expected);
    }

    #[test]
    fn the_info_level_writes_neither_debug_nor_verbose_records() {
        let path = scratch_dir("log-info-filter").join("log.html");
        let sink = open(&path, false);
        let (feed, _wakes) = counting_subscriber(&sink);

        emit(&sink, Level::Debug, "hidden debug");
        emit(&sink, Level::Trace, "hidden verbose");
        emit(&sink, Level::Info, "shown");

        let file = read(&path);
        assert!(!file.contains("hidden"), "{file}");
        assert!(file.contains("shown"), "{file}");
        assert_eq!(
            texts(&feed.drain().lines),
            ["2026-10-08 14:03:07 [INFO] shown"]
        );
    }

    #[test]
    fn a_file_that_already_has_records_gets_no_second_header() {
        let path = scratch_dir("log-append").join("log.html");
        emit(&open(&path, false), Level::Info, "first launch");
        emit(&open(&path, false), Level::Info, "second launch");

        let expected = [
            HEADER,
            "<br><font color=Green>2026-10-08 14:03:07 [INFO] first launch</font>\n",
            "<br><font color=Green>2026-10-08 14:03:07 [INFO] second launch</font>\n",
        ]
        .concat();
        assert_eq!(read(&path), expected);
    }

    #[test]
    fn opening_creates_the_profile_log_folder() {
        let app = scratch_dir("log-creates-folder");
        let path = log_path(&app, "SSE", fixed_clock());
        assert_eq!(
            path,
            app.join("logs").join("SSE").join("26.10.08.14.03.html")
        );

        let sink = open(&path, false);
        emit(&sink, Level::Info, "hello");

        assert!(read(&path).contains("hello"));
    }

    #[test]
    fn the_gui_stamps_the_profiles_log_path_with_the_current_minute() {
        let app = scratch_dir("log-stamp");
        let before = chrono::Local::now().naive_local();
        let stamped = stamp_log_path(&app, "SSE");
        let after = chrono::Local::now().naive_local();

        // The minute may turn between the two readings.
        assert!(
            stamped == log_path(&app, "SSE", before) || stamped == log_path(&app, "SSE", after),
            "{}",
            stamped.display()
        );
    }

    #[test]
    fn a_session_that_logs_nothing_leaves_an_empty_file() {
        let dir = scratch_dir("log-empty-session");
        let startup = dir.join("startup.html");
        let run = dir.join("run.html");
        let sink = open(&startup, false);

        // The header is written with a file's first record, not when it opens.
        sink.redirect(&run, false).unwrap();

        assert_eq!(read(&startup), "");
        assert_eq!(read(&run), "");
    }

    #[test]
    fn reopening_an_oversized_file_rolls_only_after_its_first_record() {
        let dir = scratch_dir("log-reopen-oversized");
        let path = dir.join("log.html");
        let earlier = [HEADER, &"x".repeat(ApplicationLog::MAX_FILE_SIZE as usize)].concat();
        std::fs::write(&path, &earlier).unwrap();

        // The size check is skipped on the first write after opening a file.
        let sink = open(&path, false);
        emit(&sink, Level::Info, "first");
        assert!(!dir.join("log.1.html").exists());
        emit(&sink, Level::Info, "second");

        assert_eq!(
            read(&dir.join("log.1.html")),
            [
                earlier.as_str(),
                "<br><font color=Green>2026-10-08 14:03:07 [INFO] first</font>\n"
            ]
            .concat()
        );
        assert_eq!(
            read(&path),
            [
                HEADER,
                "<br><font color=Green>2026-10-08 14:03:07 [INFO] second</font>\n"
            ]
            .concat()
        );
    }

    #[test]
    fn the_log_rolls_past_the_size_limit_into_numbered_files() {
        let dir = scratch_dir("log-rotation");
        let path = dir.join("log.html");
        // Older chunks shift up by one; the oldest kept chunk (999) falls off.
        std::fs::write(dir.join("log.1.html"), "chunk one").unwrap();
        std::fs::write(dir.join("log.998.html"), "chunk 998").unwrap();
        std::fs::write(dir.join("log.999.html"), "chunk 999").unwrap();

        let sink = open(&path, false);
        let big = "x".repeat(10_000);
        // The size is checked before each write, so the record that passes the
        // limit still lands in the old chunk.
        while std::fs::metadata(&path).unwrap().len() <= ApplicationLog::MAX_FILE_SIZE {
            emit(&sink, Level::Info, &big);
        }
        let full = read(&path);
        emit(&sink, Level::Info, "after the roll");

        assert_eq!(read(&dir.join("log.1.html")), full);
        assert_eq!(read(&dir.join("log.2.html")), "chunk one");
        assert_eq!(read(&dir.join("log.999.html")), "chunk 998");
        assert!(!dir.join("log.998.html").exists());
        assert_eq!(
            read(&path),
            [
                HEADER,
                "<br><font color=Green>2026-10-08 14:03:07 [INFO] after the roll</font>\n"
            ]
            .concat()
        );
    }

    #[test]
    fn toggling_debug_logging_between_runs_keeps_logging_to_the_same_file() {
        let path = scratch_dir("log-debug-toggle").join("log.html");
        let sink = open(&path, false);
        emit(&sink, Level::Info, "first run");

        sink.redirect(&path, true).unwrap();
        emit(&sink, Level::Debug, "second run");

        sink.redirect(&path, false).unwrap();
        emit(&sink, Level::Debug, "third run hidden");
        emit(&sink, Level::Info, "third run");

        let expected = [
            HEADER,
            "<br><font color=Green>2026-10-08 14:03:07 [INFO] first run</font>\n",
            "<br><font color=Blue>2026-10-08 14:03:07.042 DEBUG{cao_core::run@42} second run</font>\n",
            "<br><font color=Green>2026-10-08 14:03:07 [INFO] third run</font>\n",
        ]
        .concat();
        assert_eq!(read(&path), expected);
    }

    #[test]
    fn a_redirect_to_a_new_path_writes_there_and_leaves_the_old_file_alone() {
        let app = scratch_dir("log-redirect");
        let first = log_path(&app, "SSE", fixed_clock());
        let second = app.join("logs").join("FO4").join("26.10.08.14.05.html");
        let sink = open(&first, false);
        emit(&sink, Level::Info, "startup");

        sink.redirect(&second, false).unwrap();
        emit(&sink, Level::Info, "run");

        assert_eq!(sink.path(), second);
        assert!(!read(&first).contains("run"));
        assert_eq!(
            read(&second),
            [
                HEADER,
                "<br><font color=Green>2026-10-08 14:03:07 [INFO] run</font>\n"
            ]
            .concat()
        );
    }

    #[test]
    fn a_log_file_that_cannot_be_opened_fails_the_bootstrap() {
        let dir = scratch_dir("log-bootstrap-failure");
        std::fs::write(dir.join("logs"), "a file where the folder should be").unwrap();
        let path = dir.join("logs").join("SSE").join("log.html");

        let error = ApplicationLog::open(&path, false)
            .err()
            .expect("bootstrap must fail");

        let LogError::Open { path: failed, .. } = &error;
        assert_eq!(failed, &path);
        assert!(error.to_string().contains("log.html"), "{error}");
    }

    #[test]
    fn a_redirect_that_cannot_open_its_file_refuses_and_keeps_the_current_log() {
        let dir = scratch_dir("log-redirect-failure");
        let path = dir.join("log.html");
        std::fs::write(dir.join("blocked"), "a file where the folder should be").unwrap();
        let unopenable = dir.join("blocked").join("log.html");
        let sink = open(&path, false);
        let (feed, _wakes) = counting_subscriber(&sink);
        emit(&sink, Level::Info, "before");

        let error = sink
            .redirect(&unopenable, true)
            .expect_err("redirect must fail");

        assert!(error.to_string().contains("log.html"), "{error}");
        // Nothing was swapped: same file, same info layout, same Log tab rows.
        emit(&sink, Level::Debug, "still info level");
        emit(&sink, Level::Info, "after");
        assert_eq!(sink.path(), path);
        let file = read(&path);
        assert!(file.contains("[INFO] after"), "{file}");
        assert!(!file.contains("still info level"), "{file}");
        let update = feed.drain();
        assert_eq!(
            texts(&update.lines),
            [
                "2026-10-08 14:03:07 [INFO] before",
                "2026-10-08 14:03:07 [INFO] after"
            ]
        );
    }

    #[test]
    fn a_reader_opening_the_file_mid_run_sees_every_record_so_far() {
        let path = scratch_dir("log-mid-run").join("log.html");
        let sink = open(&path, false);

        for n in 0..20 {
            emit(&sink, Level::Info, &format!("record {n}"));
            // The sink is still alive and holds its handle: nothing is buffered.
            let file = read(&path);
            assert!(file.ends_with(&format!("record {n}</font>\n")), "{file}");
        }
    }

    #[test]
    fn a_record_that_panics_while_formatting_does_not_stop_later_records() {
        struct Panics;
        impl std::fmt::Display for Panics {
            fn fmt(&self, _: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                panic!("a message that cannot be formatted")
            }
        }
        let path = scratch_dir("log-poisoned").join("log.html");
        let sink = open(&path, false);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            sink.log(
                &Record::builder()
                    .level(Level::Info)
                    .args(format_args!("{}", Panics))
                    .build(),
            );
        }));
        assert!(panicked.is_err());
        emit(&sink, Level::Info, "after the panic");

        assert!(read(&path).ends_with("[INFO] after the panic</font>\n"));
    }

    #[test]
    fn attaching_replays_startup_records_and_signals_once_until_drained() {
        let path = scratch_dir("log-feed-replay").join("log.html");
        let sink = open(&path, true);
        emit(&sink, Level::Info, "startup");
        emit(&sink, Level::Error, "startup error");

        let (feed, wakes) = counting_subscriber(&sink);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);

        emit(&sink, Level::Warn, "queued");
        assert_eq!(wakes.load(Ordering::SeqCst), 1, "already signalled");

        let FeedUpdate { reset, lines } = feed.drain();
        assert!(reset, "the replay replaces whatever the tab showed");
        assert_eq!(
            lines
                .iter()
                .map(|line| (line.severity, line.text.as_str()))
                .collect::<Vec<_>>(),
            [
                (
                    Level::Info,
                    "2026-10-08 14:03:07.042 INFO {cao_core::run@42} startup"
                ),
                (
                    Level::Error,
                    "2026-10-08 14:03:07.042 ERROR{cao_core::run@42} startup error"
                ),
                (
                    Level::Warn,
                    "2026-10-08 14:03:07.042 WARN {cao_core::run@42} queued"
                ),
            ]
        );

        emit(&sink, Level::Info, "after drain");
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
        let update = feed.drain();
        assert!(!update.reset);
        assert_eq!(
            texts(&update.lines),
            ["2026-10-08 14:03:07.042 INFO {cao_core::run@42} after drain"]
        );
        // Nothing new: an empty update, and no further signal.
        let empty = feed.drain();
        assert!(!empty.reset && empty.lines.is_empty());
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_feed_keeps_the_newest_rows_across_rotation_up_to_the_cap() {
        let path = scratch_dir("log-feed-cap").join("log.html");
        let sink = open(&path, false);
        let total = ApplicationLog::MAX_FEED_ROWS + 5;
        for n in 0..total {
            emit(
                &sink,
                Level::Info,
                &format!("record {n} {}", "y".repeat(40)),
            );
        }
        assert!(path.with_file_name("log.1.html").exists(), "the log rolled");

        let (feed, _wakes) = counting_subscriber(&sink);
        let lines = feed.drain().lines;

        assert_eq!(lines.len(), ApplicationLog::MAX_FEED_ROWS);
        assert!(lines[0].text.contains("record 5 "), "{}", lines[0].text);
        assert!(
            lines[ApplicationLog::MAX_FEED_ROWS - 1]
                .text
                .contains(&format!("record {} ", total - 1))
        );
    }

    #[test]
    fn a_redirect_to_a_new_path_clears_the_feed_but_the_same_path_does_not() {
        let dir = scratch_dir("log-feed-redirect");
        let path = dir.join("log.html");
        let sink = open(&path, false);
        emit(&sink, Level::Info, "startup");
        let (feed, wakes) = counting_subscriber(&sink);
        feed.drain();

        sink.redirect(&path, true).unwrap();
        emit(&sink, Level::Info, "same file");
        let update = feed.drain();
        assert!(!update.reset);
        assert_eq!(update.lines.len(), 1);

        sink.redirect(&dir.join("other.html"), false).unwrap();
        assert_eq!(wakes.load(Ordering::SeqCst), 3, "the clear alone signals");
        emit(&sink, Level::Info, "new file");
        let update = feed.drain();
        assert!(update.reset);
        assert_eq!(
            texts(&update.lines),
            ["2026-10-08 14:03:07 [INFO] new file"]
        );

        // A later subscriber replays only the new file's session.
        let (late, _late_wakes) = counting_subscriber(&sink);
        assert_eq!(
            texts(&late.drain().lines),
            ["2026-10-08 14:03:07 [INFO] new file"]
        );
    }
}
