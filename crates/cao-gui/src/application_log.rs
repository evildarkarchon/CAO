//! The Application Log: the `log` facade's sink and Log tab feed owned by
//! `cao-gui` (ADR-0005).
//!
//! Each Profile session writes to `logs/<profile>/yy.MM.dd.hh.mm.html` with a
//! UTF-8 BOM and `<style>` header written only when the file receives its first
//! record, one HTML-escaped `<br><font color=…>` record per write in the info
//! or debug layout (ending with `\n`), and ascending O(1) rotation into
//! `name.<n>.html` (retaining up to 999 archived chunks alongside the live
//! file, and backing off exponentially by bytes written if renaming the live
//! file fails) once the live file passes [`ApplicationLog::MAX_FILE_SIZE`].
//! One handle serves both layouts, so toggling debug logging keeps writing to
//! the same file.
//!
//! Startup bootstraps the sink with [`ApplicationLog::open`] and
//! [`ApplicationLog::install`]; [`App::new`](crate::App::new) attaches it to
//! `MainWindow`'s Log tab with [`ApplicationLog::attach`]. Profile switches,
//! Optimization Run starts, and idle debug toggles update the sink atomically
//! through [`ApplicationLog::switch_profile`],
//! [`ApplicationLog::redirect_for_run`], and [`ApplicationLog::set_debug`].
//!
//! Each record is formatted once: HTML goes to the file and a plain row goes
//! to the Log tab, which retains the session's newest
//! [`ApplicationLog::MAX_FEED_ROWS`] rows above any GUI-only Run Evidence rows
//! shown by [`show_details`].

use std::collections::VecDeque;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::io::{self, Write as _};
use std::mem;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};

use cao_gui_ui::{LogRow, LogSeverity, LogTab, MainWindow};
use chrono::NaiveDateTime;
use log::{Level, LevelFilter, Log, Metadata, Record};
use slint::{ComponentHandle, Model, ModelRc, VecModel};

/// The live file plus up to 999 archived `name.<n>.html` chunks.
const MAX_FILES: usize = 1_000;

/// Maximum archived chunks retained alongside the live file.
const MAX_ARCHIVED_CHUNKS: usize = MAX_FILES - 1;

/// Maximum failed-roll backoff interval (16 × [`ApplicationLog::MAX_FILE_SIZE`]).
const MAX_ROLL_BACKOFF: u64 = 16 * ApplicationLog::MAX_FILE_SIZE;

/// UTF-8 BOM and spacing header, written only into an empty file with its first
/// record.
const HEADER: &str = "\u{feff}<style>html{line-height:1.5rem}pre{line-height:1rem}</style>";

/// The local wall-clock time a path or record is stamped with.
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
struct LogLine {
    /// The record's level, which picks the row's colour (`Trace` is formatted
    /// as `VERB`).
    severity: Level,
    /// The line as the file has it, unescaped: timestamp, severity token, the
    /// debug layout's `{module::path@line}`, and the message.
    text: String,
}

/// The attached Log tab's pending queue.
///
/// Lock order: the sink's state lock, then `pending`. The sink takes `pending`
/// only while holding its state lock; draining takes `pending` alone and must
/// never reach for the sink's lock.
struct Subscriber {
    pending: Mutex<Pending>,
    wake: Box<dyn Fn() + Send + Sync>,
}

#[derive(Default)]
struct Pending {
    reset: bool,
    lines: VecDeque<LogLine>,
}

/// The queued reset flag and rows drained from a [`Subscriber`].
struct DrainedLines {
    reset: bool,
    lines: Vec<LogLine>,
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

    /// Takes the queued reset flag and rows. The next queued row or reset
    /// signals the wake callback again.
    fn drain(&self) -> DrainedLines {
        let mut pending = self.lock();
        DrainedLines {
            reset: mem::take(&mut pending.reset),
            lines: mem::take(&mut pending.lines).into(),
        }
    }
}

/// Scoped attachment of a window's Log tab to an [`ApplicationLog`].
///
/// Keeps the tab's subscriber alive while the window owns this guard and
/// detaches it on drop when still installed as the active subscriber.
pub(crate) struct LogAttachment {
    log: Arc<ApplicationLog>,
    subscriber: Arc<Subscriber>,
}

impl Deref for LogAttachment {
    type Target = ApplicationLog;

    fn deref(&self) -> &ApplicationLog {
        &self.log
    }
}

impl Drop for LogAttachment {
    fn drop(&mut self) {
        self.log.detach(&self.subscriber);
    }
}

/// Thin `log::Log` adapter passed to `log::set_boxed_logger` so a failed
/// installation drops the wrapper without leaking the sink.
struct InstalledLogger(Arc<ApplicationLog>);

impl Log for InstalledLogger {
    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        self.0.enabled(metadata)
    }

    fn log(&self, record: &Record<'_>) {
        self.0.record(record);
    }

    /// Nothing to do: every record is one unbuffered write.
    fn flush(&self) {}
}

/// The Application Log sink: writes rolling HTML log files under
/// `logs/<profile>/yy.MM.dd.hh.mm.html` and mirrors the newest session rows to
/// the attached Log tab.
pub struct ApplicationLog {
    app_dir: PathBuf,
    clock: Clock,
    /// Whether this is the process's `log` sink, so level transitions also move
    /// the facade's max level. An uninstalled sink must not touch it.
    installed: AtomicBool,
    state: Mutex<State>,
}

/// Everything the sink updates across Profile switches, runs, and debug
/// toggles, under a single lock.
struct State {
    file: RollingFile,
    /// The stamped file path for the current Profile session, even when
    /// opening it failed on Profile switch so run start can retry it.
    session_path: PathBuf,
    /// Debug logging: the debug layout at the verbose level, rather than the
    /// info layout at the info level.
    debug: bool,
    /// The current session's rows from open or last file swap onward, replayed
    /// when a Log tab attaches.
    history: VecDeque<LogLine>,
    subscriber: Option<Arc<Subscriber>>,
}

impl ApplicationLog {
    /// The live file rolls before a write that finds it larger than this.
    pub const MAX_FILE_SIZE: u64 = 250_000;

    /// The newest Log tab rows the sink retains and replays across the session.
    pub const MAX_FEED_ROWS: usize = 10_000;

    /// Stamps `<app_dir>/logs/<profile>/yy.MM.dd.hh.mm.html` and opens it for
    /// appending, creating its folder, at the info level or, with `debug`, the
    /// verbose level and debug layout.
    ///
    /// # Errors
    /// [`LogError::Open`] when the folder or file cannot be created or opened.
    pub fn open(app_dir: &Path, profile: &str, debug: bool) -> Result<Arc<Self>, LogError> {
        Self::open_with_clock(app_dir, profile, debug, local_now)
    }

    /// [`ApplicationLog::open`] with the clock that stamps paths and records,
    /// so tests can pin timestamps deterministically.
    fn open_with_clock(
        app_dir: &Path,
        profile: &str,
        debug: bool,
        clock: Clock,
    ) -> Result<Arc<Self>, LogError> {
        let path = log_path(app_dir, profile, clock());
        let file = RollingFile::open(&path)?;
        Ok(Arc::new(Self {
            app_dir: app_dir.to_owned(),
            clock,
            installed: AtomicBool::new(false),
            state: Mutex::new(State {
                file,
                session_path: path,
                debug,
                history: VecDeque::new(),
                subscriber: None,
            }),
        }))
    }

    /// The live file the Application Log is currently writing to.
    pub fn current_path(&self) -> PathBuf {
        self.lock().file.path.clone()
    }

    /// Installs this sink as the process's `log` logger and sets the facade's
    /// max level to match.
    ///
    /// # Errors
    /// [`log::SetLoggerError`] when another logger is already installed; no
    /// memory is leaked on failure.
    pub(crate) fn install(self: &Arc<Self>) -> Result<(), log::SetLoggerError> {
        log::set_boxed_logger(Box::new(InstalledLogger(Arc::clone(self))))?;
        // Under the lock so a concurrent transition cannot leave a stale level.
        let state = self.lock();
        self.installed.store(true, Ordering::SeqCst);
        log::set_max_level(level_for(state.debug));
        Ok(())
    }

