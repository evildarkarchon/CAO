//! The Animation optimizer (#502), ported from C++ `AnimationsOptimizer`.
//!
//! An SSE user's LE Animations are converted by running `hkxcmd.exe convert
//! <src> -o <dst> -v AMD64` as a subprocess, as C++ did. The exe is
//! `bin/hkxcmd.exe` in the app directory the composition root is given, never
//! the working directory (deviation 1). Core stages the output before calling
//! the backend, because `hkxcmd` writes straight to the path it is given, and
//! publishes it afterwards; a failed conversion is an Asset Failure that never
//! reaches publication.
//!
//! An Animation already in SSE's 64-bit packfile format is recognised from its
//! header ([`hkx_layout`]) and never handed to the converter (audit BE-7), so
//! a second run, or a run over a native SSE mod, starts no process for it.

use std::io::{self, Read};
use std::os::windows::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use cao_winfs::{compare_ordinal_ignore_case, is_reparse_point};

/// How long one conversion may run before it is stopped: C++ called
/// `QProcess::waitForFinished()` with its default of 30 seconds.
pub const CONVERSION_TIMEOUT: Duration = Duration::from_secs(30);

/// `CREATE_NO_WINDOW`: `hkxcmd` is a console program, and the GUI has no
/// console for it to share, so without this every Animation would flash a
/// console window. Qt 5's `QProcess` passed it whenever its parent had no
/// console.
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// How often a running converter is checked for exit.
const POLL_INTERVAL: Duration = Duration::from_millis(10);

/// Log text that `hkxcmd` prints for a load or save failure while still
/// exiting 0, matched case-insensitively as C++ did.
const FAILURE_MARKERS: [&str; 4] = [
    "not loadable",
    "failed to save file",
    "failed to load file",
    "unexpected exception occurred",
];

/// The two magic words that open a binary Havok packfile, as they lie on
/// disk in a little-endian file: `0x57E0E057` then `0x10C0C010`.
const PACKFILE_MAGIC: [u8; 8] = [0x57, 0xE0, 0xE0, 0x57, 0x10, 0xC0, 0xC0, 0x10];

/// Where a packfile header keeps its pointer size: after the magic, the
/// user tag and the file version, the first of its four layout-rule bytes.
const POINTER_SIZE_OFFSET: usize = 16;

/// What an Animation's header says about its layout.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HkxLayout {
    /// A binary packfile with 8-byte pointers: SSE's 64-bit format, which
    /// `-v AMD64` asks the converter to produce, so there is nothing to do.
    Packfile64,
    /// A binary packfile with 4-byte pointers: Skyrim LE's 32-bit format,
    /// which the converter turns into SSE's.
    Packfile32,
    /// Anything else, such as an XML or tagfile Animation or a file too short
    /// to hold a header. The converter decides what to make of it, as before.
    Other,
}

/// Reads the layout of the Animation at `path` from its first 17 bytes.
///
/// Only the header is read, so this costs one small read where a conversion
/// costs a process.
///
/// # Errors
/// The file cannot be opened or read.
pub fn hkx_layout(path: &Path) -> io::Result<HkxLayout> {
    let mut header = [0u8; POINTER_SIZE_OFFSET + 1];
    let mut file = std::fs::File::open(path)?;
    let mut filled = 0;
    // A short read is not the end of the file, so read until the header is
    // whole or the file ends.
    while filled < header.len() {
        match file.read(&mut header[filled..]) {
            Ok(0) => break,
            Ok(count) => filled += count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(error),
        }
    }
    if filled < header.len() || header[..PACKFILE_MAGIC.len()] != PACKFILE_MAGIC {
        return Ok(HkxLayout::Other);
    }
    Ok(match header[POINTER_SIZE_OFFSET] {
        8 => HkxLayout::Packfile64,
        4 => HkxLayout::Packfile32,
        _ => HkxLayout::Other,
    })
}

