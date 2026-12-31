//! Scenario helpers shared by `cao-core`'s run scenarios.
//!
//! The fakes of `cao-core`'s seams live in `cao_core::test_support` (#547);
//! this fixture keeps what is not a fake. Fixture trees are real directories
//! under the target directory.

#![allow(dead_code)]

pub mod capture_log;

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

use cao_core::routing::{ExecutionMode, ProfileCapabilities, RequestedWork};
use cao_core::run::{
    InlineRunScheduler, ModSelection, OptimizationRunResult, OptimizationRunService, RunHandle,
    RunRequest, SelectedProfile,
};
use cao_core::test_support::{
    EventLog, FakeBackendFactory, ScriptedToolset, ToolsetConfiguration, sse_profile,
};

/// Serializes scenarios that start runs: one active run is allowed per
/// process, and the test harness runs a file's tests on parallel threads.
pub fn serial() -> MutexGuard<'static, ()> {
    static SERIAL: Mutex<()> = Mutex::new(());
    SERIAL
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// A fresh, empty directory under the target directory for one scenario.
pub fn scratch_dir(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR"))
        .join("cao-core")
        .join(name);
    // A missing directory is the expected case; anything else surfaces in create_dir_all.
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A fresh, empty Mod Root `<name>/mod` whose directory is case-sensitive,
/// as WSL or `fsutil` makes one, or `None` on a host that cannot make it:
/// per-directory case sensitivity needs NTFS, the support Windows ships for
/// WSL, and a volume that allows it.
///
/// It lives under the system temporary directory, not the target directory,
/// since a volume may refuse the attribute. `fsutil` can report a refusal
/// and still exit 0, so the directory is proven case-sensitive by creating
/// two names that differ only in case.
pub fn case_sensitive_dir(name: &str) -> Option<PathBuf> {
    let parent = std::env::temp_dir()
        .join("cao-core-case-sensitive")
        .join(name);
    // A missing directory is the expected case; anything else surfaces in create_dir_all.
    let _ = std::fs::remove_dir_all(&parent);
    let root = parent.join("mod");
    std::fs::create_dir_all(&root).unwrap();
    let root = canonical(&root);
    // Only an empty directory can change its case sensitivity.
    let _ = std::process::Command::new("fsutil.exe")
        .args(["file", "setCaseSensitiveInfo"])
        .arg(&root)
        .arg("enable")
        .output();
    let probe = |name: &str| {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(root.join(name))
            .is_ok()
    };
    let case_sensitive = probe("case-probe") && probe("CASE-PROBE");
    for name in ["case-probe", "CASE-PROBE"] {
        // Absent when its creation failed; the root must be empty either way.
        let _ = std::fs::remove_file(root.join(name));
    }
    if !case_sensitive {
        eprintln!("skipped: case-sensitive directories are unavailable on this host");
        return None;
    }
    Some(root)
}

/// Writes each relative file under `root` with its own name as content.
pub fn write_tree(root: &Path, files: &[&str]) {
    for file in files {
        let path = root.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, file.as_bytes()).unwrap();
    }
}

/// Every file under `root` with its bytes, for proving a tree was not touched.
pub fn snapshot_tree(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut pending = vec![root.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in std::fs::read_dir(&directory).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                pending.push(path);
            } else {
                files.insert(
                    path.strip_prefix(root).unwrap().to_path_buf(),
                    std::fs::read(&path).unwrap(),
                );
            }
        }
    }
    files
}

/// The canonical form of a directory, as Preparing resolves it.
pub fn canonical(path: &Path) -> PathBuf {
    cao_winfs::canonical(path).unwrap()
}

/// Creates the directory junction `link` pointing at `target`.
pub fn junction(link: &Path, target: &Path) {
    let created = std::process::Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(link)
        .arg(target)
        .output()
        .expect("cmd runs");
    assert!(
        created.status.success(),
        "mklink /J failed: {}",
        String::from_utf8_lossy(&created.stderr)
    );
}

/// Removes tracked files/junctions on drop so unpaired-surrogate entries and
/// junction loops never remain in scratch directories after a test.
#[derive(Default)]
pub struct PathCleanup(Vec<PathBuf>);