    /// Subscribes `window`'s Log tab to this Application Log, immediately
    /// queueing the session's history for replay on the event loop. Dropping
    /// the returned [`LogAttachment`] detaches this subscriber.
    pub(crate) fn attach(self: &Arc<Self>, window: &MainWindow) -> LogAttachment {
        let window = window.as_weak();
        self.attach_with_wake(move |subscriber| {
            let window = window.clone();
            let subscriber = subscriber.clone();
            Box::new(move || {
                let (window, subscriber) = (window.clone(), subscriber.clone());
                // Fails only once the event loop is gone (or, headless, was
                // never started); nothing could show the rows then.
                let _ = slint::invoke_from_event_loop(move || drain(&window, &subscriber));
            })
        })
    }

    /// Attaches a subscriber whose wake callback is built from its own weak
    /// reference, immediately queueing `history` as a reset and invoking wake
    /// outside the sink lock.
    fn attach_with_wake(
        self: &Arc<Self>,
        make_wake: impl FnOnce(&Weak<Subscriber>) -> Box<dyn Fn() + Send + Sync>,
    ) -> LogAttachment {
        let mut state = self.lock();
        let history = state.history.clone();
        let subscriber = Arc::new_cyclic(|weak| Subscriber {
            pending: Mutex::new(Pending {
                reset: true,
                lines: history,
            }),
            wake: make_wake(weak),
        });
        state.subscriber = Some(Arc::clone(&subscriber));
        drop(state);
        (subscriber.wake)();
        LogAttachment {
            log: Arc::clone(self),
            subscriber,
        }
    }

    /// Detaches `subscriber` if it is still the active subscriber, dropping the
    /// displaced handle outside the sink lock.
    fn detach(&self, subscriber: &Arc<Subscriber>) {
        let detached = {
            let mut state = self.lock();
            state
                .subscriber
                .take_if(|current| Arc::ptr_eq(current, subscriber))
        };
        drop(detached);
    }

    /// Moves the Application Log to a fresh stamped file for `profile` at
    /// `debug` verbosity, clearing session history and resetting the Log tab
    /// when the path changes.
    ///
    /// # Errors
    /// [`LogError::Open`] when the stamped file cannot be opened; only the
    /// remembered Profile session path updates, leaving the previous live file,
    /// debug setting, history, and Log tab intact so run start can retry it.
    pub(crate) fn switch_profile(&self, profile: &str, debug: bool) -> Result<(), LogError> {
        let mut state = self.lock();
        state.session_path = log_path(&self.app_dir, profile, (self.clock)());
        let to_wake = self.apply_session_path(&mut state, debug)?;
        drop(state);
        wake(to_wake);
        Ok(())
    }

    /// Ensures the current Profile session's Application Log file is open at
    /// `debug` verbosity before an Optimization Run starts, retrying any
    /// previously unopenable Profile session path.
    ///
    /// # Errors
    /// [`LogError::Open`] when the Profile session's stamped file cannot be
    /// opened; live state stays untouched so the run is refused cleanly.
    pub(crate) fn redirect_for_run(&self, debug: bool) -> Result<(), LogError> {
        let mut state = self.lock();
        let to_wake = self.apply_session_path(&mut state, debug)?;
        drop(state);
        wake(to_wake);
        Ok(())
    }