/// Why one Animation was not converted. None of them mutates the source, and
/// none is published; the staged output is left to Safety Cleanup.
#[derive(Debug, thiserror::Error)]
pub enum AnimationError {
    /// The app directory has no `bin/hkxcmd.exe`, so no Animation can be
    /// converted this run.
    #[error("HKXCMD not found at {}. Animations won't be processed", .exe.display())]
    NotFound { exe: PathBuf },
    /// The output is not an empty `.hkx` file apart from the source, which
    /// core's staging always supplies.
    #[error("Animation conversion requires an empty registered HKX staging file.")]
    InvalidStaging,
    /// The source or output path could not be made absolute, so the
    /// converter was never started.
    #[error("Cannot resolve the Animation paths for {}: {error}", .path.display())]
    Path {
        path: PathBuf,
        #[source]
        error: std::io::Error,
    },
    /// The converter could not be started.
    #[error("Cannot start Animation converter: {0}")]
    Start(#[source] std::io::Error),
    /// The converter was still running at the timeout; it was killed and
    /// waited for before this was returned.
    #[error("Animation converter did not finish for {}", .path.display())]
    Timeout { path: PathBuf },
    /// The converter failed, reported a failure in its log, or wrote no
    /// output. `output` is its stdout followed by its stderr.
    #[error("Cannot convert {}: {output}", .path.display())]
    Failed { path: PathBuf, output: String },
}

/// The `hkxcmd.exe` converter of one run.
///
/// Like C++'s optimizer it checks for the exe once, on the first conversion,
/// and logs its absence once; every later conversion fails without starting
/// anything.
#[derive(Debug, Clone)]
pub struct Hkxcmd {
    exe: PathBuf,
    timeout: Duration,
    /// Whether the exe was found, once the first conversion looked.
    found: Option<bool>,
    /// Test-only command builder override so unit tests can exercise timeout
    /// and lock-release behavior without a separate fake converter binary.
    #[cfg(test)]
    command: Option<fn(&Path, &Path, &Path) -> Command>,
}

impl Hkxcmd {
    /// The converter of the install at `app_dir`: its `bin/hkxcmd.exe`.
    pub fn in_app_dir(app_dir: &Path) -> Self {
        Self::new(app_dir.join("bin").join("hkxcmd.exe"))
    }

    /// The converter at `exe`, with [`CONVERSION_TIMEOUT`].
    pub fn new(exe: PathBuf) -> Self {
        Self {
            exe,
            timeout: CONVERSION_TIMEOUT,
            found: None,
            #[cfg(test)]
            command: None,
        }
    }

    /// The same converter, stopped after `timeout` instead. Production always
    /// keeps [`CONVERSION_TIMEOUT`]; this lets a test reach the kill path
    /// without waiting half a minute.
    #[cfg(test)]
    #[must_use]
    fn with_timeout(mut self, timeout: Duration) -> Self {
        self.timeout = timeout;
        self
    }

    /// Overrides the subprocess command constructed by [`Self::run`] for unit
    /// tests while keeping the production spawn, pipe-draining, timeout, and
    /// termination path intact.
    #[cfg(test)]
    #[must_use]
    fn with_command(mut self, command: fn(&Path, &Path, &Path) -> Command) -> Self {
        self.command = Some(command);
        self
    }

