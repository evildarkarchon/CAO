//! Temporary Ownership: the run's durable staging registry, staged publication
//! through one-use receipts, Safety Cleanup, and crash recovery.
//!
//! See `docs/architecture/staging-ownership.md`. Each Mod Root reserves
//! `.cao-staging`, which holds a stable `owner.lock`, the `ownership.manifest`
//! and one run child, `run-<Run ID>-<nonce>`. Generated Asset siblings named
//! `.cao-staging-<kind>-<Run ID>-<nonce>.<ext>` sit beside their destinations
//! and are registered as `S` records. The writer emits v3 manifests and
//! publishes a complete snapshot before it exclusively creates any newly owned
//! entry, so a crash at any point leaves every temporary path named in the
//! manifest that owns it.
//!
//! A producer captures its destination before loading the original bytes,
//! stages a durable sibling, writes it through a move-only
//! [`PublicationReceipt`], and publishes it natively on the same volume before
//! releasing the temporary name from the ownership manifest (see `publication`).
//! Only durable temporary paths created under Temporary Ownership are tracked:
//! source Assets, committed destinations, backups and retained evidence are
//! never registered, so Safety Cleanup never deletes them.
//!
//! [`TemporaryArtifactRegistry::prepare_root`] recovers a crashed run's
//! leftover staging (`v1` to `v3` manifests); see the `recovery` submodule. It
//! reports `StagingActive` while another process holds the lock, and fails
//! closed with `StagingOwnershipUnverified` on staging it cannot prove it
//! owns, before deleting anything. Once deletion has begun, an entry whose
//! parent changed is still `StagingOwnershipUnverified`, and any other
//! removal failure is `StagingRecoveryFailed`.
//!
//! Dropping the registry releases its pins and `owner.lock` without cleaning
//! up or deleting either control file: callers must run Safety Cleanup
//! explicitly.

#[cfg(test)]
mod durable_tests;
mod publication;
mod recovery;
#[cfg(test)]
mod recovery_tests;
#[cfg(test)]
mod test_support;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{File, Metadata};
use std::io::{self, Write as _};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};

use cao_winfs::{
    Access, FileFacts, FileIdentity, Open, OwnerLock, OwnerLockError, Share, canonical,
    compare_ordinal_ignore_case, delete_by_handle, generic_utf8, is_reparse_point,
    move_file_write_through, random_nonce, volume_guid_path, weakly_canonical,
};

pub(crate) use publication::{
    PublicationPolicy, PublicationReceipt, PublicationResult, PublicationState, PublicationTarget,
    fingerprint, ineligibility, probe_ineligibility, reserved_device_name,
};

use crate::run::{CancellationToken, RunFailure, RunFailureCode, RunId, RunPhase};
use recovery::Halt;

/// The reserved staging directory beneath every Mod Root.
const STAGING_DIRECTORY: &str = ".cao-staging";
const OWNER_LOCK: &str = "owner.lock";
const MANIFEST: &str = "ownership.manifest";
const MANIFEST_SCRATCH: &str = "ownership.manifest.next";
const CONFLICT_CONTROL: &str = "ownership.conflict";
/// The format bounds recovery enforces; the writer refuses to exceed them.
const MANIFEST_BYTE_LIMIT: usize = 8 * 1024 * 1024;
const REGISTRATION_LIMIT: usize = 100_000;