    /// Opens `state.session_path` when it differs from the live file, then
    /// atomically swaps the file, clears history, resets the attached
    /// subscriber, and applies `debug` (and `log::max_level` if installed).
    fn apply_session_path(
        &self,
        state: &mut State,
        debug: bool,
    ) -> Result<Option<Arc<Subscriber>>, LogError> {
        let mut to_wake = None;
        if state.file.path != state.session_path {
            state.file = RollingFile::open(&state.session_path)?;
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
        Ok(to_wake)
    }

    /// Switches debug logging on or off in the live file without reopening it,
    /// modifying any pending Profile session path, or clearing the Log tab.
    pub(crate) fn set_debug(&self, debug: bool) {
        let mut state = self.lock();
        state.debug = debug;
        if self.installed.load(Ordering::SeqCst) {
            log::set_max_level(level_for(debug));
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>) -> bool {
        metadata.level() <= level_for(self.lock().debug)
    }

    fn record(&self, record: &Record<'_>) {
        if !self.enabled(record.metadata()) {
            return;
        }
        // Format the message before taking the lock so a `Display` impl that
        // logs cannot deadlock and one that panics cannot poison the lock.
        // A `Display` error keeps what it wrote.
        let mut message = String::new();
        let _ = write!(message, "{}", record.args());

        let mut state = self.lock();
        // Rechecked: a transition may have lowered the level since `enabled`.
        if record.level() > level_for(state.debug) {
            return;
        }
        // The layout is applied under the lock, so a concurrent transition
        // cannot put one layout's line into the other's file.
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

    /// A poisoned lock is recovered: the state is only ever replaced whole, so
    /// a panic mid-record cannot leave it half-written, and `log` must not panic.
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Calls a subscriber's wake callback after the caller has released the sink's
/// locks so a callback that logs cannot deadlock.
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

/// Moves the subscriber's queued rows into the window's Log tab on the UI
/// thread. Does nothing once the window or attachment is gone.
fn drain(window: &slint::Weak<MainWindow>, subscriber: &Weak<Subscriber>) {
    let (Some(window), Some(subscriber)) = (window.upgrade(), subscriber.upgrade()) else {
        return;
    };
    let drained = subscriber.drain();
    with_rows(&window, |rows| apply(rows, drained));
}

/// Runs `action` over the Log tab's model, first installing a [`VecModel`] in
/// place of the empty default.
fn with_rows<R>(window: &MainWindow, action: impl FnOnce(&VecModel<LogRow>) -> R) -> R {
    let tab = window.global::<LogTab>();
    let mut model = tab.get_rows();
    if model.as_any().downcast_ref::<VecModel<LogRow>>().is_none() {
        model = ModelRc::new(VecModel::<LogRow>::default());
        tab.set_rows(model.clone());
    }
    let rows = model
        .as_any()
        .downcast_ref::<VecModel<LogRow>>()
        .expect("the Log tab's model was just made a VecModel");
    action(rows)
}

/// Applies one drain: a reset drops the log's rows first; the new rows go after
/// the log's rows and before the Run Evidence rows; then the oldest log rows go
/// beyond [`ApplicationLog::MAX_FEED_ROWS`].
fn apply(rows: &VecModel<LogRow>, drained: DrainedLines) {
    let total = rows.row_count();
    let logged = total - trailing_details(rows);
    let new: Vec<LogRow> = drained.lines.into_iter().map(row).collect();

    if !drained.reset && logged + new.len() <= ApplicationLog::MAX_FEED_ROWS {
        for (offset, line) in new.into_iter().enumerate() {
            rows.insert(logged + offset, line);
        }
        return;
    }

    // A reset, or past the cap: rebuild once rather than shift up to 10,000
    // rows out of the front of the model one at a time.
    let new = &new[new.len().saturating_sub(ApplicationLog::MAX_FEED_ROWS)..];
    let kept = if drained.reset {
        0
    } else {
        logged.min(ApplicationLog::MAX_FEED_ROWS - new.len())
    };
    let mut all: Vec<LogRow> = (logged - kept..logged)
        .filter_map(|row| rows.row_data(row))
        .collect();
    all.extend_from_slice(new);
    all.extend((logged..total).filter_map(|row| rows.row_data(row)));
    rows.set_vec(all);
}

/// Shows the latest Optimization Run's Run Evidence rows pinned below the Log
/// tab's Application Log rows, replacing the previous run's. Rows only grow
/// during a run, so only the new ones are appended; a run that has just begun
/// has none, which clears the previous run's.
pub(crate) fn show_details(window: &MainWindow, details: &[String]) {
    with_rows(window, |rows| {
        let total = rows.row_count();
        let mut shown = trailing_details(rows);
        if shown > details.len() {
            for row in (total - shown..total).rev() {
                rows.remove(row);
            }
            shown = 0;
        }
        for detail in &details[shown..] {
            rows.push(LogRow {
                text: detail.as_str().into(),
                severity: LogSeverity::Detail,
            });
        }
    });
}

/// How many Run Evidence rows end the model: they always come after every
/// Application Log row.
fn trailing_details(rows: &VecModel<LogRow>) -> usize {
    (0..rows.row_count())
        .rev()
        .take_while(|&row| {
            rows.row_data(row)
                .is_some_and(|row| row.severity == LogSeverity::Detail)
        })
        .count()
}

/// A sink row as the Log tab shows it.
fn row(line: LogLine) -> LogRow {
    LogRow {
        text: line.text.into(),
        severity: match line.severity {
            Level::Error => LogSeverity::Error,
            Level::Warn => LogSeverity::Warn,
            Level::Info => LogSeverity::Info,
            Level::Debug => LogSeverity::Debug,
            Level::Trace => LogSeverity::Trace,
        },
    }
}

/// The live log file and ascending O(1) chunk rotation over it.
struct RollingFile {
    path: PathBuf,
    /// `None` after a roll could not reopen the live file; the next record
    /// tries again.
    file: Option<File>,
    size: u64,
    /// Existing archived chunk numbers in ascending (oldest-first) order.
    archived: VecDeque<u64>,
    /// Next ascending chunk number to rename the live file into (`>= 1`), or
    /// `None` if `u64::MAX` is already used.
    next_chunk: Option<u64>,
    /// File size past which the next write attempts a roll; starts at
    /// [`ApplicationLog::MAX_FILE_SIZE`] and advances after failed renames.
    next_roll_at: u64,
    /// Byte delay added to `self.size` on the next failed live rename; doubles
    /// on consecutive failures up to [`MAX_ROLL_BACKOFF`] and resets on a
    /// successful roll.
    roll_backoff: u64,
}

impl RollingFile {
    /// Creates the file's folder and opens the file immediately so an
    /// unopenable path fails up front rather than on the first record.
    fn open(path: &Path) -> Result<Self, LogError> {
        let mut rolling = Self {
            path: path.to_owned(),
            file: None,
            size: 0,
            archived: VecDeque::new(),
            next_chunk: Some(1),
            next_roll_at: ApplicationLog::MAX_FILE_SIZE,
            roll_backoff: ApplicationLog::MAX_FILE_SIZE,
        };
        let opened = match path.parent() {
            Some(folder) => std::fs::create_dir_all(folder),
            None => Ok(()),
        }
        .and_then(|()| rolling.reopen());
        opened
            .map(|()| {
                rolling.archived = scan_existing_chunks(path);
                rolling.next_chunk = rolling
                    .archived
                    .back()
                    .copied()
                    .map_or(Some(1), |n| n.checked_add(1));
                rolling
            })
            .map_err(|source| LogError::Open {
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
        if self.file.is_none() && self.reopen().is_err() {
            return;
        }
        if self.size > self.next_roll_at
            && let Some(chunk) = self.next_chunk
            && self.roll(chunk).is_err()
        {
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
            self.size = self.size.saturating_add(bytes.len() as u64);
        }
    }

    /// Renames the live file to `name.<chunk>.html` in O(1), evicts the oldest
    /// archived chunk once past `MAX_ARCHIVED_CHUNKS`, then starts a fresh live
    /// file. On a failed rename, existing chunks stay untouched and the next
    /// roll backs off exponentially by bytes written.
    fn roll(&mut self, chunk: u64) -> io::Result<()> {
        self.file = None;
        if std::fs::rename(&self.path, self.numbered(chunk)).is_ok() {
            self.archived.push_back(chunk);
            self.next_chunk = chunk.checked_add(1);
            self.size = 0;
            self.next_roll_at = ApplicationLog::MAX_FILE_SIZE;
            self.roll_backoff = ApplicationLog::MAX_FILE_SIZE;
            while self.archived.len() > MAX_ARCHIVED_CHUNKS {
                if let Some(oldest) = self.archived.pop_front() {
                    let _ = std::fs::remove_file(self.numbered(oldest));
                }
            }
            self.reopen()
        } else {
            let reopened = self.reopen();
            self.next_roll_at = self.size.saturating_add(self.roll_backoff);
            self.roll_backoff = self.roll_backoff.saturating_mul(2).min(MAX_ROLL_BACKOFF);
            reopened
        }
    }

    /// `name.<n>.html` for an archived chunk (`n >= 1`).
    fn numbered(&self, n: u64) -> PathBuf {
        let mut name = self.path.file_stem().unwrap_or_default().to_owned();
        name.push(format!(".{n}"));
        if let Some(extension) = self.path.extension() {
            name.push(".");
            name.push(extension);
        }
        self.path.with_file_name(name)
    }
}

/// Scans `path`'s parent directory once for existing archived chunks matching
/// `<stem>.<n>.<ext>` (`n >= 1`), returning their sorted chunk numbers.
fn scan_existing_chunks(path: &Path) -> VecDeque<u64> {
    let Some(folder) = path.parent() else {
        return VecDeque::new();
    };
    let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
        return VecDeque::new();
    };
    let ext = path.extension().and_then(|e| e.to_str());
    let Ok(entries) = std::fs::read_dir(folder) else {
        return VecDeque::new();
    };
    let mut chunks = Vec::new();
    for entry in entries.flatten() {
        if !entry.file_type().is_ok_and(|ty| ty.is_file()) {
            continue;
        }
        let name = entry.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if let Some(n) = parse_chunk_number(name, stem, ext) {
            chunks.push(n);
        }
    }
    chunks.sort_unstable();
    chunks.dedup();
    chunks.into()
}

fn parse_chunk_number(file_name: &str, stem: &str, ext: Option<&str>) -> Option<u64> {
    let rest = strip_prefix_ignore_ascii_case(file_name, stem)?.strip_prefix('.')?;
    let digits = match ext {
        Some(ext) => strip_suffix_ignore_ascii_case(rest, ext)?.strip_suffix('.')?,
        None => rest,
    };
    if digits.is_empty() || digits.starts_with('0') || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    digits.parse::<u64>().ok()
}

fn strip_prefix_ignore_ascii_case<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    let head = s.get(..prefix.len())?;
    head.eq_ignore_ascii_case(prefix)
        .then(|| &s[prefix.len()..])
}

fn strip_suffix_ignore_ascii_case<'a>(s: &'a str, suffix: &str) -> Option<&'a str> {
    let split = s.len().checked_sub(suffix.len())?;
    let tail = s.get(split..)?;
    tail.eq_ignore_ascii_case(suffix).then(|| &s[..split])
}

#[cfg(test)]
mod tests {
    //! Deterministic Application Log sink tests driven through `log::Log` on a
    //! standalone sink (not installed globally), covering HTML formatting,
    //! filtering, rotation, Profile switches, run redirects, debug toggles,
    //! failure handling, and subscriber attachment.

    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use chrono::{NaiveDate, NaiveDateTime};
    use log::{Level, Log, Record};

    use super::*;

    impl LogAttachment {
        fn drain(&self) -> DrainedLines {
            self.subscriber.drain()
        }
    }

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

    /// The fixed instant every record and path is stamped with:
    /// 2026-10-08 14:03:07.042.
    fn fixed_clock() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 10, 8)
            .unwrap()
            .and_hms_milli_opt(14, 3, 7, 42)
            .unwrap()
    }

    fn open(app_dir: &Path, profile: &str, debug: bool) -> Arc<ApplicationLog> {
        ApplicationLog::open_with_clock(app_dir, profile, debug, fixed_clock).unwrap()
    }