    /// Converts the Animation at `source` to SSE's 64-bit format, writing only
    /// to `output`, which must be an empty `.hkx` staging file that is not
    /// `source`. `source` is never changed.
    ///
    /// Blocks the calling thread (the Run Worker) until the converter exits or
    /// its timeout passes. Returns `Ok` only once the converter exited 0,
    /// logged no failure and left a non-empty `output`; the caller publishes
    /// or abandons it.
    ///
    /// # Errors
    /// [`AnimationError`], each logged at error or warning level.
    pub fn convert(&mut self, source: &Path, output: &Path) -> Result<(), AnimationError> {
        let not_found = || AnimationError::NotFound {
            exe: self.exe.clone(),
        };
        let found = *self.found.get_or_insert_with(|| {
            let found = self.exe.is_file();
            if !found {
                log::error!("{}", not_found());
            }
            found
        });
        if !found {
            return Err(not_found());
        }
        if !is_empty_staging_file(source, output) {
            let error = AnimationError::InvalidStaging;
            log::error!("{error}");
            return Err(error);
        }
        let result = self.run(source, output);
        match &result {
            Ok(()) => log::info!(
                "Successfully staged converted Animation {}",
                source.display()
            ),
            Err(error @ AnimationError::Failed { .. }) => log::warn!("{error}"),
            Err(error) => log::error!("{error}"),
        }
        result
    }

    /// Runs the converter on `source`, and judges its result as C++ did.
    fn run(&self, source: &Path, output: &Path) -> Result<(), AnimationError> {
        // Absolute, with native separators, as C++ passed them. An explicit
        // output keeps every converter write within the staged receipt;
        // passing only an input would let hkxcmd create an unregistered
        // "-out" sibling. These stay plain paths: hkxcmd is a separate
        // program, so CAO's extended-length conversion (WS-1) cannot reach
        // its file calls, and a path past MAX_PATH works only if hkxcmd
        // itself handles one. When it does not, the failure is this
        // Animation's own, contained like any other converter failure.
        let absolute = |path: &Path| {
            std::path::absolute(path).map_err(|error| AnimationError::Path {
                path: source.to_path_buf(),
                error,
            })
        };
        let source_full = absolute(source)?;
        let output_full = absolute(output)?;
        let mut child = self
            .build_command(&source_full, &output_full)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NO_WINDOW)
            .spawn()
            .map_err(AnimationError::Start)?;
        let stdout = drain(child.stdout.take());
        let stderr = drain(child.stderr.take());

        let Some(status) = wait_until(&mut child, Instant::now() + self.timeout) else {
            // The readers are not joined: a pipe could outlive the kill if the
            // converter had handed it on, and the output is not needed. They
            // end when the pipes close.
            return Err(AnimationError::Timeout {
                path: source.to_path_buf(),
            });
        };
        let mut log = join(stdout);
        log.extend(join(stderr));
        let log = String::from_utf8_lossy(&log).into_owned();
        let lowered = log.to_ascii_lowercase();
        let written = std::fs::metadata(output)
            .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0);
        // hkxcmd can report load/save failures in its log while still
        // exiting successfully, and exits 0 without writing for a file it
        // does not recognise.
        if status.success()
            && !FAILURE_MARKERS
                .iter()
                .any(|marker| lowered.contains(marker))
            && written
        {
            Ok(())
        } else {
            Err(AnimationError::Failed {
                path: source.to_path_buf(),
                output: log,
            })
        }
    }

    /// Builds the converter subprocess command for `source_full` and
    /// `output_full`.
    fn build_command(&self, source_full: &Path, output_full: &Path) -> Command {
        #[cfg(test)]
        if let Some(build) = self.command {
            return build(&self.exe, source_full, output_full);
        }
        let mut command = Command::new(&self.exe);
        command
            .arg("convert")
            .arg(source_full)
            .arg("-o")
            .arg(output_full)
            .args(["-v", "AMD64"]);
        command
    }
}

/// Whether `output` is an empty regular `.hkx` file, not a link, and not
/// `source` itself in any spelling: C++'s precondition on its staging file.
fn is_empty_staging_file(source: &Path, output: &Path) -> bool {
    let Ok(metadata) = std::fs::symlink_metadata(output) else {
        return false;
    };
    let is_hkx = output
        .extension()
        .is_some_and(|extension| extension.eq_ignore_ascii_case("hkx"));
    metadata.is_file()
        && !is_reparse_point(&metadata)
        && metadata.len() == 0
        && is_hkx
        && !same_path(source, output)
}