/// Why a staging operation failed.
///
/// Producers report these as staging failures; only [`StagingError::Ownership`]
/// carries a staging Run Failure code, because it describes a Mod Root's
/// reserved namespace rather than one attempt.
#[derive(Debug, thiserror::Error)]
pub(crate) enum StagingError {
    /// The reserved namespace is active, unverifiable or could not be
    /// recovered. `path` is the affected entry.
    #[error("{detail}")]
    Ownership {
        code: RunFailureCode,
        path: PathBuf,
        detail: String,
    },
    /// A path could not be resolved. Resolution comes before staging touches
    /// the ownership manifest, so producers treat it as safe to continue.
    #[error("{context} `{}`: {source}", .path.display())]
    Lookup {
        context: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// A filesystem operation on a resolved path failed.
    #[error("{context} `{}`: {source}", .path.display())]
    Io {
        context: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    /// An exclusive creation found the new staging name already occupied by
    /// an entry this run does not own.
    #[error("An unowned entry already occupies a new staging path: {}", .0.display())]
    Collision(PathBuf),
    /// The request breaks the staging contract, such as a destination
    /// outside its Mod Root or a changed destination.
    #[error("{0}")]
    Invalid(String),
    /// The Asset at `path` is a link or a hard-linked file, which CAO never
    /// replaces: publishing over a hard link would leave its other names on
    /// the old bytes, and over a link would replace the link rather than the
    /// file it names. Captures report it before anything is staged.
    #[error("{reason}: `{}`", .path.display())]
    Ineligible { path: PathBuf, reason: &'static str },
}

impl StagingError {
    /// Whether this is a [`Self::Lookup`] failure, which comes before any
    /// change to the ownership manifest: the one failure from staging onward
    /// that producers treat as safe to continue.
    pub(crate) fn is_lookup(&self) -> bool {
        matches!(self, Self::Lookup { .. })
    }

    /// A fail-closed `StagingOwnershipUnverified` failure for `path`.
    fn unverified(path: &Path, detail: impl Into<String>) -> Self {
        Self::Ownership {
            code: RunFailureCode::StagingOwnershipUnverified,
            path: path.to_path_buf(),
            detail: detail.into(),
        }
    }

    /// A `map_err` adapter turning an I/O error on `path` into [`Self::Io`].
    pub(crate) fn io(context: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Self {
        let path = path.to_path_buf();
        move |source| Self::Io {
            context,
            path,
            source,
        }
    }

    /// A `map_err` adapter turning a failure to resolve `path` into
    /// [`Self::Lookup`], the one staging error producers may continue past.
    fn lookup(context: &'static str, path: &Path) -> impl FnOnce(io::Error) -> Self {
        let path = path.to_path_buf();
        move |source| Self::Lookup {
            context,
            path,
            source,
        }
    }
}

/// One manifest record. `relative` is generic (`/`-separated) UTF-8 text,
/// relative to the reserved directory, or to the Mod Root for an `S` record.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Artifact {
    relative: String,
    directory: bool,
    /// An `S` record: a generated Asset sibling relative to the Mod Root.
    root_relative: bool,
}

/// One Mod Root's staging area, once bootstrap has claimed it.
#[derive(Default)]
struct Area {
    /// The run child's name, `run-<Run ID>-<nonce>`; empty until published.
    child: String,
    artifacts: Vec<Artifact>,
    /// Pins the run child until its staged Archive files have been removed.
    child_pin: Option<File>,
    /// Ordinary ancestors of staged siblings, pinned while a sibling beneath
    /// them is registered so none can be renamed into a link. Each is
    /// released with the last registered sibling beneath it: the handles
    /// deny deletion, so a pin held to Safety Cleanup would stop Archive
    /// Finalization pruning a folder its packed sources emptied (audit FS-2).
    parent_pins: BTreeMap<PathBuf, File>,
    /// Bootstrap finished: the initial manifest and the run child exist.
    ready: bool,
}

impl Area {
    /// Drops the pin of every directory no registered sibling still lies
    /// beneath. Called after a release snapshot is published, so a pin only
    /// goes once nothing it protects is still owned; a sibling that is
    /// registered keeps every ancestor up to the Mod Root pinned.
    fn release_unneeded_parent_pins(&mut self, root: &Path) {
        let mut needed = std::collections::BTreeSet::new();
        for artifact in self
            .artifacts
            .iter()
            .filter(|artifact| artifact.root_relative)
        {
            let path = artifact_path(root, artifact);
            let mut parent = path.parent();
            while let Some(directory) = parent
                && directory != root
                && directory.starts_with(root)
            {
                needed.insert(directory.to_path_buf());
                parent = directory.parent();
            }
        }
        self.parent_pins
            .retain(|directory, _| needed.contains(directory));
    }
}

/// A verified canonical Mod Root held pinned against rename for the lifetime
/// of the registry.
struct PreparedRoot {
    /// Non-delete-sharing handle keeping the Mod Root pinned against rename.
    root_pin: File,
    /// Object identity of `root_pin`, reused for same-volume checks and
    /// root-level destination verification without reopening the Mod Root.
    identity: FileIdentity,
    /// Lazily resolved volume GUID path of this Mod Root, populated only when
    /// comparing a parent whose `FileIdentity::is_full_file_id()` differs from
    /// `identity.is_full_file_id()`.
    volume_guid: Option<PathBuf>,
}

impl PreparedRoot {
    /// Confirms `parent_identity` (at `parent_path`) resides on the same volume
    /// as this Mod Root. Compares `FileIdentity::same_volume` directly when
    /// both carry matching full/fallback file-ID kinds, falling back to the
    /// lazily cached volume GUID path only when their ID kinds differ.
    fn verify_same_volume(
        &mut self,
        root: &Path,
        parent_path: &Path,
        parent_identity: &FileIdentity,
    ) -> Result<(), StagingError> {
        let same = if self.identity.is_full_file_id() == parent_identity.is_full_file_id() {
            self.identity.same_volume(parent_identity)
        } else {
            let root_volume = match &self.volume_guid {
                Some(guid) => guid.as_path(),
                None => {
                    let guid = volume_guid_path(root).map_err(StagingError::io("Resolve", root))?;
                    self.volume_guid.insert(guid).as_path()
                }
            };
            let parent_volume =
                volume_guid_path(parent_path).map_err(StagingError::io("Resolve", parent_path))?;
            compare_ordinal_ignore_case(root_volume, &parent_volume).is_eq()
        };
        if !same {
            return Err(StagingError::Invalid(
                "The staged output and Mod Root must be on the same volume.".to_owned(),
            ));
        }
        Ok(())
    }
}

/// The registry's state, shared with the receipts it issues.
struct Inner {
    /// Safety Cleanup has started: no further registration or publication.
    cleaned: bool,
    /// Temporary names whose files a deferred publication already moved to
    /// their destinations, still registered until
    /// [`TemporaryArtifactRegistry::release_published`] releases them together.
    unreleased: Vec<PathBuf>,
    run_id: RunId,
    /// Verified canonical Mod Roots kept pinned until drop.
    prepared_roots: BTreeMap<PathBuf, PreparedRoot>,
    /// Reserved-directory pins plus ownership locks, held until drop.
    pins: Vec<File>,
    locks: Vec<OwnerLock>,
    areas: BTreeMap<PathBuf, Area>,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Inner")
            .field("cleaned", &self.cleaned)
            .finish_non_exhaustive()
    }
}

impl Inner {
    /// Empty state whose staging names derive from `run_id`. It touches
    /// nothing until a root is prepared or a file is staged.
    fn new(run_id: RunId) -> Self {
        Self {
            cleaned: false,
            unreleased: Vec::new(),
            run_id,
            prepared_roots: BTreeMap::new(),
            pins: Vec::new(),
            locks: Vec::new(),
            areas: BTreeMap::new(),
        }
    }

    /// Resolves `mod_root` to its canonical path, returning a cached prepared
    /// root without Win32 canonicalization on an exact hit.
    fn resolve_root(&self, mod_root: &Path) -> Result<PathBuf, StagingError> {
        if let Some((cached, _)) = self.prepared_roots.get_key_value(mod_root) {
            return Ok(cached.clone());
        }
        if !mod_root.is_absolute() {
            return Err(StagingError::Invalid(
                "A Mod Root must be absolute.".to_owned(),
            ));
        }
        #[cfg(test)]
        ROOT_CANONICALIZATIONS.with(|count| count.set(count.get() + 1));
        let root = canonical(mod_root).map_err(StagingError::lookup("Resolve", mod_root))?;
        if let Some((cached, _)) = self.prepared_roots.get_key_value(&root) {
            return Ok(cached.clone());
        }
        Ok(root)
    }

    /// Returns the live directory pin currently held for `parent` beneath
    /// canonical `root`: the cached root pin when `parent == root`, otherwise
    /// the area's held parent pin for `parent`.
    fn held_parent_pin(&self, root: &Path, parent: &Path) -> Option<&File> {
        if parent == root {
            self.prepared_roots
                .get(root)
                .map(|prepared| &prepared.root_pin)
        } else {
            self.areas
                .get(root)
                .and_then(|area| area.parent_pins.get(parent))
        }
    }

    /// Returns the cached `FileIdentity` of `root` if this registry already
    /// holds a live pin on it.
    fn cached_root_identity(&self, root: &Path) -> Option<FileIdentity> {
        self.prepared_roots
            .get(root)
            .map(|prepared| prepared.identity)
    }

    /// Prepares a canonical Mod Root before any work, during Apply Preparing,
    /// and keeps it pinned against rename until the registry is dropped.
    ///
    /// Absent staging is not created. Existing staging is recovered: once its
    /// ownership is proven, every recorded entry still present is removed,
    /// and this registry keeps the recovered `owner.lock` and reuses the area.
    /// A failure names the affected path and says what to do:
    /// `StagingActive` while another process owns the area, and
    /// `StagingOwnershipUnverified` when ownership cannot be proven, which
    /// deletes nothing. After deletion began, the remaining entries stay
    /// owned: an entry whose parent changed is `StagingOwnershipUnverified`,
    /// and any other removal failure `StagingRecoveryFailed`. A reserved
    /// directory holding only its lock, which only an interrupted bootstrap
    /// leaves, is `StagingOwnershipUnverified` with guidance of its own.
    /// Cancellation returns no failure; the executor observes the same token.
    fn prepare_root(&mut self, mod_root: &Path, stop: &CancellationToken) -> Option<RunFailure> {
        const REMAINING: &str = " Leave remaining staging in place; check permissions and \
                                 ownership before retrying recovery.";
        let staging = mod_root.join(STAGING_DIRECTORY);
        match self.recover(mod_root, &staging, stop) {
            Ok(()) | Err(Halt::Cancelled) => None,
            Err(Halt::Failed(StagingError::Ownership { code, path, detail })) => {
                let guidance = if code == RunFailureCode::StagingActive {
                    " Wait for the owning CAO run to finish, then retry."
                } else {
                    " Leave the contents in place. Inspect ownership.manifest and move \
                     unrecognized material outside .cao-staging before retrying."
                };
                Some(
                    RunFailure::new(code, RunPhase::Preparing, format!("{detail}{guidance}"))
                        .with_path(path),
                )
            }
            // A filesystem error before deletion began still leaves ownership unproven.
            Err(Halt::Failed(error)) => Some(
                RunFailure::new(
                    RunFailureCode::StagingOwnershipUnverified,
                    RunPhase::Preparing,
                    format!("{error}{REMAINING}"),
                )
                .with_path(staging),
            ),
            Err(Halt::NoManifest { staging }) => Some(
                RunFailure::new(
                    RunFailureCode::StagingOwnershipUnverified,
                    RunPhase::Preparing,
                    "The staging area holds only its ownership lock and no ownership.manifest: \
                     a CAO run stopped while creating it, before it staged anything. If no \
                     CAO run is using this Mod Root, delete .cao-staging and retry.",
                )
                .with_path(staging),
            ),
            Err(Halt::RecoveryFailed { path, error }) => Some(
                RunFailure::new(
                    RunFailureCode::StagingRecoveryFailed,
                    RunPhase::Preparing,
                    format!("{error}{REMAINING}"),
                )
                .with_path(path),
            ),
        }
    }

    /// Validates a captured Asset target, pins its ordinary ancestors directly
    /// into `area.parent_pins` in one walk, registers a unique sibling durably,
    /// and exclusively creates it empty.
    ///
    /// The sibling's extension is the destination's, lowercased, and only DDS,
    /// NIF, BTR, BTO and HKX destinations can be staged. Extension, path, and
    /// leaf-metadata validation precede claiming `.cao-staging`, and any error
    /// after pinning releases parent pins no registered sibling still needs.
    fn stage_file(&mut self, target: &PublicationTarget) -> Result<PathBuf, StagingError> {
        // 1. Validate the canonical lowercase sibling extension up front so an
        //    ineligible extension never creates `.cao-staging` on disk.
        let extension = target
            .destination
            .extension()
            .map(|extension| format!(".{}", extension.to_string_lossy().to_ascii_lowercase()))
            .unwrap_or_default();
        let Some(prefix) = staging_prefix(&extension) else {
            return Err(StagingError::Invalid(
                "Asset staging requires a DDS, NIF, BTR, BTO, or HKX destination.".to_owned(),
            ));
        };

        // 2. Validate confinement and ambiguous Windows names, and confirm the
        //    destination leaf still matches `target.leaf` (identity + change
        //    metadata only; publication compares the full content fingerprint).
        let relative = publication::validate_destination_path(&target.root, &target.destination)?;
        let relative_parent = relative.parent().unwrap_or(Path::new(""));
        let destination_parent = generic(relative_parent)?;
        let unchanged = match (
            publication::destination_leaf(&target.destination)?,
            &target.leaf,
        ) {
            (None, None) => true,
            (Some((identity, facts)), Some(leaf)) => leaf.matches_leaf(&identity, &facts),
            _ => false,
        };
        if !unchanged {
            return Err(StagingError::Invalid(
                "Publication destination changed after input capture.".to_owned(),
            ));
        }

        // 3. Claim the staging area (reusing cached prepared roots without
        //    re-scanning, while failing closed if `.cao-staging` appeared).
        self.prepare_area(&target.root)?;

        // 4–5. Walk and pin missing ordinary ancestors directly into
        //      `area.parent_pins`, verify parent identity and same-volume
        //      confinement, then register and create the empty sibling. Any
        //      failure releases unneeded parent pins immediately.
        let parent = target.destination.parent().unwrap_or(&target.destination);
        let result = (|| -> Result<PathBuf, StagingError> {
            let parent_identity = {
                let area = self
                    .areas
                    .get_mut(&target.root)
                    .expect("prepare_area claimed the area");
                if !pin_parent_directories(&target.root, parent, &mut area.parent_pins)? {
                    return Err(StagingError::unverified(
                        parent,
                        "A staged Asset parent disappeared before creation.",
                    ));
                }
                if relative_parent.as_os_str().is_empty() {
                    self.prepared_roots[&target.root].identity
                } else {
                    let pin = area
                        .parent_pins
                        .get(parent)
                        .expect("pin_parent_directories pinned parent");
                    FileIdentity::of(pin).map_err(StagingError::io("Identify", parent))?
                }
            };
            if parent_identity != target.parent {
                return Err(StagingError::Invalid(
                    "Publication destination parent changed after staging.".to_owned(),
                ));
            }
            if !relative_parent.as_os_str().is_empty() {
                self.prepared_roots
                    .get_mut(&target.root)
                    .expect("prepare_area recorded the prepared root")
                    .verify_same_volume(&target.root, parent, &parent_identity)?;
            }
            let filename = format!("{prefix}{}-{}{extension}", self.run_id, nonce()?);
            let sibling_relative = if destination_parent.is_empty() {
                filename
            } else {
                format!("{destination_parent}/{filename}")
            };
            Ok(self
                .create_registered_files(&target.root, vec![sibling_relative], true)?
                .pop()
                .expect("one file was registered"))
        })();
        if result.is_err()
            && let Some(area) = self.areas.get_mut(&target.root)
        {
            area.release_unneeded_parent_pins(&target.root);
        }
        result
    }

    /// Durably registers `count` unique files beneath the owned run child of
    /// canonical `root` with one manifest snapshot, then exclusively creates
    /// each one empty, returning their paths in creation order.
    ///
    /// This is how an Archive's entries are staged. Registering them one at
    /// a time rewrites a manifest that grows with every entry, which is
    /// quadratic in the entry count; the protocol only needs each name to be
    /// in a flushed snapshot before its file exists, and one snapshot does
    /// that for all of them. An interruption between the snapshot and the
    /// last creation leaves registered names with no file, which cleanup and
    /// recovery already skip.
    ///
    /// # Errors
    /// Invalid ownership, unavailable lock, format-limit violation, or an I/O
    /// failure. The manifest's format limit is checked before any file is
    /// created. After a failure, files this call already created stay
    /// registered for Safety Cleanup.
    fn stage_archive_files(
        &mut self,
        root: &Path,
        count: usize,
    ) -> Result<Vec<PathBuf>, StagingError> {
        if count == 0 {
            // Nothing to own, so the reserved directory is not even claimed.
            return Ok(Vec::new());
        }
        self.prepare_area(root)?;
        let child = &self.areas[root].child;
        let relatives = (0..count)
            .map(|_| Ok(format!("{child}/archive-entry-{}", nonce()?)))
            .collect::<Result<Vec<_>, StagingError>>()?;
        self.create_registered_files(root, relatives, false)
    }

    /// Removes a temporary registration after publication moved its file to
    /// the destination. The destination is never part of the protocol.
    ///
    /// # Errors
    /// [`StagingError::Invalid`] when the temporary still exists or is not
    /// registered; otherwise the manifest publication's error.
    fn release_file(&mut self, temporary: &Path) -> Result<(), StagingError> {
        self.release_files(std::slice::from_ref(&temporary.to_path_buf()))
    }

    /// Removes the registrations of `temporaries`, each of which publication
    /// has already moved to its destination, with one manifest snapshot per
    /// Mod Root. The batch counterpart of [`Self::release_file`], for the
    /// same reason [`Self::stage_archive_files`] exists.
    ///
    /// Until it runs, the moved names stay registered and absent, which is
    /// the state a crash between a publication and its release always left.
    ///
    /// # Errors
    /// [`StagingError::Invalid`] when a temporary still exists or is not
    /// registered; otherwise a manifest publication's error. A root whose
    /// snapshot was published before the failure keeps that release; every
    /// other name stays registered.
    fn release_files(&mut self, temporaries: &[PathBuf]) -> Result<(), StagingError> {
        let wanted: std::collections::BTreeSet<&Path> =
            temporaries.iter().map(PathBuf::as_path).collect();
        let leaves = |root: &Path, artifact: &Artifact| {
            !artifact.directory && wanted.contains(artifact_path(root, artifact).as_path())
        };
        // Every name is found, and its file proven moved, before any snapshot
        // changes: a refused batch must leave ownership exactly as it was.
        let mut found = 0;
        for (root, area) in &self.areas {
            for artifact in area
                .artifacts
                .iter()
                .filter(|artifact| leaves(root, artifact))
            {
                if inspect(&artifact_path(root, artifact))?.is_some() {
                    return Err(StagingError::Invalid(
                        "A durable temporary file must be moved before releasing ownership."
                            .to_owned(),
                    ));
                }
                found += 1;
            }
        }
        if found != wanted.len() {
            return Err(StagingError::Invalid(
                "The durable temporary file is not registered.".to_owned(),
            ));
        }
        for (root, area) in &mut self.areas {
            let retained: Vec<Artifact> = area
                .artifacts
                .iter()
                .filter(|artifact| !leaves(root, artifact))
                .cloned()
                .collect();
            if retained.len() == area.artifacts.len() {
                continue;
            }
            publish_manifest(root, &self.run_id, &area.child, &retained)?;
            area.artifacts = retained;
            area.release_unneeded_parent_pins(root);
        }
        Ok(())
    }

    /// Deletes a staged file that will not be published and releases its
    /// registration, so a failed or unchanged attempt leaves neither its
    /// empty sibling nor its manifest record for the rest of the run.
    ///
    /// The file is deleted through a handle that proves it is still the
    /// ordinary single-link file staging created; a file already gone is
    /// only released. Deleting before releasing keeps the protocol's rule:
    /// a crash between the two leaves a registered, absent name, which
    /// cleanup and recovery skip.
    ///
    /// # Errors
    /// The deletion or the release failed. The registration then stays, so
    /// Safety Cleanup or a later recovery removes whatever remains.
    fn abandon_file(&mut self, temporary: &Path) -> Result<(), StagingError> {
        if inspect(temporary)?.is_some() {
            let file = open_temporary_file(temporary)?;
            delete_by_handle(&file).map_err(StagingError::io("Remove", temporary))?;
            // Closing the handle is what deletes the file, and the release
            // below requires it gone.
            drop(file);
        }
        self.release_file(temporary)
    }

    /// Removes every registered entry that is still present, in reverse
    /// registration order, attempting all of them despite failures.
    ///
    /// Directories are removed nonrecursively, so unregistered contents
    /// survive. The manifest is not rewritten: entries this pass could not
    /// remove stay owned for a later recovery. Locks stay held until drop.
    fn cleanup_artifacts(&mut self) -> Vec<RunFailure> {
        let mut failures = Vec::new();
        for (root, area) in &mut self.areas {
            if area.child.is_empty() {
                continue;
            }
            // Durable registrations predate creation, so they also cover native
            // write failures before a receipt could be returned.
            for artifact in area.artifacts.iter().rev() {
                let affected = artifact_path(root, artifact);
                let removed = remove_artifact(&affected, artifact, || {
                    // The run child pins Archive staging parents until their
                    // file removals end.
                    if !artifact.root_relative && artifact.relative == area.child {
                        area.child_pin = None;
                    }
                });
                if let Err(error) = removed {
                    failures.push(
                        RunFailure::new(
                            RunFailureCode::TemporaryArtifactCleanupFailed,
                            RunPhase::SafetyCleanup,
                            error.to_string(),
                        )
                        .with_path(affected),
                    );
                }
            }
        }
        failures
    }

    /// Claims the root's reserved directory and publishes its run child,
    /// before any staged bytes exist.
    ///
    /// Only a directory this call creates is claimed: an existing one, even
    /// empty, is never adopted. If bootstrap fails before its first manifest
    /// is published, everything this call created is removed again, so the
    /// failure does not block later runs on this Mod Root. An interruption
    /// in that window leaves only control files, and no Asset has been
    /// touched; recovery then reports the missing manifest.
    fn prepare_area(&mut self, root: &Path) -> Result<(), StagingError> {
        // The manifest grammar admits 1-128 ASCII letters, digits or hyphens.
        // A caller-supplied Run ID is checked, so a malformed one can never
        // produce staging recovery would reject.
        let valid_run_id = (1..=128).contains(&self.run_id.len())
            && self
                .run_id
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-');
        if !valid_run_id {
            return Err(StagingError::Invalid(format!(
                "The Run ID `{}` cannot name staging.",
                self.run_id
            )));
        }
        let mut inserted_prepared_root = false;
        if !self.prepared_roots.contains_key(root) {
            if let Some(failure) = self.prepare_root(root, &CancellationToken::new()) {
                return Err(StagingError::Ownership {
                    code: failure.code,
                    path: failure.path.clone(),
                    detail: failure.detail,
                });
            }
            inserted_prepared_root = !self.areas.contains_key(root);
        }
        let staging = root.join(STAGING_DIRECTORY);
        // How many pins and locks this registry held before it created the
        // reserved directory, so a failed bootstrap can give back its own.
        let mut created = None;
        if !self.areas.contains_key(root) {
            let held = (self.pins.len(), self.locks.len());
            if let Err(error) = std::fs::create_dir(&staging) {
                if inserted_prepared_root {
                    self.prepared_roots.remove(root);
                }
                return Err(if error.kind() == io::ErrorKind::AlreadyExists {
                    StagingError::Invalid(
                        "The reserved staging area appeared during initialization.".to_owned(),
                    )
                } else {
                    StagingError::io("Create", &staging)(error)
                });
            }
            let claimed = pin_directory(&staging).and_then(|staging_pin| {
                claim_lock(&staging.join(OWNER_LOCK), OwnerLock::create)
                    .map(|lock| (staging_pin, lock))
            });
            let (staging_pin, lock) = match claimed {
                Ok(claimed) => claimed,
                Err(error) => {
                    // A lock this call failed to claim may not be its own,
                    // so only the directory is removed, and only if empty.
                    remove_bootstrap(&staging, &[]);
                    if inserted_prepared_root {
                        self.prepared_roots.remove(root);
                    }
                    return Err(error);
                }
            };
            self.pins.push(staging_pin);
            self.locks.push(lock);
            self.areas.insert(root.to_path_buf(), Area::default());
            created = Some(held);
        }
        let area = self.areas.get_mut(root).expect("the area was just claimed");
        if !area.child.is_empty() && !area.ready {
            return Err(StagingError::Invalid(
                "The staging area initialization did not complete.".to_owned(),
            ));
        }
        if area.child.is_empty() {
            let run_id = &self.run_id;
            let initial = nonce().and_then(|nonce| {
                let child = format!("run-{run_id}-{nonce}");
                let artifacts = vec![Artifact {
                    relative: child.clone(),
                    directory: true,
                    root_relative: false,
                }];
                // Bootstrap may leave only controls if interrupted here; no
                // Asset bytes exist yet.
                publish_manifest(root, run_id, &child, &artifacts)?;
                Ok((child, artifacts))
            });
            match initial {
                Ok((child, artifacts)) => {
                    area.child = child;
                    area.artifacts = artifacts;
                }
                Err(error) => {
                    if let Some((pins, locks)) = created {
                        // No manifest names anything yet, so nothing else can
                        // exist: drop this call's pins and lock, which deny
                        // the deletions, then remove what it created. A
                        // collision found a scratch file this call did not
                        // write, which stays.
                        self.areas.remove(root);
                        self.locks.truncate(locks);
                        self.pins.truncate(pins);
                        if inserted_prepared_root {
                            self.prepared_roots.remove(root);
                        }
                        if matches!(error, StagingError::Collision(_)) {
                            remove_bootstrap(&staging, &[OWNER_LOCK]);
                        } else {
                            remove_bootstrap(&staging, &[MANIFEST_SCRATCH, OWNER_LOCK]);
                        }
                    }
                    return Err(error);
                }
            }
        }
        if !area.ready {
            let child = staging.join(&area.child);
            std::fs::create_dir(&child).map_err(StagingError::io("Create", &child))?;
            area.child_pin = Some(pin_directory(&child)?);
            area.ready = true;
        }
        Ok(())
    }

    /// Publishes the registrations of `relatives` in one snapshot, then
    /// creates each file exclusively, returning their paths in order.
    ///
    /// A name rejected by `CREATE_NEW` was never acquired, so its registration
    /// is withdrawn again; the colliding entry is never deleted. The names
    /// after it in the batch have not been created either, so they are
    /// withdrawn with it. The files created before it stay registered, for
    /// Safety Cleanup to remove.
    fn create_registered_files(
        &mut self,
        root: &Path,
        relatives: Vec<String>,
        root_relative: bool,
    ) -> Result<Vec<PathBuf>, StagingError> {
        let area = self
            .areas
            .get_mut(root)
            .expect("prepare_area claimed the area");
        let first = area.artifacts.len();
        let mut registered = area.artifacts.clone();
        registered.extend(relatives.into_iter().map(|relative| Artifact {
            relative,
            directory: false,
            root_relative,
        }));
        publish_manifest(root, &self.run_id, &area.child, &registered)?;
        area.artifacts = registered;
        let mut paths = Vec::with_capacity(area.artifacts.len() - first);
        for index in first..area.artifacts.len() {
            let path = artifact_path(root, &area.artifacts[index]);
            match write_new_file(&path, b"") {
                Ok(()) => paths.push(path),
                Err(collision @ StagingError::Collision(_)) => {
                    area.artifacts.truncate(index);
                    if let Err(error) =
                        publish_manifest(root, &self.run_id, &area.child, &area.artifacts)
                    {
                        // An unregistered conflict control makes future recovery
                        // preserve the whole tree when the release could not be
                        // published. A failure to write it changes nothing: the
                        // publication error is what the caller must see.
                        let _ = write_new_file(
                            &root.join(STAGING_DIRECTORY).join(CONFLICT_CONTROL),
                            b"A staged name collided before creation.\n",
                        );
                        return Err(error);
                    }
                    return Err(collision);
                }
                // The registration stays: a failure after creation keeps the
                // file, and the names after it are registered and absent,
                // which cleanup and recovery skip.
                Err(error) => return Err(error),
            }
        }
        Ok(paths)
    }
}

/// Owns the durable staged temporary paths of one run.
///
/// Producers stage files through [`PublicationReceipt`]s backed by the run's
/// durable staging manifest, and either publish or abandon them. Dropping the
/// registry releases its OS handles without cleaning up: callers must perform
/// Safety Cleanup explicitly.
#[derive(Debug)]
pub(crate) struct TemporaryArtifactRegistry {
    inner: Arc<Mutex<Inner>>,
}

impl TemporaryArtifactRegistry {
    /// An empty registry whose staging names derive from `run_id`.
    pub(crate) fn new(run_id: RunId) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner::new(run_id))),
        }
    }

    /// Prepares a canonical Mod Root during Apply Preparing, recovering its
    /// leftover staging, and keeps it pinned.
    ///
    /// Absent staging is not created. Leftover staging from a crashed run is
    /// recovered, and the run keeps its lock. The returned failure names the
    /// affected path: `StagingActive` while another process owns it,
    /// `StagingOwnershipUnverified` when ownership cannot be proven (which
    /// deletes nothing), and `StagingRecoveryFailed` when a removal fails
    /// after deletion began (leaving remaining entries owned). An entry whose
    /// parent changed during deletion is still `StagingOwnershipUnverified`.
    /// Cancellation stops preparation without a failure.
    ///
    /// # Errors
    /// [`StagingError::Invalid`] after Safety Cleanup closed registration.
    pub(crate) fn prepare_root(
        &mut self,
        mod_root: &Path,
        stop: &CancellationToken,
    ) -> Result<Option<RunFailure>, StagingError> {
        let mut inner = self.open()?;
        Ok(inner.prepare_root(mod_root, stop))
    }

    /// Captures an Asset destination before its original bytes are loaded,
    /// without touching the disk. A later stage or publish rejects a changed
    /// parent or leaf.
    ///
    /// # Errors
    /// Invalid confinement, a linked or ambiguous path, an identity lookup
    /// failure, or closed registration.
    pub(crate) fn capture_publication_target(
        &self,
        mod_root: &Path,
        destination: &Path,
    ) -> Result<PublicationTarget, StagingError> {
        let inner = self.open()?;
        let root = inner.resolve_root(mod_root)?;
        let pinned = publication::pin_destination_under_root(&inner, &root, destination)?;
        let leaf = publication::destination_snapshot(destination)?;
        let parent = pinned.parent;
        drop(pinned);
        Ok(PublicationTarget {
            root,
            destination: destination.to_path_buf(),
            parent,
            leaf,
        })
    }

    /// Stages a durable Asset sibling for a captured destination.
    ///
    /// # Errors
    /// The destination's parent or leaf changed since capture, staging
    /// ownership cannot be established, or registration is closed.
    pub(crate) fn stage_file_for_publication(
        &mut self,
        target: PublicationTarget,
    ) -> Result<PublicationReceipt, StagingError> {
        let mut inner = self.open()?;
        let path = inner.stage_file(&target)?;
        Ok(PublicationReceipt::for_asset(
            Arc::downgrade(&self.inner),
            target,
            path,
        ))
    }

    /// Captures and stages an Asset sibling in one step, for producers that
    /// already hold their input; the receipt still detects a replaced leaf.
    ///
    /// # Errors
    /// As for [`Self::capture_publication_target`] and
    /// [`Self::stage_file_for_publication`].
    #[cfg(test)]
    pub(crate) fn capture_and_stage_file(
        &mut self,
        mod_root: &Path,
        destination: &Path,
    ) -> Result<PublicationReceipt, StagingError> {
        let target = self.capture_publication_target(mod_root, destination)?;
        self.stage_file_for_publication(target)
    }

    /// Stages a durable Archive file whose destination is chosen at
    /// publication. The caller keeps any Archive-specific parent pins.
    ///
    /// # Errors
    /// Invalid ownership or confinement, an unavailable lock, an I/O failure,
    /// or closed registration.
    pub(crate) fn stage_archive_file_for_publication(
        &mut self,
        mod_root: &Path,
    ) -> Result<PublicationReceipt, StagingError> {
        let mut inner = self.open()?;
        let root = inner.resolve_root(mod_root)?;
        let path = inner
            .stage_archive_files(&root, 1)?
            .pop()
            .expect("one file was staged");
        Ok(PublicationReceipt::for_archive(
            Arc::downgrade(&self.inner),
            root,
            path,
        ))
    }

    /// Stages `count` durable Archive files with one ownership snapshot,
    /// returning one receipt each, in creation order. Their destinations are
    /// chosen at publication, as for
    /// [`Self::stage_archive_file_for_publication`].
    ///
    /// Use it for an Archive's entries: staging them one call at a time
    /// rewrites the growing ownership manifest once per entry. A `count` of
    /// zero touches nothing.
    ///
    /// # Errors
    /// As for [`Self::stage_archive_file_for_publication`]; the manifest's
    /// format limit is checked before any file is created. Files created before
    /// a failure stay owned, for Safety Cleanup.
    pub(crate) fn stage_archive_files_for_publication(
        &mut self,
        mod_root: &Path,
        count: usize,
    ) -> Result<Vec<PublicationReceipt>, StagingError> {
        let mut inner = self.open()?;
        if !mod_root.is_absolute() {
            return Err(StagingError::Invalid(
                "A Mod Root must be absolute.".to_owned(),
            ));
        }
        if count == 0 {
            return Ok(Vec::new());
        }
        let root = inner.resolve_root(mod_root)?;
        let paths = inner.stage_archive_files(&root, count)?;
        Ok(paths
            .into_iter()
            .map(|path| {
                PublicationReceipt::for_archive(Arc::downgrade(&self.inner), root.clone(), path)
            })
            .collect())
    }

    /// Releases, in one ownership snapshot per Mod Root, every temporary name
    /// whose file [`PublicationReceipt::publish_deferring_release`] has moved
    /// to its destination. With nothing deferred it does nothing.
    ///
    /// # Errors
    /// The release failed and the names stay owned, absent, for a later call
    /// or a later recovery. Like a single publication's failed release, this
    /// belongs to the run's Temporary Ownership scope: the destinations are
    /// already Committed Mutations, and the next staging operation would go
    /// through the same snapshot path that just failed, so the caller must
    /// treat it as unsafe to continue. Also an error once Safety Cleanup has
    /// closed registration.
    pub(crate) fn release_published(&mut self) -> Result<(), StagingError> {
        let mut inner = self.open()?;
        if inner.unreleased.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut inner.unreleased);
        let released = inner.release_files(&pending);
        if released.is_err() {
            inner.unreleased = pending;
        }
        released
    }

    /// Removes the remaining durable staged paths once, collecting every
    /// failure. Later calls return none.
    pub(crate) fn cleanup(&mut self) -> Vec<RunFailure> {
        let mut inner = lock(&self.inner);
        if inner.cleaned {
            return Vec::new();
        }
        // Close ownership before touching the disk, so no second pass can
        // retry a failed deletion.
        inner.cleaned = true;
        inner.cleanup_artifacts()
    }

    /// Locks the state, refusing once Safety Cleanup has started.
    fn open(&self) -> Result<MutexGuard<'_, Inner>, StagingError> {
        let inner = lock(&self.inner);
        if inner.cleaned {
            return Err(StagingError::Invalid(
                "Temporary artifact registration is closed.".to_owned(),
            ));
        }
        Ok(inner)
    }
}