impl PathCleanup {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn track(&mut self, path: PathBuf) -> PathBuf {
        self.0.push(path.clone());
        path
    }
}

impl Drop for PathCleanup {
    fn drop(&mut self) {
        for path in self.0.iter().rev() {
            let _ = std::fs::remove_file(path);
            let _ = std::fs::remove_dir(path);
        }
    }
}

/// The provider most scenarios use: the SSE-like profile, with a fresh
/// default [`ScriptedToolset`] for each run, whose Asset attempts run through
/// a no-op backend while Archive extraction and Archive Finalization are
/// core's own over the fake reader, writer and probes.
pub fn test_configuration() -> Arc<ToolsetConfiguration> {
    toolset_configuration(Arc::new(ScriptedToolset::default()))
}

/// A provider of the SSE-like profile that returns a fresh Run Toolset over
/// `toolset` to each run, shared as the Optimization Run Service takes it.
pub fn toolset_configuration(toolset: Arc<ScriptedToolset>) -> Arc<ToolsetConfiguration> {
    Arc::new(ToolsetConfiguration::sse(toolset))
}

/// Like [`toolset_configuration`], but the SSE-like profile prefers
/// conversion, so a run requesting native Texture work also converts its
/// convertible Textures and maintains Mesh references.
pub fn converting_configuration(toolset: Arc<ScriptedToolset>) -> Arc<ToolsetConfiguration> {
    Arc::new(ToolsetConfiguration::new(
        sse_profile().with_conversion_preference(true),
        toolset,
    ))
}

/// A provider whose `.bsa` profile supports no Profile Capability, with a
/// default [`ScriptedToolset`], so any requested work fails Preparing with a
/// Policy Conflict: the way a real run with work stops in Preparing before
/// staging recovery.
pub fn unsupporting_configuration() -> Arc<ToolsetConfiguration> {
    Arc::new(ToolsetConfiguration::new(
        SelectedProfile::new(ProfileCapabilities::define(".bsa", &[])),
        Arc::new(ScriptedToolset::default()),
    ))
}

/// Runs `request` to its terminal result on the inline scheduler, loading
/// the Selected Profile and Run Toolset from `configuration`, and returns the
/// result with the events the run dispatched.
///
/// The caller holds [`serial`]: one active run is allowed per process.
pub fn run_with(
    configuration: Arc<ToolsetConfiguration>,
    request: RunRequest,
) -> (Arc<OptimizationRunResult>, EventLog) {
    let service =
        OptimizationRunService::with_scheduler(Arc::new(InlineRunScheduler), Some(configuration));
    let events = EventLog::default();
    let handle = service
        .start(request, Some(events.dispatcher()))
        .expect("the run starts");
    (handle.wait(), events)
}

/// The production shape of a run's Asset attempts: a scripted Toolset whose
/// attempts drive `factory`'s fake backend directly through `RunToolset`, one
/// backend per run. Keep clones of the factory's shared logs to observe it.
/// Like every scripted Toolset, it runs core's real Archive work.
pub fn backend_toolset(factory: FakeBackendFactory) -> Arc<ScriptedToolset> {
    Arc::new(ScriptedToolset::default().with_backend(factory))
}

/// The shared Mod Root of scenarios that need one to exist but not to hold Assets.
pub fn test_mod_root() -> PathBuf {
    static ROOT: OnceLock<PathBuf> = OnceLock::new();
    ROOT.get_or_init(|| scratch_dir("empty-mod-root")).clone()
}

/// A no-work Apply request whose Mod Root passes Preparing.
pub fn no_work_request() -> RunRequest {
    RunRequest::new(
        "SkyrimSE",
        ExecutionMode::Apply,
        ModSelection::SingleModRoot(test_mod_root()),
        Vec::new(),
    )
}

/// A request for one kind of work over one Mod Root.
pub fn request(mode: ExecutionMode, root: &Path, work: &[RequestedWork]) -> RunRequest {
    RunRequest::new(
        "SkyrimSE",
        mode,
        ModSelection::SingleModRoot(root.to_path_buf()),
        work.to_vec(),
    )
}

/// A slot a dispatcher can read the run's own handle from once `start` returns.
pub type HandleSlot = Arc<OnceLock<RunHandle>>;