/// Whether `left` and `right` resolve to the same canonical path, compared
/// ordinally ignoring case, as C++ compared `canonicalFilePath`s. A path that
/// does not resolve matches nothing.
fn same_path(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => compare_ordinal_ignore_case(&left, &right).is_eq(),
        _ => false,
    }
}

/// Waits for `child` to exit until `deadline`, then kills it and waits for it
/// to be gone, so that no writer outlives the call: cleanup or another attempt
/// may own its output next. Returns the exit status, or `None` when it was
/// killed.
fn wait_until(child: &mut Child, deadline: Instant) -> Option<std::process::ExitStatus> {
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL_INTERVAL),
            // A failed wait is treated as a timeout: the process is stopped
            // either way.
            Ok(None) | Err(_) => break,
        }
    }
    // Killing a process that has just exited fails harmlessly; the wait
    // below is what guarantees it is gone.
    let _ = child.kill();
    let _ = child.wait();
    None
}

/// Reads `pipe` to its end on its own thread, so that neither of the
/// converter's output pipes can fill and stall it while the other is read.
fn drain(pipe: Option<impl Read + Send + 'static>) -> Option<JoinHandle<Vec<u8>>> {
    pipe.map(|mut pipe| {
        std::thread::spawn(move || {
            let mut bytes = Vec::new();
            // A read error only truncates the log the failure markers are
            // matched against; the exit code and output file still decide.
            let _ = pipe.read_to_end(&mut bytes);
            bytes
        })
    })
}