/// Locks a mutex, recovering the data if a panicking holder poisoned it.
fn lock(mutex: &Mutex<Inner>) -> MutexGuard<'_, Inner> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Removes what a failed bootstrap created before its first manifest:
/// each of `controls` inside `staging`, only while it is still an ordinary
/// single-link file, then the reserved directory itself, nonrecursively.
///
/// Best effort, because the bootstrap failure is what the caller reports.
/// Nothing but bootstrap's own control files can be in a directory this run
/// created moments ago; if anything else is, the directory removal fails and
/// leaves it, and the next run's recovery reports what it finds.
fn remove_bootstrap(staging: &Path, controls: &[&str]) {
    for control in controls {
        // An absent control, such as a scratch file that was never
        // written, is the usual case; an unexpected entry is left alone.
        if let Ok(file) = open_temporary_file(&staging.join(control)) {
            // A failed delete leaves the file, and the directory with it.
            let _ = delete_by_handle(&file);
        }
    }
    // Nonrecursive: it fails, and keeps everything, unless empty.
    let _ = std::fs::remove_dir(staging);
}

/// Removes one present registered entry, checking its parent and type first.
/// `before_directory` runs just before a directory's removal.
fn remove_artifact(
    affected: &Path,
    artifact: &Artifact,
    before_directory: impl FnOnce(),
) -> Result<(), StagingError> {
    let parent = affected.parent().unwrap_or(affected);
    let resolved = weakly_canonical(parent).map_err(StagingError::lookup("Resolve", parent))?;
    if resolved != parent {
        return Err(StagingError::unverified(
            affected,
            "A staging artifact parent changed during cleanup.",
        ));
    }
    let Some(metadata) = inspect(affected)? else {
        return Ok(());
    };
    if metadata.is_dir() != artifact.directory {
        return Err(StagingError::unverified(
            affected,
            "A staging artifact changed its recorded type.",
        ));
    }
    if artifact.directory {
        before_directory();
        // Nonrecursive: any unregistered contents are preserved.
        std::fs::remove_dir(affected).map_err(StagingError::io("Remove", affected))
    } else {
        let file = open_temporary_file(affected)?;
        delete_by_handle(&file).map_err(StagingError::io("Remove", affected))
    }
}