/// Takes the handle back out of its slot on the test thread, so it is never
/// dropped (and joined) on the run's own worker.
pub fn reclaim(slot: HandleSlot) -> RunHandle {
    Arc::into_inner(slot)
        .expect("the dispatcher released its slot")
        .into_inner()
        .expect("the handle was stored")
}

/// `target` relative to the working directory, without changing it: the
/// harness runs tests on parallel threads, so the process-wide working
/// directory must stay put. Both paths must be on one volume.
pub fn relative_to_working_directory(target: &Path) -> PathBuf {
    let base = canonical(&std::env::current_dir().unwrap());
    let target = canonical(target);
    let common = base
        .components()
        .zip(target.components())
        .take_while(|(left, right)| left == right)
        .count();
    assert!(
        common > 0,
        "{} shares no volume with the working directory",
        target.display()
    );
    let mut relative = PathBuf::new();
    for _ in base.components().skip(common) {
        relative.push("..");
    }
    relative.extend(target.components().skip(common));
    relative
}

/// Leaves the staging of a run that crashed while staging `destination`: a
/// valid `CAO-STAGING 3` area (`.cao-staging`, empty `owner.lock`, run child
/// directory, `ownership.manifest`) and a partial sibling beside `destination`
/// that the manifest owns. Returns the sibling path.
pub fn crashed_run_leftover(root: &Path, destination: &str) -> PathBuf {
    const CHILD_NONCE: &str = "0123456789abcdef0123456789abcdef";
    const SIBLING_NONCE: &str = "fedcba9876543210fedcba9876543210";

    let root = canonical(root);
    let run_id = cao_core::run::create_run_id();
    let child = format!("run-{run_id}-{CHILD_NONCE}");
    let staging = root.join(".cao-staging");
    std::fs::create_dir_all(staging.join(&child)).unwrap();
    std::fs::write(staging.join("owner.lock"), b"").unwrap();

    let destination = Path::new(destination);
    let extension = destination
        .extension()
        .and_then(|ext| ext.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_else(|| {
            panic!(
                "destination `{}` has no UTF-8 extension",
                destination.display()
            )
        });
    let prefix = match extension.as_str() {
        "dds" => ".cao-staging-texture-",
        "hkx" => ".cao-staging-animation-",
        "nif" | "btr" | "bto" => ".cao-staging-mesh-",
        other => panic!("unsupported crashed-run destination extension `.{other}`"),
    };
    let sibling_name = format!("{prefix}{run_id}-{SIBLING_NONCE}.{extension}");
    let parent = destination
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let (sibling_path, sibling_record) = match parent {
        Some(parent) => {
            let parent_generic = cao_winfs::generic_utf8(parent).unwrap();
            (
                root.join(parent).join(&sibling_name),
                format!("{parent_generic}/{sibling_name}"),
            )
        }
        None => (root.join(&sibling_name), sibling_name),
    };
    let quote = |text: &str| {
        let mut quoted = String::with_capacity(text.len() + 2);
        quoted.push('"');
        for character in text.chars() {
            if character == '"' || character == '\\' {
                quoted.push('\\');
            }
            quoted.push(character);
        }
        quoted.push('"');
        quoted
    };
    let root_generic = cao_winfs::generic_utf8(&root).unwrap();
    let manifest = format!(
        "CAO-STAGING 3\n{}\n{} {}\n2\nD {}\nS {}\n",
        quote(&root_generic),
        quote(&run_id),
        quote(&child),
        quote(&child),
        quote(&sibling_record),
    );
    std::fs::write(staging.join("ownership.manifest"), manifest).unwrap();
    if let Some(dir) = sibling_path.parent() {
        std::fs::create_dir_all(dir).unwrap();
    }
    std::fs::write(&sibling_path, "partial output").unwrap();
    sibling_path
}

/// The Archives directly in `root`, by the fake game's two extensions.
pub fn archives_in(root: &Path) -> Vec<PathBuf> {
    let mut archives: Vec<PathBuf> = std::fs::read_dir(root)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.is_file()
                && path
                    .extension()
                    .is_some_and(|extension| extension == "bsa" || extension == "ba2")
        })
        .collect();
    archives.sort();
    archives
}