/// What a [`drain`] thread read, or nothing if it panicked.
fn join(reader: Option<JoinHandle<Vec<u8>>>) -> Vec<u8> {
    reader
        .and_then(|reader| reader.join().ok())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use std::os::windows::fs::OpenOptionsExt as _;

    use super::*;
    use crate::test_support::{scratch_dir, write};

    const HOLD_OUTPUT_ENV: &str = "CAO_TEST_HOLD_OUTPUT";

    /// Writes `bytes` to a fresh file and reads its layout.
    fn layout_of(name: &str, bytes: &[u8]) -> HkxLayout {
        let dir = std::env::temp_dir().join("cao-hkx-layout");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join(name);
        std::fs::write(&path, bytes).unwrap();
        hkx_layout(&path).unwrap()
    }

    /// The header with `pointer_size` at its layout-rule offset.
    fn header(pointer_size: u8) -> Vec<u8> {
        let mut bytes = PACKFILE_MAGIC.to_vec();
        bytes.extend_from_slice(&[0; 8]);
        bytes.push(pointer_size);
        bytes
    }

    /// Audit BE-7: only a whole packfile header with a 4- or 8-byte pointer
    /// size is recognised; anything else is left to the converter.
    #[test]
    fn the_pointer_size_byte_decides_the_layout() {
        assert_eq!(layout_of("64.hkx", &header(8)), HkxLayout::Packfile64);
        assert_eq!(layout_of("32.hkx", &header(4)), HkxLayout::Packfile32);
        assert_eq!(layout_of("odd.hkx", &header(2)), HkxLayout::Other);
        // One byte short of the pointer size.
        assert_eq!(
            layout_of("short.hkx", &header(8)[..POINTER_SIZE_OFFSET]),
            HkxLayout::Other
        );
        let mut xml = b"<?xml version=\"1.0\"?>".to_vec();
        xml.resize(32, b' ');
        assert_eq!(layout_of("xml.hkx", &xml), HkxLayout::Other);
        assert_eq!(layout_of("empty.hkx", b""), HkxLayout::Other);
    }

    /// A file that cannot be opened is an error, not a layout.
    #[test]
    fn a_missing_animation_is_an_error() {
        let missing = std::env::temp_dir().join("cao-hkx-layout-missing.hkx");
        assert!(hkx_layout(&missing).is_err());
    }

    /// Child-process entry point for
    /// [`a_converter_that_does_not_finish_is_stopped_before_convert_returns`].
    ///
    /// Returns immediately during normal `cargo test` runs when the env var is
    /// unset (CI rejects ignored tests). When spawned by the timeout test, it
    /// opens the staged output file with no sharing, writes a sibling marker to
    /// prove the lock was acquired, and sleeps until killed.
    #[test]
    fn hold_output_lock_for_timeout_test() {
        let Some(output) = std::env::var_os(HOLD_OUTPUT_ENV) else {
            return;
        };
        let output = PathBuf::from(output);
        let _held = std::fs::OpenOptions::new()
            .write(true)
            .share_mode(0)
            .open(&output)
            .unwrap();
        std::fs::write(output.with_file_name("locked.marker"), b"locked").unwrap();
        std::thread::sleep(Duration::from_secs(60));
    }

    fn hold_output_command(exe: &Path, _source: &Path, output: &Path) -> Command {
        let mut command = Command::new(exe);
        command
            .args([
                "--exact",
                "animations::tests::hold_output_lock_for_timeout_test",
                "--test-threads=1",
            ])
            .env(HOLD_OUTPUT_ENV, output);
        command
    }

    /// A converter that does not finish within the timeout is killed and waited
    /// for before `convert` returns, so cleanup never races a writer. The child
    /// opens the staged output with no sharing; deleting it immediately after
    /// `convert` returns proves the process is gone and its handle is released.
    #[test]
    fn a_converter_that_does_not_finish_is_stopped_before_convert_returns() {
        let dir = scratch_dir("animations-timeout");
        write(&dir, "walk.hkx", b"walk");
        write(&dir, "staged.hkx", b"");
        let exe = std::env::current_exe().unwrap();
        let mut hkxcmd = Hkxcmd::new(exe)
            .with_timeout(Duration::from_secs(1))
            .with_command(hold_output_command);

        let started = Instant::now();
        let error = hkxcmd
            .convert(&dir.join("walk.hkx"), &dir.join("staged.hkx"))
            .unwrap_err();

        assert!(matches!(error, AnimationError::Timeout { .. }), "{error}");
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "{:?}",
            started.elapsed()
        );
        assert!(
            dir.join("locked.marker").exists(),
            "the child process must acquire the exclusive output lock before timing out"
        );
        std::fs::remove_file(dir.join("staged.hkx")).unwrap();
    }

    /// `Hkxcmd::convert` requires an empty, regular `.hkx` staging file apart
    /// from the source itself; otherwise it rejects the call without spawning
    /// any subprocess.
    #[test]
    fn conversion_requires_an_empty_hkx_staging_file_apart_from_the_source() {
        let dir = scratch_dir("animations-staging-checks");
        write(&dir, "walk.hkx", b"walk");
        write(&dir, "written.hkx", b"already written");
        write(&dir, "staged.nif", b"");
        // An empty source passes every other check, so only its identity with
        // the output, in any case, rejects the last two.
        write(&dir, "empty.hkx", b"");
        let exe = std::env::current_exe().unwrap();
        let mut hkxcmd = Hkxcmd::new(exe).with_command(|_, _, _| {
            panic!("converter must not be started when staging is invalid")
        });

        for (source, output) in [
            ("walk.hkx", "written.hkx"),
            ("walk.hkx", "staged.nif"),
            ("walk.hkx", "missing.hkx"),
            ("empty.hkx", "empty.hkx"),
            ("empty.hkx", "EMPTY.HKX"),
        ] {
            let output = dir.join(output);
            let error = hkxcmd.convert(&dir.join(source), &output).unwrap_err();
            assert!(
                matches!(error, AnimationError::InvalidStaging),
                "{}: {error}",
                output.display()
            );
        }
        assert_eq!(std::fs::read(dir.join("walk.hkx")).unwrap(), b"walk");
    }
}