/// The full path of a manifest record, in the namespace its kind selects.
fn artifact_path(root: &Path, artifact: &Artifact) -> PathBuf {
    let base = if artifact.root_relative {
        root.to_path_buf()
    } else {
        root.join(STAGING_DIRECTORY)
    };
    base.join(artifact.relative.replace('/', "\\"))
}

/// The closed sibling namespace of each canonical Asset output extension.
fn staging_prefix(extension: &str) -> Option<&'static str> {
    match extension {
        ".dds" => Some(".cao-staging-texture-"),
        ".hkx" => Some(".cao-staging-animation-"),
        ".nif" | ".btr" | ".bto" => Some(".cao-staging-mesh-"),
        _ => None,
    }
}

/// Reserves the `.cao-staging` namespace, case-insensitively and for any suffix.
///
/// Discovery skips the whole namespace: stale or unverified temporary material
/// must never become optimization input.
pub fn is_staging_name(name: &std::ffi::OsStr) -> bool {
    name.to_string_lossy()
        .to_ascii_lowercase()
        .starts_with(".cao-staging")
}

/// Whether any component of `path` is in the reserved namespace.
pub(crate) fn has_staging_component(path: &Path) -> bool {
    path.components()
        .any(|component| is_staging_name(component.as_os_str()))
}