    /// Sends one record from `cao_core::run`, line 42, through the same
    /// `log::Log` adapter that `install` registers.
    fn emit(sink: &Arc<ApplicationLog>, level: Level, message: &str) {
        InstalledLogger(Arc::clone(sink)).log(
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

    /// An attachment whose wake callback counts how often it was signalled.
    fn counting_attachment(sink: &Arc<ApplicationLog>) -> (LogAttachment, Arc<AtomicUsize>) {
        let wakes = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&wakes);
        let attachment = sink.attach_with_wake(move |_subscriber| {
            Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            })
        });
        (attachment, wakes)
    }

    #[test]
    fn the_info_layout_writes_escaped_html_with_a_newline_per_record() {
        let app = scratch_dir("log-golden-info");
        let sink = open(&app, "SSE", false);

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
        assert_eq!(read(&sink.current_path()), expected);
    }

    #[test]
    fn the_debug_layout_writes_escaped_html_with_the_module_path_and_line() {
        let app = scratch_dir("log-golden-debug");
        let sink = open(&app, "SSE", true);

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
        assert_eq!(read(&sink.current_path()), expected);
    }

    #[test]
    fn the_info_level_writes_neither_debug_nor_verbose_records() {
        let app = scratch_dir("log-info-filter");
        let sink = open(&app, "SSE", false);
        let (attachment, _wakes) = counting_attachment(&sink);

        emit(&sink, Level::Debug, "hidden debug");
        emit(&sink, Level::Trace, "hidden verbose");
        emit(&sink, Level::Info, "shown");

        let file = read(&sink.current_path());
        assert!(!file.contains("hidden"), "{file}");
        assert!(file.contains("shown"), "{file}");
        assert_eq!(
            texts(&attachment.drain().lines),
            ["2026-10-08 14:03:07 [INFO] shown"]
        );
    }

    #[test]
    fn a_file_that_already_has_records_gets_no_second_header() {
        let app = scratch_dir("log-append");
        let first = open(&app, "SSE", false);
        emit(&first, Level::Info, "first launch");
        let second = open(&app, "SSE", false);
        emit(&second, Level::Info, "second launch");
        assert_eq!(first.current_path(), second.current_path());

        let expected = [
            HEADER,
            "<br><font color=Green>2026-10-08 14:03:07 [INFO] first launch</font>\n",
            "<br><font color=Green>2026-10-08 14:03:07 [INFO] second launch</font>\n",
        ]
        .concat();
        assert_eq!(read(&second.current_path()), expected);
    }

    #[test]
    fn opening_creates_the_profile_log_folder() {
        let app = scratch_dir("log-creates-folder");
        let expected_path = app.join("logs").join("SSE").join("26.10.08.14.03.html");

        let sink = open(&app, "SSE", false);
        assert_eq!(sink.current_path(), expected_path);
        emit(&sink, Level::Info, "hello");

        assert!(read(&expected_path).contains("hello"));
    }

    #[test]
    fn the_gui_stamps_the_profiles_log_path_with_the_current_minute() {
        let app = scratch_dir("log-stamp");
        let before = chrono::Local::now().naive_local();
        let sink = ApplicationLog::open(&app, "SSE", false).unwrap();
        let after = chrono::Local::now().naive_local();
        let stamped = sink.current_path();

        // The minute may turn between the two readings.
        assert!(
            stamped == log_path(&app, "SSE", before) || stamped == log_path(&app, "SSE", after),
            "{}",
            stamped.display()
        );
    }

    #[test]
    fn a_session_that_logs_nothing_leaves_an_empty_file() {
        let app = scratch_dir("log-empty-session");
        let sink = open(&app, "SSE", false);
        let startup = sink.current_path();

        // The header is written with a file's first record, not when it opens.
        sink.switch_profile("FO4", false).unwrap();
        let switched = sink.current_path();
        assert_ne!(startup, switched);

        assert_eq!(read(&startup), "");
        assert_eq!(read(&switched), "");
    }

    #[test]
    fn reopening_an_oversized_file_rolls_before_its_first_record() {
        let app = scratch_dir("log-reopen-oversized");
        let path = log_path(&app, "SSE", fixed_clock());
        let folder = path.parent().unwrap();
        std::fs::create_dir_all(folder).unwrap();
        let earlier = [HEADER, &"x".repeat(ApplicationLog::MAX_FILE_SIZE as usize)].concat();
        std::fs::write(&path, &earlier).unwrap();

        let sink = open(&app, "SSE", false);
        let chunk_one = folder.join("26.10.08.14.03.1.html");
        assert!(!chunk_one.exists(), "opening alone must not roll");

        emit(&sink, Level::Info, "first");

        assert_eq!(read(&chunk_one), earlier);
        assert_eq!(read(&path), fresh_info_file("first"));
    }

    fn fresh_info_file(message: &str) -> String {
        [
            HEADER,
            &format!("<br><font color=Green>2026-10-08 14:03:07 [INFO] {message}</font>\n"),
        ]
        .concat()
    }

    fn seed_archived_chunks(folder: &Path) {
        for n in 1..MAX_FILES {
            std::fs::write(
                folder.join(format!("26.10.08.14.03.{n}.html")),
                format!("chunk {n}"),
            )
            .unwrap();
        }
    }

    fn fill_past_size(sink: &Arc<ApplicationLog>, target_size: u64, marker: &str) {
        fill_past_size_with_payload(
            sink,
            target_size,
            &format!("{marker} {}", "x".repeat(10_000)),
        );
    }

    fn fill_past_size_with_payload(sink: &Arc<ApplicationLog>, target_size: u64, payload: &str) {
        let path = sink.current_path();
        let mut len = std::fs::metadata(&path).unwrap().len();
        while len <= target_size {
            emit(sink, Level::Info, payload);
            let next = std::fs::metadata(&path).unwrap().len();
            assert!(
                next > len,
                "live file stopped growing or rolled unexpectedly ({len} -> {next} bytes before target {target_size})"
            );
            len = next;
        }
    }

    fn fill_past_limit(sink: &Arc<ApplicationLog>, marker: &str) {
        fill_past_size(sink, ApplicationLog::MAX_FILE_SIZE, marker);
    }

    /// Opens `path` allowing concurrent reads and appends but not rename/delete
    /// (`FILE_SHARE_READ | FILE_SHARE_WRITE`), reproducing another process
    /// holding the live log open on Windows.
    fn lock_against_rename(path: &Path) -> File {
        use std::os::windows::fs::OpenOptionsExt as _;
        const FILE_SHARE_READ: u32 = 0x1;
        const FILE_SHARE_WRITE: u32 = 0x2;
        OpenOptions::new()
            .read(true)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)
            .unwrap()
    }

    #[test]
    fn the_log_rolls_past_the_size_limit_into_ascending_numbered_files() {
        let app = scratch_dir("log-rotation");
        let path = log_path(&app, "SSE", fixed_clock());
        let folder = path.parent().unwrap();

        let sink = open(&app, "SSE", false);
        // The size is checked before each write, so the record that passes the
        // limit still lands in the old chunk.
        fill_past_limit(&sink, "chunk-one");
        let first_full = read(&path);
        emit(&sink, Level::Info, "starts second chunk");

        assert_eq!(read(&folder.join("26.10.08.14.03.1.html")), first_full);
        assert_eq!(read(&path), fresh_info_file("starts second chunk"));

        fill_past_limit(&sink, "chunk-two");
        let second_full = read(&path);
        emit(&sink, Level::Info, "after second roll");

        // Chunk 1 stayed in place; the second roll became chunk 2.
        assert_eq!(read(&folder.join("26.10.08.14.03.1.html")), first_full);
        assert_eq!(read(&folder.join("26.10.08.14.03.2.html")), second_full);
        assert_eq!(read(&path), fresh_info_file("after second roll"));
    }

    #[test]
    fn reopening_resumes_chunk_numbering_after_existing_chunks_without_shifting_them() {
        let app = scratch_dir("log-rotation-resume");
        let path = log_path(&app, "SSE", fixed_clock());
        let folder = path.parent().unwrap();
        std::fs::create_dir_all(folder).unwrap();

        std::fs::write(folder.join("26.10.08.14.03.1.html"), "chunk one").unwrap();
        std::fs::write(folder.join("26.10.08.14.03.5.html"), "chunk five").unwrap();
        // Siblings that do not match canonical `<stem>.<n>.html` (`n >= 1`) must be ignored.
        std::fs::write(folder.join("26.10.08.14.03.0.html"), "zero").unwrap();
        std::fs::write(folder.join("26.10.08.14.03.01.html"), "leading zero").unwrap();
        std::fs::write(folder.join("26.10.08.14.03.+9.html"), "plus sign").unwrap();
        std::fs::write(folder.join("26.10.08.14.03.notes.html"), "non-numeric").unwrap();
        std::fs::write(folder.join("26.10.08.14.04.99.html"), "other session").unwrap();

        let sink = open(&app, "SSE", false);
        fill_past_limit(&sink, "resumed");
        let rolled = read(&path);
        emit(&sink, Level::Info, "after resume roll");

        assert_eq!(read(&folder.join("26.10.08.14.03.1.html")), "chunk one");
        assert_eq!(read(&folder.join("26.10.08.14.03.5.html")), "chunk five");
        assert_eq!(read(&folder.join("26.10.08.14.03.6.html")), rolled);
        assert!(!folder.join("26.10.08.14.03.2.html").exists());
        assert_eq!(read(&folder.join("26.10.08.14.03.0.html")), "zero");
        assert_eq!(read(&folder.join("26.10.08.14.03.01.html")), "leading zero");
        assert_eq!(read(&folder.join("26.10.08.14.03.+9.html")), "plus sign");
        assert_eq!(
            read(&folder.join("26.10.08.14.03.notes.html")),
            "non-numeric"
        );
        assert_eq!(
            read(&folder.join("26.10.08.14.04.99.html")),
            "other session"
        );
        assert_eq!(read(&path), fresh_info_file("after resume roll"));
    }

    #[test]
    fn existing_u64_max_chunk_does_not_get_overwritten_on_roll() {
        let app = scratch_dir("log-rotation-u64-max");
        let path = log_path(&app, "SSE", fixed_clock());
        let folder = path.parent().unwrap();
        std::fs::create_dir_all(folder).unwrap();
        let max_chunk = folder.join(format!("26.10.08.14.03.{}.html", u64::MAX));
        std::fs::write(&max_chunk, "sentinel max chunk").unwrap();

        let sink = open(&app, "SSE", false);
        fill_past_limit(&sink, "at-u64-max");
        emit(&sink, Level::Info, "still appends safely");

        assert_eq!(read(&max_chunk), "sentinel max chunk");
        assert!(read(&path).ends_with("[INFO] still appends safely</font>\n"));
    }

    #[test]
    fn rolling_past_max_files_evicts_the_oldest_chunk_without_renaming_others() {
        let app = scratch_dir("log-rotation-retention");
        let path = log_path(&app, "SSE", fixed_clock());
        let folder = path.parent().unwrap();
        std::fs::create_dir_all(folder).unwrap();
        seed_archived_chunks(folder);

        let sink = open(&app, "SSE", false);
        assert!(
            folder.join("26.10.08.14.03.1.html").exists(),
            "opening alone must not evict existing chunks"
        );

        fill_past_limit(&sink, "roll-1000");
        let roll_1000 = read(&path);
        emit(&sink, Level::Info, "after cap roll 1");

        assert!(!folder.join("26.10.08.14.03.1.html").exists());
        assert_eq!(read(&folder.join("26.10.08.14.03.2.html")), "chunk 2");
        assert_eq!(read(&folder.join("26.10.08.14.03.3.html")), "chunk 3");
        assert_eq!(read(&folder.join("26.10.08.14.03.999.html")), "chunk 999");
        assert_eq!(read(&folder.join("26.10.08.14.03.1000.html")), roll_1000);

        fill_past_limit(&sink, "roll-1001");
        let roll_1001 = read(&path);
        emit(&sink, Level::Info, "after cap roll 2");

        assert!(!folder.join("26.10.08.14.03.2.html").exists());
        assert_eq!(read(&folder.join("26.10.08.14.03.3.html")), "chunk 3");
        assert_eq!(read(&folder.join("26.10.08.14.03.999.html")), "chunk 999");
        assert_eq!(read(&folder.join("26.10.08.14.03.1000.html")), roll_1000);
        assert_eq!(read(&folder.join("26.10.08.14.03.1001.html")), roll_1001);
        assert_eq!(read(&path), fresh_info_file("after cap roll 2"));
    }

    #[test]
    fn failed_roll_leaves_existing_chunks_untouched_and_backs_off_before_retrying() {
        let app = scratch_dir("log-failed-roll-backoff");
        let path = log_path(&app, "SSE", fixed_clock());
        let folder = path.parent().unwrap();
        std::fs::create_dir_all(folder).unwrap();
        seed_archived_chunks(folder);

        let sink = open(&app, "SSE", false);
        fill_past_limit(&sink, "initial");
        let size_at_failure = std::fs::metadata(&path).unwrap().len();
        let (attachment, _wakes) = counting_attachment(&sink);
        attachment.drain();

        let lock = lock_against_rename(&path);
        emit(&sink, Level::Info, "during lock");

        assert!(!folder.join("26.10.08.14.03.1000.html").exists());
        assert_eq!(read(&folder.join("26.10.08.14.03.1.html")), "chunk 1");
        assert_eq!(read(&folder.join("26.10.08.14.03.999.html")), "chunk 999");
        let live = read(&path);
        assert_eq!(live.matches(HEADER).count(), 1);
        assert!(live.ends_with("[INFO] during lock</font>\n"), "{live}");
        assert_eq!(
            texts(&attachment.drain().lines),
            ["2026-10-08 14:03:07 [INFO] during lock"]
        );

        // Even after the lock clears, backoff suppresses immediate retry on the
        // next record.
        drop(lock);
        emit(&sink, Level::Info, "still backed off");
        assert!(!folder.join("26.10.08.14.03.1000.html").exists());
        assert_eq!(read(&folder.join("26.10.08.14.03.1.html")), "chunk 1");
        assert!(read(&path).ends_with("[INFO] still backed off</font>\n"));

        // Crossing +MAX_FILE_SIZE retries, rolls into chunk 1000, and evicts
        // chunk 1.
        fill_past_size(
            &sink,
            size_at_failure + ApplicationLog::MAX_FILE_SIZE,
            "waiting",
        );
        let pre_roll = read(&path);
        emit(&sink, Level::Info, "recovered");

        assert!(!folder.join("26.10.08.14.03.1.html").exists());
        assert_eq!(read(&folder.join("26.10.08.14.03.2.html")), "chunk 2");
        assert_eq!(read(&folder.join("26.10.08.14.03.1000.html")), pre_roll);
        assert_eq!(read(&path), fresh_info_file("recovered"));
    }

    #[test]
    fn repeated_failed_rolls_double_backoff_and_reset_after_recovery() {
        let app = scratch_dir("log-failed-roll-exponential");
        let path = log_path(&app, "SSE", fixed_clock());
        let folder = path.parent().unwrap();
        let sink = open(&app, "SSE", false);

        fill_past_limit(&sink, "initial");
        let size_0 = std::fs::metadata(&path).unwrap().len();

        let lock = lock_against_rename(&path);
        // Failure #1: backoff = 1x MAX_FILE_SIZE.
        emit(&sink, Level::Info, "fail-1");
        assert!(!folder.join("26.10.08.14.03.1.html").exists());

        // Cross +1x while still locked -> Failure #2: backoff doubles to 2x.
        fill_past_size(&sink, size_0 + ApplicationLog::MAX_FILE_SIZE, "wait-1");
        let size_1 = std::fs::metadata(&path).unwrap().len();
        emit(&sink, Level::Info, "fail-2");
        assert!(!folder.join("26.10.08.14.03.1.html").exists());

        // Release lock. Writing past +1x (but under +2x) must NOT roll yet.
        drop(lock);
        fill_past_size(
            &sink,
            size_1 + ApplicationLog::MAX_FILE_SIZE + ApplicationLog::MAX_FILE_SIZE / 2,
            "mid-2x",
        );
        emit(&sink, Level::Info, "still inside 2x backoff");
        assert!(!folder.join("26.10.08.14.03.1.html").exists());

        // Crossing +2x retries and rolls cleanly.
        fill_past_size(
            &sink,
            size_1 + 2 * ApplicationLog::MAX_FILE_SIZE,
            "finish-2x",
        );
        let pre_roll = read(&path);
        emit(&sink, Level::Info, "recovered-from-2x");

        assert_eq!(read(&folder.join("26.10.08.14.03.1.html")), pre_roll);
        assert_eq!(read(&path), fresh_info_file("recovered-from-2x"));

        // Recovery resets backoff back to 1x (not 4x).
        fill_past_limit(&sink, "after-reset");
        let size_after_reset = std::fs::metadata(&path).unwrap().len();
        let lock = lock_against_rename(&path);
        emit(&sink, Level::Info, "fail-after-reset");
        drop(lock);
        assert!(!folder.join("26.10.08.14.03.2.html").exists());

        fill_past_size(
            &sink,
            size_after_reset + ApplicationLog::MAX_FILE_SIZE,
            "wait-1x-again",
        );
        emit(&sink, Level::Info, "rolled-at-1x-again");
        assert!(folder.join("26.10.08.14.03.2.html").exists());
        assert_eq!(read(&path), fresh_info_file("rolled-at-1x-again"));
    }

    #[test]
    fn failed_roll_backoff_caps_at_sixteen_times_max_file_size() {
        let app = scratch_dir("log-failed-roll-cap");
        let path = log_path(&app, "SSE", fixed_clock());
        let folder = path.parent().unwrap();
        let sink = open(&app, "SSE", false);
        let big = "x".repeat(100_000);
        let fill_fast = |target: u64| fill_past_size_with_payload(&sink, target, &big);

        fill_fast(ApplicationLog::MAX_FILE_SIZE);
        let lock = lock_against_rename(&path);

        // Drive six consecutive failures (delays: 1x, 2x, 4x, 8x, 16x, capped at 16x).
        for multiplier in [1_u64, 2, 4, 8, 16] {
            let size = std::fs::metadata(&path).unwrap().len();
            emit(&sink, Level::Info, "fail");
            fill_fast(size + multiplier * ApplicationLog::MAX_FILE_SIZE);
        }
        // Sixth failure must still schedule +16x, not +32x.
        let last_failure_size = std::fs::metadata(&path).unwrap().len();
        emit(&sink, Level::Info, "fail-6");
        drop(lock);

        // Still backed off below +16x (at ~15x).
        fill_fast(last_failure_size + 15 * ApplicationLog::MAX_FILE_SIZE);
        emit(&sink, Level::Info, "under-cap");
        assert!(!folder.join("26.10.08.14.03.1.html").exists());

        // Crosses +16x and rolls instead of waiting for +32x.
        fill_fast(last_failure_size + 16 * ApplicationLog::MAX_FILE_SIZE);
        emit(&sink, Level::Info, "after-cap");
        assert!(folder.join("26.10.08.14.03.1.html").exists());
        assert_eq!(read(&path), fresh_info_file("after-cap"));
    }

    fn set_readonly(path: &Path, readonly: bool) {
        let mut perms = std::fs::metadata(path).unwrap().permissions();
        perms.set_readonly(readonly);
        std::fs::set_permissions(path, perms).unwrap();
    }

    #[test]
    fn failed_roll_with_unopenable_live_file_keeps_feeding_log_tab_and_recovers() {
        let app = scratch_dir("log-failed-roll-unopenable");
        let path = log_path(&app, "SSE", fixed_clock());
        let folder = path.parent().unwrap();
        let sink = open(&app, "SSE", false);

        fill_past_limit(&sink, "before-block");
        let (attachment, _wakes) = counting_attachment(&sink);
        attachment.drain();

        // Block both rename (non-delete sharing) and reopen (read-only file).
        let lock = lock_against_rename(&path);
        set_readonly(&path, true);

        emit(&sink, Level::Info, "while unopenable");
        emit(&sink, Level::Info, "still unopenable");

        assert!(!folder.join("26.10.08.14.03.1.html").exists());
        assert_eq!(
            texts(&attachment.drain().lines),
            [
                "2026-10-08 14:03:07 [INFO] while unopenable",
                "2026-10-08 14:03:07 [INFO] still unopenable",
            ]
        );

        // Restore writability and drop lock: writes resume without duplicating
        // the header, and backoff suppresses immediate rolling on subsequent
        // writes too.
        set_readonly(&path, false);
        drop(lock);

        emit(&sink, Level::Info, "writable again");
        emit(&sink, Level::Info, "still backed off after reopen");
        assert!(!folder.join("26.10.08.14.03.1.html").exists());
        let live = read(&path);
        assert_eq!(live.matches(HEADER).count(), 1);
        assert!(
            live.ends_with("[INFO] still backed off after reopen</font>\n"),
            "{live}"
        );
    }

    #[test]
    fn lazy_reopen_rolls_before_writing_if_live_file_grew_past_backoff_externally() {
        let app = scratch_dir("log-reopen-past-backoff");
        let path = log_path(&app, "SSE", fixed_clock());
        let folder = path.parent().unwrap();
        let sink = open(&app, "SSE", false);

        fill_past_limit(&sink, "before-block");

        // Trigger a failed roll that leaves `RollingFile::file` as `None`.
        let lock = lock_against_rename(&path);
        set_readonly(&path, true);
        emit(&sink, Level::Info, "failed while unopenable");

        // Make writable, release the lock, and grow the file past the 1x
        // backoff externally before the sink's lazy reopen runs.
        set_readonly(&path, false);
        drop(lock);
        let mut external = OpenOptions::new().append(true).open(&path).unwrap();
        external
            .write_all(&vec![b'z'; ApplicationLog::MAX_FILE_SIZE as usize + 1])
            .unwrap();
        drop(external);
        let pre_roll = read(&path);

        // The first write after recovery reopens, sees `size > next_roll_at`,
        // and rolls immediately before writing the new record.
        emit(&sink, Level::Info, "recovered-and-rolled");

        assert_eq!(read(&folder.join("26.10.08.14.03.1.html")), pre_roll);
        assert_eq!(read(&path), fresh_info_file("recovered-and-rolled"));
    }

    #[test]
    fn toggling_debug_logging_between_runs_keeps_logging_to_the_same_file() {
        let app = scratch_dir("log-debug-toggle");
        let sink = open(&app, "SSE", false);
        let path = sink.current_path();
        emit(&sink, Level::Info, "first run");

        sink.redirect_for_run(true).unwrap();
        emit(&sink, Level::Debug, "second run");

        sink.redirect_for_run(false).unwrap();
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
    fn switching_profile_writes_to_the_new_file_and_leaves_the_old_file_alone() {
        let app = scratch_dir("log-switch-profile");
        let sink = open(&app, "SSE", false);
        let first = sink.current_path();
        emit(&sink, Level::Info, "startup");

        sink.switch_profile("FO4", false).unwrap();
        let second = log_path(&app, "FO4", fixed_clock());
        emit(&sink, Level::Info, "run");

        assert_eq!(sink.current_path(), second);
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
        let app = scratch_dir("log-bootstrap-failure");
        std::fs::write(app.join("logs"), "a file where the folder should be").unwrap();

        let error = ApplicationLog::open(&app, "SSE", false)
            .err()
            .expect("bootstrap must fail");

        let LogError::Open { path: failed, .. } = &error;
        assert_eq!(
            failed.parent(),
            Some(app.join("logs").join("SSE").as_path())
        );
        assert!(error.to_string().contains(".html"), "{error}");
    }

    #[test]
    fn a_switch_that_cannot_open_its_file_refuses_and_keeps_the_current_log() {
        let app = scratch_dir("log-switch-failure");
        let sink = open(&app, "SSE", false);
        let path = sink.current_path();
        std::fs::write(app.join("logs").join("FO4"), "not a folder").unwrap();
        let (attachment, _wakes) = counting_attachment(&sink);
        emit(&sink, Level::Info, "before");

        let error = sink
            .switch_profile("FO4", true)
            .expect_err("profile switch must fail");

        assert!(error.to_string().contains("FO4"), "{error}");
        // Nothing was swapped: same file, same info layout, same Log tab rows.
        emit(&sink, Level::Debug, "still info level");
        emit(&sink, Level::Info, "after");
        assert_eq!(sink.current_path(), path);
        let file = read(&path);
        assert!(file.contains("[INFO] after"), "{file}");
        assert!(!file.contains("still info level"), "{file}");
        let drained = attachment.drain();
        assert_eq!(
            texts(&drained.lines),
            [
                "2026-10-08 14:03:07 [INFO] before",
                "2026-10-08 14:03:07 [INFO] after"
            ]
        );
    }

    #[test]
    fn a_reader_opening_the_file_mid_run_sees_every_record_so_far() {
        let app = scratch_dir("log-mid-run");
        let sink = open(&app, "SSE", false);
        let path = sink.current_path();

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
        let app = scratch_dir("log-poisoned");
        let sink = open(&app, "SSE", false);

        let panicked = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            InstalledLogger(Arc::clone(&sink)).log(
                &Record::builder()
                    .level(Level::Info)
                    .args(format_args!("{}", Panics))
                    .build(),
            );
        }));
        assert!(panicked.is_err());
        emit(&sink, Level::Info, "after the panic");

        assert!(read(&sink.current_path()).ends_with("[INFO] after the panic</font>\n"));
    }

    #[test]
    fn attaching_replays_startup_records_and_signals_once_until_drained() {
        let app = scratch_dir("log-feed-replay");
        let sink = open(&app, "SSE", true);
        emit(&sink, Level::Info, "startup");
        emit(&sink, Level::Error, "startup error");

        let (attachment, wakes) = counting_attachment(&sink);
        assert_eq!(wakes.load(Ordering::SeqCst), 1);

        emit(&sink, Level::Warn, "queued");
        assert_eq!(wakes.load(Ordering::SeqCst), 1, "already signalled");

        let drained = attachment.drain();
        assert!(drained.reset, "the replay replaces whatever the tab showed");
        assert_eq!(
            drained
                .lines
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
        let drained = attachment.drain();
        assert!(!drained.reset);
        assert_eq!(
            texts(&drained.lines),
            ["2026-10-08 14:03:07.042 INFO {cao_core::run@42} after drain"]
        );
        // Nothing new: an empty drain, and no further signal.
        let drained = attachment.drain();
        assert!(!drained.reset && drained.lines.is_empty());
        assert_eq!(wakes.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_feed_keeps_the_newest_rows_across_rotation_up_to_the_cap() {
        let app = scratch_dir("log-feed-cap");
        let sink = open(&app, "SSE", false);
        let path = sink.current_path();
        let total = ApplicationLog::MAX_FEED_ROWS + 5;
        for n in 0..total {
            emit(
                &sink,
                Level::Info,
                &format!("record {n} {}", "y".repeat(40)),
            );
        }
        assert!(
            path.with_file_name("26.10.08.14.03.1.html").exists(),
            "the log rolled"
        );

        let (attachment, _wakes) = counting_attachment(&sink);
        let drained = attachment.drain();

        assert_eq!(drained.lines.len(), ApplicationLog::MAX_FEED_ROWS);
        assert!(
            drained.lines[0].text.contains("record 5 "),
            "{}",
            drained.lines[0].text
        );
        assert!(
            drained.lines[ApplicationLog::MAX_FEED_ROWS - 1]
                .text
                .contains(&format!("record {} ", total - 1))
        );
    }

    #[test]
    fn a_switch_to_a_new_profile_clears_the_feed_but_toggling_debug_does_not() {
        let app = scratch_dir("log-feed-switch");
        let sink = open(&app, "SSE", false);
        emit(&sink, Level::Info, "startup");
        let (attachment, wakes) = counting_attachment(&sink);
        attachment.drain();

        sink.set_debug(true);
        emit(&sink, Level::Info, "same file");
        let drained = attachment.drain();
        assert!(!drained.reset);
        assert_eq!(drained.lines.len(), 1);

        sink.switch_profile("FO4", false).unwrap();
        assert_eq!(wakes.load(Ordering::SeqCst), 3, "the clear alone signals");
        emit(&sink, Level::Info, "new file");
        let drained = attachment.drain();
        assert!(drained.reset);
        assert_eq!(
            texts(&drained.lines),
            ["2026-10-08 14:03:07 [INFO] new file"]
        );

        // A later subscriber replays only the new file's session.
        let (late, _late_wakes) = counting_attachment(&sink);
        assert_eq!(
            texts(&late.drain().lines),
            ["2026-10-08 14:03:07 [INFO] new file"]
        );
    }

    #[test]
    fn failed_switch_profile_remembers_session_path_for_redirect_for_run_while_keeping_live_log() {
        let app = scratch_dir("log-switch-remembers-session");
        let sink = open(&app, "SSE", false);
        let sse_path = sink.current_path();
        let blocked = app.join("logs").join("FO4");
        std::fs::write(&blocked, "not a folder").unwrap();
        let (attachment, wakes) = counting_attachment(&sink);
        attachment.drain();
        emit(&sink, Level::Info, "before");
        let drained = attachment.drain();
        assert_eq!(texts(&drained.lines), ["2026-10-08 14:03:07 [INFO] before"]);
        let wakes_before = wakes.load(Ordering::SeqCst);

        let err = sink
            .switch_profile("FO4", true)
            .expect_err("switch must fail while logs/FO4 is blocked");
        let expected_target = log_path(&app, "FO4", fixed_clock());
        let LogError::Open { path: failed, .. } = &err;
        assert_eq!(failed, &expected_target);

        // Live file, debug setting, subscriber, and history remain intact.
        assert_eq!(sink.current_path(), sse_path);
        assert_eq!(wakes.load(Ordering::SeqCst), wakes_before);
        emit(&sink, Level::Debug, "hidden while still on SSE info");
        emit(&sink, Level::Info, "still on SSE");
        let drained = attachment.drain();
        assert!(!drained.reset);
        assert_eq!(
            texts(&drained.lines),
            ["2026-10-08 14:03:07 [INFO] still on SSE"]
        );

        // Run start retries the remembered FO4 session path and refuses while blocked.
        let run_err = sink
            .redirect_for_run(true)
            .expect_err("run redirect must retry the blocked FO4 session path");
        let LogError::Open {
            path: run_failed, ..
        } = &run_err;
        assert_eq!(run_failed, &expected_target);

        // Still untouched: SSE remains live and at info level with its full history.
        assert_eq!(sink.current_path(), sse_path);
        emit(
            &sink,
            Level::Debug,
            "still hidden after failed run redirect",
        );
        let (late, _) = counting_attachment(&sink);
        assert_eq!(
            texts(&late.drain().lines),
            [
                "2026-10-08 14:03:07 [INFO] before",
                "2026-10-08 14:03:07 [INFO] still on SSE",
            ]
        );
    }

    #[test]
    fn redirect_for_run_retries_remembered_session_path_and_applies_deferred_debug() {
        let app = scratch_dir("log-redirect-for-run-recovery");
        let sink = open(&app, "SSE", false);
        let sse_path = sink.current_path();
        let blocked = app.join("logs").join("FO4");
        std::fs::write(&blocked, "not a folder").unwrap();
        let (attachment, wakes) = counting_attachment(&sink);
        attachment.drain();
        emit(&sink, Level::Info, "before switch");
        attachment.drain();

        assert!(sink.switch_profile("FO4", false).is_err());

        // Unblock FO4 and start a run with debug logging enabled.
        std::fs::remove_file(&blocked).unwrap();
        let wakes_before = wakes.load(Ordering::SeqCst);
        sink.redirect_for_run(true)
            .expect("unblocked session path must open on run redirect");

        let fo4_path = log_path(&app, "FO4", fixed_clock());
        assert_eq!(sink.current_path(), fo4_path);
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            wakes_before + 1,
            "file swap resets and wakes the attached subscriber"
        );

        emit(&sink, Level::Debug, "deferred debug enabled");
        let drained = attachment.drain();
        assert!(drained.reset);
        assert_eq!(
            texts(&drained.lines),
            ["2026-10-08 14:03:07.042 DEBUG{cao_core::run@42} deferred debug enabled"]
        );
        assert!(!read(&sse_path).contains("deferred debug enabled"));
        assert!(read(&fo4_path).contains("DEBUG{cao_core::run@42} deferred debug enabled"));

        // History was cleared on swap: a later attachment sees only the FO4 run.
        let (late, _) = counting_attachment(&sink);
        assert_eq!(
            texts(&late.drain().lines),
            ["2026-10-08 14:03:07.042 DEBUG{cao_core::run@42} deferred debug enabled"]
        );
    }

    #[test]
    fn set_debug_updates_live_level_without_reopening_or_losing_pending_session_path() {
        let app = scratch_dir("log-set-debug-preserves-pending");
        let sink = open(&app, "SSE", false);
        let sse_path = sink.current_path();
        let blocked = app.join("logs").join("FO4");
        std::fs::write(&blocked, "not a folder").unwrap();
        let (attachment, _wakes) = counting_attachment(&sink);
        attachment.drain();
        emit(&sink, Level::Info, "before");
        attachment.drain();

        // Failed switch leaves SSE live and FO4 pending as session_path.
        assert!(sink.switch_profile("FO4", false).is_err());

        // Toggling debug updates the live SSE file infallibly without resetting
        // the feed or discarding the pending FO4 session_path.
        sink.set_debug(true);
        assert_eq!(sink.current_path(), sse_path);
        emit(&sink, Level::Debug, "live debug on SSE");
        let drained = attachment.drain();
        assert!(!drained.reset);
        assert_eq!(
            texts(&drained.lines),
            ["2026-10-08 14:03:07.042 DEBUG{cao_core::run@42} live debug on SSE"]
        );
        assert!(read(&sse_path).contains("DEBUG{cao_core::run@42} live debug on SSE"));

        // Run start still targets the pending FO4 session path.
        let err = sink
            .redirect_for_run(true)
            .expect_err("pending FO4 session path must still be retried");
        let LogError::Open { path: failed, .. } = &err;
        assert_eq!(failed, &log_path(&app, "FO4", fixed_clock()));
    }

    #[test]
    fn dropping_log_attachment_detaches_its_subscriber() {
        let app = scratch_dir("log-attachment-drop");
        let sink = open(&app, "SSE", false);
        let wakes = Arc::new(AtomicUsize::new(0));
        let mut subscriber_weak = None;
        let attachment = sink.attach_with_wake(|weak| {
            subscriber_weak = Some(Weak::clone(weak));
            let counter = Arc::clone(&wakes);
            Box::new(move || {
                counter.fetch_add(1, Ordering::SeqCst);
            })
        });
        let subscriber_weak = subscriber_weak.unwrap();
        attachment.drain();
        assert_eq!(wakes.load(Ordering::SeqCst), 1);

        drop(attachment);

        assert!(
            subscriber_weak.upgrade().is_none(),
            "sink must release the detached subscriber"
        );
        emit(&sink, Level::Info, "after window dropped");
        assert_eq!(
            wakes.load(Ordering::SeqCst),
            1,
            "detached subscriber must not be woken by later records"
        );
    }

    #[test]
    fn dropping_a_superseded_attachment_keeps_the_newer_subscriber_attached() {
        let app = scratch_dir("log-attachment-superseded-drop");
        let sink = open(&app, "SSE", false);
        let (first, first_wakes) = counting_attachment(&sink);
        first.drain();
        let (second, second_wakes) = counting_attachment(&sink);
        second.drain();
        assert_eq!(first_wakes.load(Ordering::SeqCst), 1);
        assert_eq!(second_wakes.load(Ordering::SeqCst), 1);

        drop(first);

        emit(&sink, Level::Info, "delivered to second");
        assert_eq!(first_wakes.load(Ordering::SeqCst), 1);
        assert_eq!(second_wakes.load(Ordering::SeqCst), 2);
        let drained = second.drain();
        assert!(!drained.reset);
        assert_eq!(
            texts(&drained.lines),
            ["2026-10-08 14:03:07 [INFO] delivered to second"]
        );
    }

    #[test]
    fn same_path_switch_profile_keeps_file_and_history_while_updating_debug() {
        let app = scratch_dir("log-same-path-switch-profile");
        let sink = open(&app, "SSE", false);
        let path = sink.current_path();
        emit(&sink, Level::Info, "before");
        let (attachment, wakes) = counting_attachment(&sink);
        assert_eq!(
            texts(&attachment.drain().lines),
            ["2026-10-08 14:03:07 [INFO] before"]
        );
        let wakes_before = wakes.load(Ordering::SeqCst);

        // Same Profile within the same minute stamps the live file path: no
        // reopen, no reset wake, and the updated debug flag takes effect.
        sink.switch_profile("SSE", true).unwrap();
        assert_eq!(sink.current_path(), path);
        assert_eq!(wakes.load(Ordering::SeqCst), wakes_before);
        emit(&sink, Level::Debug, "debug enabled");
        let drained = attachment.drain();
        assert!(!drained.reset);
        assert_eq!(
            texts(&drained.lines),
            ["2026-10-08 14:03:07.042 DEBUG{cao_core::run@42} debug enabled"]
        );

        let wakes_before = wakes.load(Ordering::SeqCst);
        sink.switch_profile("SSE", false).unwrap();
        assert_eq!(sink.current_path(), path);
        assert_eq!(wakes.load(Ordering::SeqCst), wakes_before);
        emit(&sink, Level::Debug, "debug hidden");
        emit(&sink, Level::Info, "after");
        let drained = attachment.drain();
        assert!(!drained.reset);
        assert_eq!(texts(&drained.lines), ["2026-10-08 14:03:07 [INFO] after"]);

        let expected_file = [
            HEADER,
            "<br><font color=Green>2026-10-08 14:03:07 [INFO] before</font>\n",
            "<br><font color=Blue>2026-10-08 14:03:07.042 DEBUG{cao_core::run@42} debug enabled</font>\n",
            "<br><font color=Green>2026-10-08 14:03:07 [INFO] after</font>\n",
        ]
        .concat();
        assert_eq!(read(&path), expected_file);

        let (late, _) = counting_attachment(&sink);
        assert_eq!(
            texts(&late.drain().lines),
            [
                "2026-10-08 14:03:07 [INFO] before",
                "2026-10-08 14:03:07.042 DEBUG{cao_core::run@42} debug enabled",
                "2026-10-08 14:03:07 [INFO] after",
            ]
        );
    }

    #[test]
    fn same_path_redirect_for_run_keeps_file_and_history_while_updating_debug() {
        let app = scratch_dir("log-same-path-redirect-for-run");
        let sink = open(&app, "SSE", false);
        let path = sink.current_path();
        emit(&sink, Level::Info, "before");
        let (attachment, wakes) = counting_attachment(&sink);
        assert_eq!(
            texts(&attachment.drain().lines),
            ["2026-10-08 14:03:07 [INFO] before"]
        );
        let wakes_before = wakes.load(Ordering::SeqCst);

        // Session path already matches the live file: no reopen, no reset wake,
        // and the updated debug flag takes effect.
        sink.redirect_for_run(true).unwrap();
        assert_eq!(sink.current_path(), path);
        assert_eq!(wakes.load(Ordering::SeqCst), wakes_before);
        emit(&sink, Level::Debug, "debug enabled");
        let drained = attachment.drain();
        assert!(!drained.reset);
        assert_eq!(
            texts(&drained.lines),
            ["2026-10-08 14:03:07.042 DEBUG{cao_core::run@42} debug enabled"]
        );

        let wakes_before = wakes.load(Ordering::SeqCst);
        sink.redirect_for_run(false).unwrap();
        assert_eq!(sink.current_path(), path);
        assert_eq!(wakes.load(Ordering::SeqCst), wakes_before);
        emit(&sink, Level::Debug, "debug hidden");
        emit(&sink, Level::Info, "after");
        let drained = attachment.drain();
        assert!(!drained.reset);
        assert_eq!(texts(&drained.lines), ["2026-10-08 14:03:07 [INFO] after"]);

        let expected_file = [
            HEADER,
            "<br><font color=Green>2026-10-08 14:03:07 [INFO] before</font>\n",
            "<br><font color=Blue>2026-10-08 14:03:07.042 DEBUG{cao_core::run@42} debug enabled</font>\n",
            "<br><font color=Green>2026-10-08 14:03:07 [INFO] after</font>\n",
        ]
        .concat();
        assert_eq!(read(&path), expected_file);

        let (late, _) = counting_attachment(&sink);
        assert_eq!(
            texts(&late.drain().lines),
            [
                "2026-10-08 14:03:07 [INFO] before",
                "2026-10-08 14:03:07.042 DEBUG{cao_core::run@42} debug enabled",
                "2026-10-08 14:03:07 [INFO] after",
            ]
        );
    }
}