/// 32 unpredictable lowercase hexadecimal characters.
fn nonce() -> Result<String, StagingError> {
    let bytes = random_nonce().map_err(|source| StagingError::Io {
        context: "Generate a staging nonce for",
        path: PathBuf::new(),
        source,
    })?;
    let mut text = String::with_capacity(32);
    for byte in bytes {
        // Writing into a String cannot fail.
        let _ = write!(text, "{byte:02x}");
    }
    Ok(text)
}

/// Protocol paths are generic UTF-8, independent of the ANSI code page.
fn generic(path: &Path) -> Result<String, StagingError> {
    generic_utf8(path).map_err(StagingError::io("Encode", path))
}

/// Quotes a manifest string field: `"` and `\` are escaped with `\`, and the
/// result is wrapped in double quotes.
fn quoted(text: &str) -> String {
    let mut result = String::with_capacity(text.len() + 2);
    result.push('"');
    for character in text.chars() {
        if character == '"' || character == '\\' {
            result.push('\\');
        }
        result.push(character);
    }
    result.push('"');
    result
}

/// Publishes a complete v3 snapshot: writes and flushes the fixed scratch
/// file exclusively, then replaces the manifest with it on the same volume.
fn publish_manifest(
    root: &Path,
    run_id: &str,
    child: &str,
    artifacts: &[Artifact],
) -> Result<(), StagingError> {
    let staging = root.join(STAGING_DIRECTORY);
    let mut text = format!(
        "CAO-STAGING 3\n{}\n{} {}\n{}\n",
        quoted(&generic(root)?),
        quoted(run_id),
        quoted(child),
        artifacts.len()
    );
    for artifact in artifacts {
        let kind = if artifact.root_relative {
            'S'
        } else if artifact.directory {
            'D'
        } else {
            'F'
        };
        text.push(kind);
        text.push(' ');
        text.push_str(&quoted(&artifact.relative));
        text.push('\n');
    }
    if text.len() > MANIFEST_BYTE_LIMIT || artifacts.len() > REGISTRATION_LIMIT {
        return Err(StagingError::Invalid(
            "The staging ownership manifest exceeds its format limit.".to_owned(),
        ));
    }
    let scratch = staging.join(MANIFEST_SCRATCH);
    let manifest = staging.join(MANIFEST);
    #[cfg(test)]
    MANIFEST_PUBLICATIONS.with(|count| count.set(count.get() + 1));
    write_new_file(&scratch, text.as_bytes())?;
    move_file_write_through(&scratch, &manifest).map_err(StagingError::io("Publish", &manifest))
}

#[cfg(test)]
thread_local! {
    /// How many snapshots this thread has tried to publish, so a unit test
    /// can pin what a batch costs. A registry lives on one thread, its Run
    /// Worker, so a thread-local count is that registry's own.
    static MANIFEST_PUBLICATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many `read_dir(mod_root)` recovery scans this thread has run.
    static RECOVERY_SCANS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many Win32 `canonical(mod_root)` calls `resolve_root` made on cache misses.
    static ROOT_CANONICALIZATIONS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    /// How many directory handles `pin_directory` opened on this thread.
    static DIRECTORY_PINS: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

/// Creates `path` exclusively, never truncating, and flushes `bytes` before
/// returning. A failure after creation keeps the file.
fn write_new_file(path: &Path, bytes: &[u8]) -> Result<(), StagingError> {
    const ERROR_FILE_EXISTS: i32 = 80;
    const ERROR_ALREADY_EXISTS: i32 = 183;
    let mut file = Open::new(Access::WRITE, Share::NONE)
        .create_new()
        .open(path)
        .map_err(|error| match error.raw_os_error() {
            Some(ERROR_FILE_EXISTS | ERROR_ALREADY_EXISTS) => {
                StagingError::Collision(path.to_path_buf())
            }
            _ => StagingError::io("Create", path)(error),
        })?;
    file.write_all(bytes)
        .and_then(|()| file.sync_all())
        .map_err(StagingError::io("Write", path))
}

/// Claims `owner.lock` with `claim`, classifying a held lock as active staging.
fn claim_lock(
    path: &Path,
    claim: fn(&Path) -> Result<OwnerLock, OwnerLockError>,
) -> Result<OwnerLock, StagingError> {
    claim(path).map_err(|error| {
        let code = if matches!(error, OwnerLockError::Active(_)) {
            RunFailureCode::StagingActive
        } else {
            RunFailureCode::StagingOwnershipUnverified
        };
        let detail = match &error {
            OwnerLockError::Active(source) | OwnerLockError::Open(source) => {
                format!("{error}: {source}.")
            }
            OwnerLockError::NotOrdinary => format!("{error}."),
        };
        StagingError::Ownership {
            code,
            path: path.to_path_buf(),
            detail,
        }
    })
}

/// Opens an ordinary directory so Windows denies its rename and deletion
/// while the handle lives.
pub(crate) fn pin_directory(path: &Path) -> Result<File, StagingError> {
    #[cfg(test)]
    DIRECTORY_PINS.with(|count| count.set(count.get() + 1));
    let pin = Open::new(
        Access::LIST_DIRECTORY | Access::READ_ATTRIBUTES,
        Share::READ | Share::WRITE,
    )
    .directory()
    .open(path)
    .map_err(StagingError::io("Pin", path))?;
    let facts = FileFacts::of(&pin).map_err(StagingError::io("Inspect", path))?;
    if !facts.is_directory() || facts.is_reparse_point() {
        return Err(StagingError::unverified(
            path,
            "The opened staging entry does not match its expected identity type.",
        ));
    }
    Ok(pin)
}

/// Opens a single-link temporary file with delete access, pinning that
/// identity so deletion can never reach a replacement at its name.
fn open_temporary_file(path: &Path) -> Result<File, StagingError> {
    let file = Open::new(Access::DELETE | Access::READ_ATTRIBUTES, Share::READ)
        .open(path)
        .map_err(StagingError::io("Open", path))?;
    let facts = FileFacts::of(&file).map_err(StagingError::io("Inspect", path))?;
    if !facts.is_ordinary_file() || facts.link_count() != 1 {
        return Err(StagingError::unverified(
            path,
            "The opened staging entry does not match its expected identity type.",
        ));
    }
    Ok(file)
}

/// Inspects an entry without following links: `None` when absent, and an
/// unverified-ownership error for any link, reparse point, unsupported type
/// or hard-linked file.
fn inspect(path: &Path) -> Result<Option<Metadata>, StagingError> {
    let metadata = match std::fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(StagingError::io("Inspect", path)(error)),
    };
    if metadata.file_type().is_symlink() || is_reparse_point(&metadata) {
        return Err(StagingError::unverified(
            path,
            "Staging contains a linked entry or reparse point.",
        ));
    }
    if !metadata.is_dir() && !metadata.is_file() {
        return Err(StagingError::unverified(
            path,
            "Staging contains an unsupported entry type.",
        ));
    }
    if metadata.is_file() {
        let file = Open::new(
            Access::READ_ATTRIBUTES,
            Share::READ | Share::WRITE | Share::DELETE,
        )
        .open(path)
        .map_err(StagingError::io("Inspect", path))?;
        let facts = FileFacts::of(&file).map_err(StagingError::io("Inspect", path))?;
        if facts.link_count() != 1 {
            return Err(StagingError::unverified(
                path,
                "Staging contains a hard-linked file.",
            ));
        }
    }
    Ok(Some(metadata))
}

/// Pins each ordinary directory from the pinned Mod Root down to `parent`.
///
/// Returns `false` when a component is absent. Holding every ancestor denies
/// Windows renames and junction substitution while later names are opened.
fn pin_parent_directories(
    root: &Path,
    parent: &Path,
    pins: &mut BTreeMap<PathBuf, File>,
) -> Result<bool, StagingError> {
    let Ok(relative) = parent.strip_prefix(root) else {
        return Err(StagingError::unverified(
            parent,
            "A staging artifact parent left its Mod Root.",
        ));
    };
    let mut current = root.to_path_buf();
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(StagingError::unverified(
                parent,
                "A staging artifact parent contains traversal.",
            ));
        };
        current.push(name);
        // The root and each previous component are still pinned while this
        // name is opened.
        if pins.contains_key(&current) {
            continue;
        }
        match inspect(&current)? {
            None => return Ok(false),
            Some(metadata) if !metadata.is_dir() => {
                return Err(StagingError::unverified(
                    &current,
                    "A staging artifact parent is not an ordinary directory.",
                ));
            }
            Some(_) => {}
        }
        pins.insert(current.clone(), pin_directory(&current)?);
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::test_support::{ScratchRoot, directory_pins, renaming_denied};
    use super::*;
    use crate::run::create_run_id;

    /// The snapshots this thread has published so far.
    fn published() -> usize {
        MANIFEST_PUBLICATIONS.with(std::cell::Cell::get)
    }

    /// How many Mod Root recovery directory scans this thread has run so far.
    fn recovery_scans() -> usize {
        RECOVERY_SCANS.with(std::cell::Cell::get)
    }

    /// How many Win32 Mod Root canonicalizations `resolve_root` ran so far.
    fn root_canonicalizations() -> usize {
        ROOT_CANONICALIZATIONS.with(std::cell::Cell::get)
    }

    /// The point of the batch calls: what an Archive's entries cost in
    /// ownership snapshots does not depend on how many entries there are.
    /// One at a time, 200 entries would publish 200 snapshots to register
    /// and 200 to release, each rewriting every record before it.
    #[test]
    fn a_batch_costs_one_snapshot_to_register_and_one_to_release() {
        const ENTRIES: usize = 200;
        // Declared first so it is dropped last, after the registry's pins.
        let root = ScratchRoot::new("staging-batch-snapshots");
        let mut registry = TemporaryArtifactRegistry::new(create_run_id());
        // Claims the area, whose bootstrap publishes snapshots of its own.
        let earlier = registry.stage_archive_file_for_publication(&root).unwrap();
        let earlier_path = earlier.path().unwrap().to_path_buf();

        let before = published();
        let receipts = registry
            .stage_archive_files_for_publication(&root, ENTRIES)
            .unwrap();
        assert_eq!(published() - before, 1);
        assert_eq!(receipts.len(), ENTRIES);
        assert!(
            receipts
                .iter()
                .all(|receipt| receipt.path().unwrap().is_file())
        );

        // Publication moves each staged file to its destination; deferred
        // release avoids rewriting the manifest on every file.
        let before = published();
        for (index, receipt) in receipts.into_iter().enumerate() {
            receipt
                .publish_deferring_release(
                    &root.join(format!("entry-{index}")),
                    PublicationPolicy::NoReplace,
                )
                .unwrap();
        }
        assert_eq!(published() - before, 0);

        let before = published();
        registry.release_published().unwrap();
        assert_eq!(published() - before, 1);

        // Only the run child and the file staged earlier are still owned.
        assert_eq!(lock(&registry.inner).areas[root.path()].artifacts.len(), 2);
        assert!(earlier_path.is_file());
        drop(earlier);
        assert!(registry.cleanup().is_empty());
        assert!(!earlier_path.exists());
    }

    /// Releasing a name whose file is still in staging would orphan it, and
    /// releasing a name that was never registered is a caller's mistake. A
    /// refused batch publishes nothing and releases nothing.
    #[test]
    fn a_batch_release_refuses_an_unmoved_or_unregistered_name() {
        let root = ScratchRoot::new("staging-batch-refusals");
        let mut registry = TemporaryArtifactRegistry::new(create_run_id());
        let receipts = registry
            .stage_archive_files_for_publication(&root, 2)
            .unwrap();
        let files: Vec<PathBuf> = receipts
            .iter()
            .map(|receipt| receipt.path().unwrap().to_path_buf())
            .collect();
        std::fs::rename(&files[0], root.join("entry-0")).unwrap();

        let before = published();
        // The second file was never moved.
        assert!(matches!(
            lock(&registry.inner).release_files(&files),
            Err(StagingError::Invalid(_))
        ));
        let stranger = root.join(STAGING_DIRECTORY).join("never-registered");
        assert!(matches!(
            lock(&registry.inner).release_files(&[files[0].clone(), stranger]),
            Err(StagingError::Invalid(_))
        ));

        // Neither refusal published a snapshot: the run child and both files
        // are still registered, the moved one included.
        assert_eq!(published() - before, 0);
        assert_eq!(lock(&registry.inner).areas[root.path()].artifacts.len(), 3);
        drop(receipts);
        assert!(registry.cleanup().is_empty());
        assert!(!files[1].exists());
    }

    #[test]
    fn a_prepared_clean_root_is_cached_and_reused_without_redundant_recovery() {
        let root = ScratchRoot::new("prepared-root-cache");
        let mut registry = TemporaryArtifactRegistry::new(create_run_id());

        let scans_before = recovery_scans();
        let failure = registry
            .prepare_root(&root, &CancellationToken::new())
            .unwrap();
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(recovery_scans() - scans_before, 1);
        assert!(!root.join(STAGING_DIRECTORY).exists());
        assert!(renaming_denied(&root));
        {
            let inner = lock(&registry.inner);
            assert!(inner.prepared_roots.contains_key(root.path()));
            assert!(inner.pins.is_empty());
        }

        // Calling prepare_root again on the same root is idempotent.
        let scans_before = recovery_scans();
        let failure = registry
            .prepare_root(&root, &CancellationToken::new())
            .unwrap();
        assert!(failure.is_none(), "{failure:?}");
        assert_eq!(recovery_scans() - scans_before, 0);
        {
            let inner = lock(&registry.inner);
            assert_eq!(inner.prepared_roots.len(), 1);
            assert!(inner.pins.is_empty());
        }

        // Subsequent Archive staging reuses the cached root with zero extra
        // canonicalization, recovery scans, or duplicate root pins.
        let scans_before = recovery_scans();
        let canonicals_before = root_canonicalizations();
        let single = registry.stage_archive_file_for_publication(&root).unwrap();
        let batch = registry
            .stage_archive_files_for_publication(&root, 2)
            .unwrap();
        assert_eq!(recovery_scans() - scans_before, 0);
        assert_eq!(root_canonicalizations() - canonicals_before, 0);
        {
            let inner = lock(&registry.inner);
            assert_eq!(inner.prepared_roots.len(), 1);
            // Only the reserved-directory pin lives in `pins`; root_pin stays in `prepared_roots`.
            assert_eq!(inner.pins.len(), 1);
        }

        single.write_all(b"archive").unwrap();
        let published = single.publish(&root.join("entry.pex"), PublicationPolicy::NoReplace);
        assert_eq!(published.state, PublicationState::PublishedAndReleased);
        drop(batch);
        assert!(registry.cleanup().is_empty());
    }

    #[test]
    fn a_mid_run_staging_directory_on_a_prepared_root_fails_closed() {
        let root = ScratchRoot::new("prepared-root-mid-run-staging");
        let mut registry = TemporaryArtifactRegistry::new(create_run_id());
        let failure = registry
            .prepare_root(&root, &CancellationToken::new())
            .unwrap();
        assert!(failure.is_none(), "{failure:?}");

        // Another actor creates `.cao-staging` after Preparing verified the root clean.
        let staging = root.join(STAGING_DIRECTORY);
        std::fs::create_dir(&staging).unwrap();
        let foreign = staging.join("foreign.txt");
        std::fs::write(&foreign, b"do not adopt").unwrap();

        let archive_error = registry
            .stage_archive_file_for_publication(&root)
            .unwrap_err();
        assert!(!archive_error.is_lookup(), "{archive_error:?}");
        assert!(!staging.join(OWNER_LOCK).exists());
        assert!(!staging.join(MANIFEST).exists());
        assert_eq!(std::fs::read(&foreign).unwrap(), b"do not adopt");
        assert!(!lock(&registry.inner).areas.contains_key(root.path()));

        let asset_error = registry
            .capture_and_stage_file(&root, &root.join("texture.dds"))
            .unwrap_err();
        assert!(!asset_error.is_lookup(), "{asset_error:?}");
        assert!(!staging.join(OWNER_LOCK).exists());
        assert!(!staging.join(MANIFEST).exists());
        assert_eq!(std::fs::read(&foreign).unwrap(), b"do not adopt");
        assert!(!lock(&registry.inner).areas.contains_key(root.path()));
        assert!(
            lock(&registry.inner)
                .prepared_roots
                .contains_key(root.path())
        );
    }

    #[test]
    fn a_prepared_root_keeps_its_pin_when_bootstrap_rolls_back() {
        use std::os::windows::ffi::OsStringExt as _;
        let parent = ScratchRoot::new("prepared-root-bootstrap-rollback");
        let root = parent.join(std::ffi::OsString::from_wide(&[0x62, 0xD800]));
        std::fs::create_dir(&root).unwrap();
        let root = canonical(&root).unwrap();

        let mut registry = TemporaryArtifactRegistry::new(create_run_id());
        let failure = registry
            .prepare_root(&root, &CancellationToken::new())
            .unwrap();
        assert!(failure.is_none(), "{failure:?}");
        assert!(renaming_denied(&root));

        for attempt in ["first", "second"] {
            let error = registry
                .stage_archive_file_for_publication(&root)
                .expect_err("the manifest cannot encode a non-UTF-8 Mod Root");
            assert!(
                matches!(error, StagingError::Io { .. }),
                "{attempt}: {error:?}"
            );
            assert!(!root.join(STAGING_DIRECTORY).exists(), "{attempt}");
            assert!(
                renaming_denied(&root),
                "{attempt}: prepare_root pin must survive bootstrap rollback"
            );
            let inner = lock(&registry.inner);
            assert!(inner.prepared_roots.contains_key(&root), "{attempt}");
            assert!(!inner.areas.contains_key(&root), "{attempt}");
        }
        drop(registry);
        std::fs::remove_dir(&root).unwrap();
    }

    #[test]
    fn failed_asset_staging_releases_unneeded_parent_pins() {
        // Case A: manifest publication failure releases newly pinned parents
        // while keeping pins that protect other registered siblings.
        {
            let root = ScratchRoot::new("failed-stage-manifest-pins");
            let assets = root.join("assets");
            let keep = assets.join("keep");
            let failed = assets.join("failed");
            std::fs::create_dir_all(&keep).unwrap();
            std::fs::create_dir_all(&failed).unwrap();

            let mut registry = TemporaryArtifactRegistry::new(create_run_id());
            assert!(
                registry
                    .prepare_root(&root, &CancellationToken::new())
                    .unwrap()
                    .is_none()
            );
            let kept = registry
                .capture_and_stage_file(&root, &keep.join("first.dds"))
                .unwrap();

            // Block the next manifest snapshot so staging fails after pinning `failed`.
            let scratch = root.join(STAGING_DIRECTORY).join(MANIFEST_SCRATCH);
            std::fs::write(&scratch, b"block snapshot").unwrap();
            let target = registry
                .capture_publication_target(&root, &failed.join("second.dds"))
                .unwrap();
            let error = registry.stage_file_for_publication(target).unwrap_err();
            assert!(matches!(error, StagingError::Collision(_)), "{error:?}");

            assert!(
                !renaming_denied(&failed),
                "unneeded parent pin leaked after manifest failure"
            );
            assert!(
                renaming_denied(&keep),
                "live sibling parent pin must stay held"
            );
            assert!(
                renaming_denied(&assets),
                "shared ancestor pin must stay held for live sibling"
            );
            std::fs::remove_dir(&failed).unwrap();

            std::fs::remove_file(&scratch).unwrap();
            drop(kept);
            assert!(registry.cleanup().is_empty());
        }

        // Case B: parent identity mismatch between capture and stage releases
        // every newly pinned ancestor so the directories can be renamed/removed.
        {
            let root = ScratchRoot::new("failed-stage-parent-mismatch");
            let textures = root.join("textures");
            let nested = textures.join("nested");
            std::fs::create_dir_all(&nested).unwrap();

            let mut registry = TemporaryArtifactRegistry::new(create_run_id());
            assert!(
                registry
                    .prepare_root(&root, &CancellationToken::new())
                    .unwrap()
                    .is_none()
            );
            let target = registry
                .capture_publication_target(&root, &nested.join("converted.dds"))
                .unwrap();

            // Swap `nested` for a fresh ordinary directory with a new FileIdentity.
            std::fs::remove_dir(&nested).unwrap();
            std::fs::create_dir(&nested).unwrap();

            let error = registry.stage_file_for_publication(target).unwrap_err();
            assert!(
                matches!(&error, StagingError::Invalid(detail) if detail.contains("parent changed")),
                "{error:?}"
            );
            assert!(
                !renaming_denied(&nested),
                "mismatched parent pin must be released on failure"
            );
            assert!(
                !renaming_denied(&textures),
                "ancestor pin must be released when no sibling is registered"
            );
            if let Some(area) = lock(&registry.inner).areas.get(root.path()) {
                assert!(area.parent_pins.is_empty());
            }
            std::fs::remove_dir(&nested).unwrap();
            std::fs::remove_dir(&textures).unwrap();
            assert!(registry.cleanup().is_empty());
        }

        // Case C: an ineligible sibling extension fails before claiming `.cao-staging`.
        {
            let root = ScratchRoot::new("failed-stage-extension");
            let textures = root.join("textures");
            std::fs::create_dir_all(&textures).unwrap();

            let mut registry = TemporaryArtifactRegistry::new(create_run_id());
            assert!(
                registry
                    .prepare_root(&root, &CancellationToken::new())
                    .unwrap()
                    .is_none()
            );
            let target = registry
                .capture_publication_target(&root, &textures.join("plugin.esp"))
                .unwrap();
            let error = registry.stage_file_for_publication(target).unwrap_err();
            assert!(matches!(error, StagingError::Invalid(_)), "{error:?}");
            assert!(!root.join(STAGING_DIRECTORY).exists());
            assert!(!renaming_denied(&textures));
        }
    }

    #[test]
    fn asset_capture_and_staging_on_a_prepared_root_avoid_redundant_root_work() {
        let root = ScratchRoot::new("asset-single-pass");
        let textures = root.join("textures");
        let nested = textures.join("nested");
        std::fs::create_dir_all(&nested).unwrap();
        let root_asset = root.join("root.dds");
        let nested_asset = nested.join("nested.dds");
        std::fs::write(&root_asset, b"root-bytes").unwrap();
        std::fs::write(&nested_asset, b"nested-bytes").unwrap();

        let mut registry = TemporaryArtifactRegistry::new(create_run_id());
        assert!(
            registry
                .prepare_root(&root, &CancellationToken::new())
                .unwrap()
                .is_none()
        );

        let scans_before = recovery_scans();
        let canonicals_before = root_canonicalizations();

        let pins_before = directory_pins();
        let root_target = registry
            .capture_publication_target(&root, &root_asset)
            .unwrap();
        // Root-level capture on a prepared root reuses the cached root pin.
        assert_eq!(directory_pins() - pins_before, 0);
        let root_receipt = registry.stage_file_for_publication(root_target).unwrap();

        let pins_before = directory_pins();
        let nested_target = registry
            .capture_publication_target(&root, &nested_asset)
            .unwrap();
        // Only the 2 strict subdirectories (`textures`, `nested`) are pinned, not `root`.
        assert_eq!(directory_pins() - pins_before, 2);

        let pins_before = directory_pins();
        let nested_receipt = registry.stage_file_for_publication(nested_target).unwrap();
        // Single ancestor walk directly into `area.parent_pins` (2 pins, zero drop-and-repin).
        assert_eq!(directory_pins() - pins_before, 2);

        // Staging a second Asset in the same directory reuses `area.parent_pins` (0 pins).
        let second_asset = nested.join("second.dds");
        std::fs::write(&second_asset, b"second-bytes").unwrap();
        let second_target = registry
            .capture_publication_target(&root, &second_asset)
            .unwrap();
        let pins_before = directory_pins();
        let second_receipt = registry.stage_file_for_publication(second_target).unwrap();
        assert_eq!(directory_pins() - pins_before, 0);

        assert_eq!(recovery_scans() - scans_before, 0);
        assert_eq!(root_canonicalizations() - canonicals_before, 0);

        {
            let inner = lock(&registry.inner);
            let prepared = &inner.prepared_roots[root.path()];
            assert!(
                prepared.volume_guid.is_none(),
                "same-volume check on NTFS should use FileIdentity::same_volume without volume_guid_path"
            );
            let area = &inner.areas[root.path()];
            assert!(!area.parent_pins.contains_key(root.path()));
            assert!(area.parent_pins.contains_key(&textures));
            assert!(area.parent_pins.contains_key(&nested));
        }

        drop((root_receipt, nested_receipt, second_receipt));
        assert!(registry.cleanup().is_empty());
    }
}
