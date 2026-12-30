//! Temporary Ownership: the run's durable staging registry and staged
//! publication through one-use receipts.
//!
//! A producer captures its destination before loading the original bytes,
//! stages a durable sibling, writes it, and publishes it through a move-only
//! [`PublicationReceipt`]. Publication revalidates the destination, flushes
//! the staged bytes, renames them over the destination natively on the same
//! volume, and only then releases the temporary name from the ownership
//! manifest. Its [`PublicationResult`] carries the mutation fact either way.
//!
//! Only durable temporary paths created under Temporary Ownership are tracked.
//! Source Assets, committed destinations, backups and retained evidence are
//! never registered, so Safety Cleanup never deletes them.

use std::fs::File;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use cao_winfs::{
    Access, FileFacts, FileIdentity, Open, RenameMode, Share, canonical,
    compare_ordinal_ignore_case, rename_by_handle,
};

use crate::execution::MutationState;
use crate::run::staging::{StagingError, StagingScope, has_staging_component, pin_directory};
use crate::run::{CancellationToken, RunFailure, RunId};

/// The native rule for an occupied destination leaf.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationPolicy {
    /// Replace an existing destination file: Texture, Mesh and Animation
    /// output written back over the Asset it was made from.
    Replace,
    /// Fail when the destination is occupied, even after preflight: Archive
    /// entries, output Archives, Loading Plugins, and a Texture conversion,
    /// whose DDS output is a different file from its source.
    NoReplace,
}

/// How far one publication got. The states also describe its crash windows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublicationState {
    /// No destination mutation happened. Cleanup or a later recovery removes
    /// only the registered temporary path.
    NotPublished,
    /// The destination was committed, but the manifest snapshot releasing the
    /// temporary name failed. Ownership of that (now absent) name remains.
    PublishedStillOwned,
    /// The destination was committed and the temporary name released.
    PublishedAndReleased,
}

/// The outcome of one publication: its state and, unless it completed, why.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PublicationResult {
    pub state: PublicationState,
    /// Empty after a completed publication.
    pub error_detail: String,
}

impl PublicationResult {
    /// The destination's mutation fact: None when nothing was published, and
    /// Committed for both published states, even when the release failed.
    pub fn mutation(&self) -> MutationState {
        match self.state {
            PublicationState::NotPublished => MutationState::None,
            _ => MutationState::Committed,
        }
    }

    /// Whether no unknown disk state makes continuing the run dangerous.
    ///
    /// A release failure is unsafe: it belongs to the run's Temporary
    /// Ownership scope, not the output, and the next staging operation would
    /// go through the same snapshot path that just failed. A phase may be
    /// stricter than this verdict, never looser.
    pub fn safe_to_continue(&self) -> bool {
        self.state != PublicationState::PublishedStillOwned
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
    staging: StagingScope,
}

/// When a publication gives up its temporary name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Release {
    /// In its own manifest snapshot, straight after the destination commits.
    Now,
    /// Later, with every other deferred name, in one snapshot.
    Deferred,
}

/// What an Asset destination looked like before its producer loaded the
/// original bytes. Staging and publication reject a changed parent or leaf.
#[derive(Debug)]
#[must_use]
pub struct PublicationTarget {
    root: PathBuf,
    destination: PathBuf,
    parent: FileIdentity,
    leaf: Option<DestinationSnapshot>,
}

impl PublicationTarget {
    /// Whether a file already stood at the destination when it was captured.
    ///
    /// A producer whose output is a different file from its input, such as a
    /// Texture conversion, asks this before loading anything: publishing would
    /// replace a file the producer never read. A directory at the destination
    /// does not count; the capture leaves it for the native rename to refuse.
    pub fn is_occupied(&self) -> bool {
        self.leaf.is_some()
    }
}

/// One-use authority to publish a durable staged file while its registry lives.
///
/// A producer that will not publish calls [`Self::abandon`], which removes the
/// staged file and its registration at once; a publication that fails before
/// its rename does the same. Dropping an unpublished receipt leaves its
/// temporary path owned, so Safety Cleanup or a later recovery removes it.
#[derive(Debug)]
#[must_use = "an unpublished staged file is removed by Safety Cleanup"]
pub struct PublicationReceipt {
    owner: Weak<Mutex<Inner>>,
    root: PathBuf,
    temporary: PathBuf,
    /// Asset output is bound to the destination captured before staging.
    intended: Option<PathBuf>,
    staged_parent: Option<FileIdentity>,
    staged_leaf: Option<Option<DestinationSnapshot>>,
}

impl std::fmt::Debug for Inner {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Inner")
            .field("cleaned", &self.cleaned)
            .finish_non_exhaustive()
    }
}

impl PublicationReceipt {
    /// The writable staged path, while the owning registry is live.
    ///
    /// # Errors
    /// [`StagingError::Invalid`] after the registry has been dropped.
    pub fn path(&self) -> Result<&Path, StagingError> {
        if self.owner.strong_count() == 0 {
            return Err(StagingError::Invalid(
                "The publication receipt is no longer owned.".to_owned(),
            ));
        }
        Ok(&self.temporary)
    }

    /// Opens the staged file exclusively without following reparse points and
    /// verifies that it is an ordinary, single-link, empty file before any
    /// byte is written.
    pub(crate) fn open_for_write(&self) -> Result<File, StagingError> {
        let Some(owner) = self.owner.upgrade() else {
            return Err(StagingError::Invalid(
                "The Temporary Ownership scope ended.".to_owned(),
            ));
        };
        if lock(&owner).cleaned {
            return Err(StagingError::Invalid(
                "Temporary artifact registration is closed.".to_owned(),
            ));
        }
        let file = Open::new(Access::WRITE | Access::READ_ATTRIBUTES, Share::NONE)
            .open(&self.temporary)
            .map_err(StagingError::io("Open staged file", &self.temporary))?;
        let facts = FileFacts::of(&file).map_err(StagingError::io("Inspect", &self.temporary))?;
        if !facts.is_ordinary_file() || facts.link_count() != 1 || facts.size() != 0 {
            return Err(StagingError::Invalid(
                "Staged write requires an ordinary empty staged file.".to_owned(),
            ));
        }
        Ok(file)
    }

    /// Writes `bytes` into the staged file through an exclusive open and
    /// closes the handle before returning.
    pub(crate) fn write_all(&self, bytes: &[u8]) -> Result<(), StagingError> {
        let mut file = self.open_for_write()?;
        file.write_all(bytes)
            .map_err(StagingError::io("Write staged file", &self.temporary))?;
        drop(file);
        Ok(())
    }

    /// Streams bytes into the staged file through an exclusive, buffered
    /// handle, flushing only when `write` returns `Ok(())` and always closing
    /// the handle before returning or unwinding.
    pub(crate) fn write_buffered<E>(
        &self,
        write: impl FnOnce(&mut dyn Write) -> Result<(), E>,
    ) -> Result<Result<(), E>, StagingError> {
        /// Discards buffered bytes without flushing on `Err` or unwind while
        /// closing the underlying exclusive `File` handle immediately.
        struct DiscardOnDrop(Option<BufWriter<File>>);

        impl Drop for DiscardOnDrop {
            fn drop(&mut self) {
                if let Some(out) = self.0.take() {
                    let (file, _) = out.into_parts();
                    drop(file);
                }
            }
        }

        let file = self.open_for_write()?;
        let mut guard = DiscardOnDrop(Some(BufWriter::new(file)));
        match write(guard.0.as_mut().expect("buffered writer is present")) {
            Ok(()) => {
                let out = guard.0.take().expect("buffered writer is present");
                let file = out.into_inner().map_err(|error| {
                    let (io_error, out) = error.into_parts();
                    let (file, _) = out.into_parts();
                    drop(file);
                    StagingError::io("Flush staged file", &self.temporary)(io_error)
                })?;
                drop(file);
                Ok(Ok(()))
            }
            Err(error) => {
                drop(guard);
                Ok(Err(error))
            }
        }
    }

    /// Publishes the staged file at `destination` with `policy`, consuming
    /// the receipt whatever happens.
    ///
    /// It never fails outright: every error comes back as the state reached
    /// before it, so a Committed Mutation is never hidden. A dropped registry
    /// returns `NotPublished`. A `NotPublished` failure abandons the staged
    /// file, as [`Self::abandon`] does, since nothing can publish it later.
    pub fn publish(self, destination: &Path, policy: PublicationPolicy) -> PublicationResult {
        let Some(owner) = self.owner.upgrade() else {
            return PublicationResult {
                state: PublicationState::NotPublished,
                error_detail: "The Temporary Ownership scope ended.".to_owned(),
            };
        };
        let mut inner = lock(&owner);
        let mut state = PublicationState::NotPublished;
        match publish(
            &mut inner,
            &self,
            destination,
            policy,
            Release::Now,
            &mut state,
        ) {
            Ok(()) => PublicationResult {
                state: PublicationState::PublishedAndReleased,
                error_detail: String::new(),
            },
            Err(error) => PublicationResult {
                state,
                error_detail: error.to_string(),
            },
        }
    }

    /// Publishes like [`Self::publish`], but leaves the temporary name
    /// registered for [`TemporaryArtifactRegistry::release_published`] to
    /// release together with the others, consuming the receipt whatever
    /// happens.
    ///
    /// For a producer that publishes many staged files in a row, such as an
    /// Archive's entries: one release snapshot per file rewrites the whole
    /// manifest each time. Between this call and the release, the name is
    /// registered and absent, exactly as after a crash between a publication
    /// and its release, and recovery skips it the same way.
    ///
    /// `Ok` means the destination is a Committed Mutation.
    ///
    /// # Errors
    /// Nothing was published: every failure here precedes the destination
    /// mutation, because no release follows it. The staged file is then
    /// abandoned, as [`Self::abandon`] does.
    pub fn publish_deferring_release(
        self,
        destination: &Path,
        policy: PublicationPolicy,
    ) -> Result<(), StagingError> {
        let Some(owner) = self.owner.upgrade() else {
            return Err(StagingError::Invalid(
                "The Temporary Ownership scope ended.".to_owned(),
            ));
        };
        let mut inner = lock(&owner);
        let mut state = PublicationState::NotPublished;
        publish(
            &mut inner,
            &self,
            destination,
            policy,
            Release::Deferred,
            &mut state,
        )
    }

    /// Deletes the staged file without publishing it and releases its
    /// registration, consuming the receipt.
    ///
    /// For a producer whose attempt failed, or found nothing to change,
    /// after staging: without it the empty sibling would stay beside the
    /// user's Asset, and its record in the growing ownership manifest, until
    /// Safety Cleanup.
    ///
    /// # Errors
    /// The registry was dropped or closed, or the deletion or release
    /// failed. Whatever remains stays owned, so Safety Cleanup or a later
    /// recovery removes it; the caller need not stop for it.
    pub fn abandon(self) -> Result<(), StagingError> {
        let Some(owner) = self.owner.upgrade() else {
            return Err(StagingError::Invalid(
                "The Temporary Ownership scope ended.".to_owned(),
            ));
        };
        let mut inner = lock(&owner);
        if inner.cleaned {
            return Err(StagingError::Invalid(
                "Temporary artifact registration is closed.".to_owned(),
            ));
        }
        inner.staging.abandon_file(&self.temporary)
    }
}

/// Validates, flushes, publishes natively, then releases the temporary name
/// or, for [`Release::Deferred`], records it for a later joint release.
/// `state` records how far it got before any error. A failure before the
/// rename abandons the staged file.
fn publish(
    inner: &mut Inner,
    receipt: &PublicationReceipt,
    destination: &Path,
    policy: PublicationPolicy,
    release: Release,
    state: &mut PublicationState,
) -> Result<(), StagingError> {
    if inner.cleaned {
        return Err(StagingError::Invalid(
            "The publication receipt is no longer owned.".to_owned(),
        ));
    }
    if let Some(intended) = &receipt.intended
        && !same_artifact_path(destination, intended)
    {
        return Err(StagingError::Invalid(
            "Asset publication changed its staged destination.".to_owned(),
        ));
    }
    if let Err(error) = rename_into_place(receipt, destination, policy, state) {
        // Nothing was published, and nothing can publish this staged file
        // later, so it is removed now rather than left to Safety Cleanup. A
        // failed removal leaves it owned, which is where it would have been.
        if let Err(abandon) = inner.staging.abandon_file(&receipt.temporary) {
            log::warn!(
                "{} is left for Safety Cleanup: {abandon}",
                receipt.temporary.display()
            );
        }
        return Err(error);
    }
    // The destination is committed. A failed release must keep that fact and
    // leave the old temporary name under durable ownership.
    match release {
        Release::Now => inner.staging.release_file(&receipt.temporary)?,
        // Nothing here can fail, so a deferred publication that returns an
        // error has not reached the rename in `rename_into_place`.
        Release::Deferred => inner.unreleased.push(receipt.temporary.clone()),
    }
    Ok(())
}

/// Revalidates the destination, flushes the staged file and renames it over
/// the destination natively. `state` becomes `PublishedStillOwned` at the
/// rename, the last step, so an error always means nothing was published.
fn rename_into_place(
    receipt: &PublicationReceipt,
    destination: &Path,
    policy: PublicationPolicy,
    state: &mut PublicationState,
) -> Result<(), StagingError> {
    let pinned = pin_destination(&receipt.root, destination, receipt.staged_parent.as_ref())?;
    {
        let staged = flush_staged_file(&receipt.temporary, &pinned.parent)?;
        // The saved bytes came from the leaf captured before loading, not a
        // replacement or an in-place edit made while the backend ran.
        if let Some(leaf) = &receipt.staged_leaf
            && destination_snapshot(destination)? != *leaf
        {
            return Err(StagingError::Invalid(
                "Publication destination changed after input capture.".to_owned(),
            ));
        }
        let mode = match policy {
            PublicationPolicy::Replace => RenameMode::Replace,
            PublicationPolicy::NoReplace => RenameMode::NoReplace,
        };
        // Every ancestor stays pinned without delete sharing, so this absolute
        // name still reaches the validated parent.
        rename_by_handle(&staged, destination, mode)
            .map_err(StagingError::io("Publish staged file to", destination))?;
        *state = PublicationState::PublishedStillOwned;
    }
    Ok(())
}

/// Owns the durable staged temporary paths of one run.
///
/// Producers stage files through [`PublicationReceipt`]s backed by the run's
/// durable staging manifest, and either publish or abandon them. Dropping the
/// registry releases its OS handles without cleaning up: callers must perform
/// Safety Cleanup explicitly.
#[derive(Debug)]
pub struct TemporaryArtifactRegistry {
    inner: Arc<Mutex<Inner>>,
}

impl TemporaryArtifactRegistry {
    /// An empty registry whose staging names derive from `run_id`.
    pub fn new(run_id: RunId) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                cleaned: false,
                unreleased: Vec::new(),
                staging: StagingScope::new(run_id),
            })),
        }
    }

    /// Prepares a canonical Mod Root during Apply Preparing, recovering its
    /// leftover staging, and keeps it pinned.
    ///
    /// Absent staging is not created. Leftover staging from a crashed run is
    /// recovered, and the run keeps its lock. The returned failure names the
    /// affected path: `StagingActive` while another process owns it,
    /// `StagingOwnershipUnverified` when ownership cannot be proven, and
    /// `StagingRecoveryFailed` when a removal fails after deletion began.
    /// Proving ownership deletes nothing; see `StagingScope::prepare_root` for
    /// failures during deletion. Cancellation stops preparation without a
    /// failure.
    ///
    /// # Errors
    /// [`StagingError::Invalid`] after Safety Cleanup closed registration.
    pub fn prepare_root(
        &mut self,
        mod_root: &Path,
        stop: &CancellationToken,
    ) -> Result<Option<RunFailure>, StagingError> {
        let mut inner = self.open()?;
        Ok(inner.staging.prepare_root(mod_root, stop))
    }

    /// Captures an Asset destination before its original bytes are loaded,
    /// without touching the disk. A later stage or publish rejects a changed
    /// parent or leaf.
    ///
    /// # Errors
    /// Invalid confinement, a linked or ambiguous path, an identity lookup
    /// failure, or closed registration.
    pub fn capture_publication_target(
        &self,
        mod_root: &Path,
        destination: &Path,
    ) -> Result<PublicationTarget, StagingError> {
        drop(self.open()?);
        if !mod_root.is_absolute() {
            return Err(StagingError::Invalid(
                "A Mod Root must be absolute.".to_owned(),
            ));
        }
        let root = canonical(mod_root).map_err(StagingError::lookup("Resolve", mod_root))?;
        let pinned = pin_destination(&root, destination, None)?;
        Ok(PublicationTarget {
            root,
            destination: destination.to_path_buf(),
            parent: pinned.parent,
            leaf: destination_snapshot(destination)?,
        })
    }

    /// Stages a durable Asset sibling for a captured destination.
    ///
    /// # Errors
    /// The destination's parent or leaf changed since capture, staging
    /// ownership cannot be established, or registration is closed.
    pub fn stage_file_for_publication(
        &mut self,
        target: PublicationTarget,
    ) -> Result<PublicationReceipt, StagingError> {
        let mut inner = self.open()?;
        drop(pin_destination(
            &target.root,
            &target.destination,
            Some(&target.parent),
        )?);
        // Identity and change metadata only: the publication compares the
        // whole snapshot, bytes included, before it renames anything, so a
        // second hash here would only fail earlier (audit CORE-4).
        let unchanged = match (destination_leaf(&target.destination)?, &target.leaf) {
            (None, None) => true,
            (Some((identity, facts)), Some(leaf)) => {
                identity == leaf.identity && facts.unchanged_since(&leaf.facts)
            }
            _ => false,
        };
        if !unchanged {
            return Err(StagingError::Invalid(
                "Publication destination changed after input capture.".to_owned(),
            ));
        }
        let path = inner
            .staging
            .stage_file(&target.root, &target.destination)?;
        Ok(PublicationReceipt {
            owner: Arc::downgrade(&self.inner),
            root: target.root,
            temporary: path,
            intended: Some(target.destination),
            staged_parent: Some(target.parent),
            staged_leaf: Some(target.leaf),
        })
    }

    /// Captures and stages an Asset sibling in one step, for producers that
    /// already hold their input; the receipt still detects a replaced leaf.
    ///
    /// # Errors
    /// As for [`Self::capture_publication_target`] and
    /// [`Self::stage_file_for_publication`].
    pub fn capture_and_stage_file(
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
    pub fn stage_archive_file_for_publication(
        &mut self,
        mod_root: &Path,
    ) -> Result<PublicationReceipt, StagingError> {
        let mut inner = self.open()?;
        if !mod_root.is_absolute() {
            return Err(StagingError::Invalid(
                "A Mod Root must be absolute.".to_owned(),
            ));
        }
        let root = canonical(mod_root).map_err(StagingError::lookup("Resolve", mod_root))?;
        let path = inner.staging.stage_archive_file(&root)?;
        Ok(PublicationReceipt {
            owner: Arc::downgrade(&self.inner),
            root,
            temporary: path,
            intended: None,
            staged_parent: None,
            staged_leaf: None,
        })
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
    pub fn stage_archive_files_for_publication(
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
        let root = canonical(mod_root).map_err(StagingError::lookup("Resolve", mod_root))?;
        let paths = inner.staging.stage_archive_files(&root, count)?;
        Ok(paths
            .into_iter()
            .map(|path| PublicationReceipt {
                owner: Arc::downgrade(&self.inner),
                root: root.clone(),
                temporary: path,
                intended: None,
                staged_parent: None,
                staged_leaf: None,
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
    pub fn release_published(&mut self) -> Result<(), StagingError> {
        let mut inner = self.open()?;
        if inner.unreleased.is_empty() {
            return Ok(());
        }
        let pending = std::mem::take(&mut inner.unreleased);
        let released = inner.staging.release_files(&pending);
        if released.is_err() {
            inner.unreleased = pending;
        }
        released
    }

    /// Removes the remaining durable staged paths once, collecting every
    /// failure. Later calls return none.
    pub fn cleanup(&mut self) -> Vec<RunFailure> {
        let mut inner = lock(&self.inner);
        if inner.cleaned {
            return Vec::new();
        }
        // Close ownership before touching the disk, so no second pass can
        // retry a failed deletion.
        inner.cleaned = true;
        inner.staging.cleanup_artifacts()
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

/// Compares ownership names conservatively, including Windows case aliases.
fn same_artifact_path(left: &Path, right: &Path) -> bool {
    compare_ordinal_ignore_case(left, right).is_eq()
}

/// A destination leaf: its identity, change metadata and content
/// fingerprint. File IDs and timestamps can survive a same-size rewrite on
/// coarse-timestamp file systems, so the bytes are hashed too.
#[derive(Debug, Clone, Copy)]
struct DestinationSnapshot {
    identity: FileIdentity,
    facts: FileFacts,
    fingerprint: u64,
}

impl PartialEq for DestinationSnapshot {
    fn eq(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.facts.unchanged_since(&other.facts)
            && self.fingerprint == other.fingerprint
    }
}

/// The ordinary directories from a Mod Root down to a destination's parent,
/// pinned against rename, with the parent's identity.
struct PinnedDestination {
    _directories: Vec<File>,
    parent: FileIdentity,
}

/// Rechecks a destination's confinement and pins every ordinary directory
/// from the Mod Root to its parent. `staged_parent` must match the parent.
fn pin_destination(
    root: &Path,
    destination: &Path,
    staged_parent: Option<&FileIdentity>,
) -> Result<PinnedDestination, StagingError> {
    let normal = destination
        .components()
        .all(|component| !matches!(component, Component::CurDir | Component::ParentDir));
    let named = destination
        .file_name()
        .is_some_and(|name| name != "." && name != "..");
    if !root.is_absolute() || !destination.is_absolute() || !normal || !named {
        return Err(StagingError::Invalid(
            "Publication requires an absolute ordinary destination.".to_owned(),
        ));
    }
    let relative = match destination.strip_prefix(root) {
        Ok(relative) if !relative.as_os_str().is_empty() && !has_staging_component(relative) => {
            relative
        }
        _ => {
            return Err(StagingError::Invalid(
                "Publication destination is outside its Mod Root or reserved.".to_owned(),
            ));
        }
    };
    for component in relative.components() {
        let Component::Normal(name) = component else {
            return Err(StagingError::Invalid(
                "Publication destination is outside its Mod Root or reserved.".to_owned(),
            ));
        };
        if ambiguous_windows_name(&name.to_string_lossy()) {
            return Err(StagingError::Invalid(
                "Publication destination has an ambiguous Windows name.".to_owned(),
            ));
        }
    }
    let parent = destination.parent().unwrap_or(destination);
    let unchanged = |path: &Path| canonical(path).is_ok_and(|resolved| resolved == path);
    if !unchanged(root) || !unchanged(parent) {
        return Err(StagingError::Invalid(
            "Publication destination parent changed or is linked.".to_owned(),
        ));
    }
    let mut directories = vec![pin_directory(root)?];
    let mut current = root.to_path_buf();
    for component in relative.parent().into_iter().flat_map(Path::components) {
        current.push(component);
        directories.push(pin_directory(&current)?);
    }
    let parent_pin = directories.last().expect("the root is always pinned");
    let parent_identity =
        FileIdentity::of(parent_pin).map_err(StagingError::io("Identify", &current))?;
    if staged_parent.is_some_and(|staged| *staged != parent_identity) {
        return Err(StagingError::Invalid(
            "Publication destination parent changed after staging.".to_owned(),
        ));
    }
    Ok(PinnedDestination {
        _directories: directories,
        parent: parent_identity,
    })
}

/// Whether Win32 would alias `name` to another entry, a stream or a device:
/// a trailing dot or space, a reserved character, a control character, or a
/// DOS device name.
fn ambiguous_windows_name(name: &str) -> bool {
    name.is_empty()
        || name.ends_with('.')
        || name.ends_with(' ')
        || name.contains(['<', '>', ':', '"', '|', '?', '*'])
        || name.chars().any(|character| (character as u32) < 32)
        || reserved_device_name(name)
}

/// Whether Win32 resolves `name` to a DOS device, which it does in any
/// directory and with any extension.
///
/// Deviation 15: trailing spaces and dots are trimmed from the stem, so
/// `NUL .pex` is recognized too.
pub(crate) fn reserved_device_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default();
    let stem = stem.trim_end_matches([' ', '.']).to_ascii_uppercase();
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    let mut characters = stem.chars();
    let prefix: String = characters.by_ref().take(3).collect();
    let number = characters.next();
    (prefix == "COM" || prefix == "LPT")
        && characters.next().is_none()
        && number.is_some_and(|digit| matches!(digit, '1'..='9' | '¹' | '²' | '³'))
}

/// Why CAO will not replace the Asset whose facts are `facts`, as the
/// [`StagingError::Ineligible`] for `path`, or `None` when it may.
///
/// A link or reparse point, and a file with more than one hard link, are
/// never replaced: a hardlink-deploying mod manager deploys every file as a
/// hard link, and renaming output over one would leave the other names on
/// the old bytes.
pub(crate) fn ineligibility(path: &Path, facts: &FileFacts) -> Option<StagingError> {
    let reason = if facts.is_reparse_point() {
        "The Asset is a link, which CAO does not replace"
    } else if !facts.is_directory() && facts.link_count() != 1 {
        "The Asset has more than one hard link, so CAO does not replace it"
    } else {
        return None;
    };
    Some(StagingError::Ineligible {
        path: path.to_path_buf(),
        reason,
    })
}

/// The [`ineligibility`] of whatever stands at `path` now, read without
/// following a link and without capturing anything: a Dry Run's way to
/// report what Apply's capture would refuse. An absent or unreadable entry
/// is `None`; the attempt meets that later, where Apply would too.
pub(crate) fn probe_ineligibility(path: &Path) -> Option<StagingError> {
    let entry = Open::new(
        Access::READ_ATTRIBUTES,
        Share::READ | Share::WRITE | Share::DELETE,
    )
    .directory()
    .open(path)
    .ok()?;
    let facts = FileFacts::of(&entry).ok()?;
    ineligibility(path, &facts)
}

/// Reads a destination leaf without following links. `None` when it is
/// absent or a directory; an existing directory is left for the native
/// rename to reject.
///
/// Write and delete sharing are denied while the bytes are hashed, so one
/// snapshot cannot mix two revisions and a rename cannot detach the file.
///
/// The leaf is opened without backup semantics. With them, an elevated
/// administrator's open ignores other handles' share modes, so a file another
/// program holds without sharing would be hashed and captured instead of
/// refusing the capture (found on the CI runner; see [`Open::directory`]). A
/// directory cannot be opened that way, so an access-denied leaf is looked at
/// once more through an attribute-only open, which share modes never govern.
fn destination_snapshot(path: &Path) -> Result<Option<DestinationSnapshot>, StagingError> {
    let Some((mut leaf, identity, facts)) = open_destination_leaf(path)? else {
        return Ok(None);
    };
    let io = |context: &'static str| StagingError::io(context, path);
    let (size, fingerprint) = fingerprint(&mut leaf).map_err(io("Read publication destination"))?;
    if size != facts.size() {
        return Err(StagingError::Invalid(
            "Publication destination changed during snapshot.".to_owned(),
        ));
    }
    Ok(Some(DestinationSnapshot {
        identity,
        facts,
        fingerprint,
    }))
}

/// The identity and change metadata of a destination leaf, opened and judged
/// exactly as [`destination_snapshot`] opens and judges it, without reading
/// its bytes. `None` when it is absent or a directory.
fn destination_leaf(path: &Path) -> Result<Option<(FileIdentity, FileFacts)>, StagingError> {
    Ok(open_destination_leaf(path)?.map(|(_, identity, facts)| (identity, facts)))
}

/// Opens a destination leaf for [`destination_snapshot`] and
/// [`destination_leaf`]: the open file with its identity and facts, `None`
/// when it is absent or a directory, and the leaf's ineligibility as an
/// error. The open is described on [`destination_snapshot`].
fn open_destination_leaf(
    path: &Path,
) -> Result<Option<(File, FileIdentity, FileFacts)>, StagingError> {
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_ACCESS_DENIED: i32 = 5;
    let io = |context: &'static str| StagingError::io(context, path);
    let leaf = match Open::new(Access::READ_DATA | Access::READ_ATTRIBUTES, Share::READ).open(path)
    {
        Ok(leaf) => leaf,
        Err(error) if error.raw_os_error() == Some(ERROR_FILE_NOT_FOUND) => return Ok(None),
        Err(error) if error.raw_os_error() == Some(ERROR_ACCESS_DENIED) => {
            return match directory_leaf(path) {
                // An eligible directory has no leaf to open.
                Some(outcome) => outcome.map(|()| None),
                // A file this process may not read: the refusal stands.
                None => Err(io("Snapshot publication destination")(error)),
            };
        }
        Err(error) => return Err(io("Snapshot publication destination")(error)),
    };
    let facts = FileFacts::of(&leaf).map_err(io("Inspect"))?;
    if let Some(ineligible) = ineligibility(path, &facts) {
        return Err(ineligible);
    }
    if facts.is_directory() {
        return Ok(None);
    }
    let identity = FileIdentity::of(&leaf).map_err(io("Identify"))?;
    Ok(Some((leaf, identity, facts)))
}

/// What [`open_destination_leaf`] makes of a leaf its data open was denied:
/// `Some(Ok(()))` for an eligible directory, `Some(Err(..))` for a link or
/// reparse point (which a directory-like leaf such as a junction is), and
/// `None` when the leaf is a file or cannot be inspected, so the denial is the
/// answer.
fn directory_leaf(path: &Path) -> Option<Result<(), StagingError>> {
    let entry = Open::new(
        Access::READ_ATTRIBUTES,
        Share::READ | Share::WRITE | Share::DELETE,
    )
    .directory()
    .open(path)
    .ok()?;
    let facts = FileFacts::of(&entry).ok()?;
    if let Some(ineligible) = ineligibility(path, &facts) {
        return Some(Err(ineligible));
    }
    facts.is_directory().then_some(Ok(()))
}

/// FNV-1a over every byte `reader` yields, with the byte count.
pub(crate) fn fingerprint(reader: &mut impl Read) -> io::Result<(u64, u64)> {
    let mut buffer = vec![0u8; 65536];
    let mut hash: u64 = 14_695_981_039_346_656_037;
    let mut size = 0u64;
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) => return Ok((size, hash)),
            Ok(count) => count,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
            Err(error) => return Err(error),
        };
        for byte in &buffer[..count] {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(1_099_511_628_211);
        }
        size += count as u64;
    }
}

/// Opens the staged file exclusively and flushes it before any destination
/// mutation, requiring it to share the destination parent's volume: the
/// native rename never falls back to a copy.
fn flush_staged_file(temporary: &Path, parent: &FileIdentity) -> Result<File, StagingError> {
    let io = |context: &'static str| StagingError::io(context, temporary);
    let staged = Open::new(
        Access::WRITE | Access::DELETE | Access::READ_ATTRIBUTES,
        Share::NONE,
    )
    .write_through()
    .open(temporary)
    .map_err(io("Open staged file"))?;
    let facts = FileFacts::of(&staged).map_err(io("Inspect"))?;
    if !facts.is_ordinary_file() || facts.link_count() != 1 {
        return Err(StagingError::Invalid(
            "Publication requires an ordinary staged file and parent.".to_owned(),
        ));
    }
    let identity = FileIdentity::of(&staged).map_err(io("Identify"))?;
    if !identity.same_volume(parent) {
        return Err(StagingError::Invalid(
            "Staged bytes and destination are on different volumes.".to_owned(),
        ));
    }
    staged.sync_all().map_err(io("Flush"))?;
    Ok(staged)
}

#[cfg(test)]
mod tests {
    use std::os::windows::fs::OpenOptionsExt;

    use super::*;
    use crate::run::create_run_id;

    /// A fresh, empty directory under the system temporary directory:
    /// `CARGO_TARGET_TMPDIR` exists only for integration tests.
    fn scratch_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir()
            .join("cao-core-unit")
            .join(format!("{name}-{}", std::process::id()));
        // A missing directory is the expected case; anything else surfaces in create_dir_all.
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn canonical_mod_root(name: &str) -> PathBuf {
        canonical(&scratch_dir(name)).unwrap()
    }

    #[test]
    fn write_all_writes_exact_bytes_and_closes_handle_for_publish_and_abandon() {
        let root = canonical_mod_root("write-all-happy");
        let mut registry = TemporaryArtifactRegistry::new(create_run_id());

        let publish_receipt = registry.stage_archive_file_for_publication(&root).unwrap();
        publish_receipt.write_all(b"staged payload").unwrap();
        let destination = root.join("published.esp");
        let published = publish_receipt.publish(&destination, PublicationPolicy::NoReplace);
        assert_eq!(published.state, PublicationState::PublishedAndReleased);
        assert_eq!(std::fs::read(&destination).unwrap(), b"staged payload");

        let abandon_receipt = registry.stage_archive_file_for_publication(&root).unwrap();
        let staged = abandon_receipt.path().unwrap().to_path_buf();
        abandon_receipt.write_all(b"discard me").unwrap();
        abandon_receipt.abandon().unwrap();
        assert!(!staged.exists());

        assert!(registry.cleanup().is_empty());
    }

    #[test]
    fn write_buffered_flushes_on_ok_and_closes_handle_for_publish() {
        let root = canonical_mod_root("write-buffered-happy");
        let mut registry = TemporaryArtifactRegistry::new(create_run_id());

        let receipt = registry.stage_archive_file_for_publication(&root).unwrap();
        let outcome = receipt
            .write_buffered(|out| {
                out.write_all(b"buffered ").unwrap();
                out.write_all(b"payload").unwrap();
                Ok::<(), &str>(())
            })
            .unwrap();
        assert_eq!(outcome, Ok(()));

        let destination = root.join("published.bsa");
        let published = receipt.publish(&destination, PublicationPolicy::NoReplace);
        assert_eq!(published.state, PublicationState::PublishedAndReleased);
        assert_eq!(std::fs::read(&destination).unwrap(), b"buffered payload");

        assert!(registry.cleanup().is_empty());
    }

    #[test]
    fn write_buffered_skips_flush_on_err_and_closes_handle_for_abandon() {
        let root = canonical_mod_root("write-buffered-err");
        let mut registry = TemporaryArtifactRegistry::new(create_run_id());

        let receipt = registry.stage_archive_file_for_publication(&root).unwrap();
        let staged = receipt.path().unwrap().to_path_buf();
        let outcome = receipt
            .write_buffered(|out| {
                // Smaller than BufWriter's 8 KiB buffer so it stays buffered.
                out.write_all(b"should not flush").unwrap();
                Err::<(), _>("writer failed")
            })
            .unwrap();
        assert_eq!(outcome, Err("writer failed"));
        assert_eq!(
            std::fs::read(&staged).unwrap(),
            b"",
            "buffered bytes must not flush on Err"
        );

        receipt.abandon().unwrap();
        assert!(!staged.exists());
        assert!(registry.cleanup().is_empty());
    }

    #[test]
    fn write_buffered_skips_flush_and_closes_handle_on_panic_unwind() {
        let root = canonical_mod_root("write-buffered-panic");
        let mut registry = TemporaryArtifactRegistry::new(create_run_id());

        // First receipt: unwind then immediate abandon().
        let abandon_receipt = registry.stage_archive_file_for_publication(&root).unwrap();
        let abandon_staged = abandon_receipt.path().unwrap().to_path_buf();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = abandon_receipt.write_buffered::<()>(|out| {
                out.write_all(b"panic before flush").unwrap();
                panic!("writer panicked");
            });
        }));
        assert!(unwound.is_err());
        assert_eq!(
            std::fs::read(&abandon_staged).unwrap(),
            b"",
            "buffered bytes must not flush on panic unwind"
        );
        abandon_receipt.abandon().unwrap();
        assert!(!abandon_staged.exists());

        // Second receipt: unwind then immediate Safety Cleanup (without abandon).
        let cleanup_receipt = registry.stage_archive_file_for_publication(&root).unwrap();
        let cleanup_staged = cleanup_receipt.path().unwrap().to_path_buf();
        let unwound = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            let _ = cleanup_receipt.write_buffered::<()>(|out| {
                out.write_all(b"panic before cleanup").unwrap();
                panic!("writer panicked");
            });
        }));
        assert!(unwound.is_err());
        assert_eq!(std::fs::read(&cleanup_staged).unwrap(), b"");
        drop(cleanup_receipt);

        assert!(registry.cleanup().is_empty());
        assert!(!cleanup_staged.exists());
    }

    #[test]
    fn write_buffered_rejects_unsafe_staged_files_before_invoking_closure() {
        let root = canonical_mod_root("write-buffered-unsafe");
        let mut registry = TemporaryArtifactRegistry::new(create_run_id());

        // Non-empty staged file.
        let non_empty = registry.stage_archive_file_for_publication(&root).unwrap();
        let non_empty_path = non_empty.path().unwrap().to_path_buf();
        std::fs::write(&non_empty_path, b"existing").unwrap();
        let mut called = false;
        assert!(matches!(
            non_empty.write_buffered::<()>(|_| {
                called = true;
                Ok(())
            }),
            Err(StagingError::Invalid(_))
        ));
        assert!(!called);
        assert_eq!(std::fs::read(&non_empty_path).unwrap(), b"existing");

        // Hard-linked staged file.
        let hard_linked = registry.stage_archive_file_for_publication(&root).unwrap();
        let hard_linked_path = hard_linked.path().unwrap().to_path_buf();
        let alias = root.join("buffered-hard-link-alias");
        std::fs::hard_link(&hard_linked_path, &alias).unwrap();
        assert!(matches!(
            hard_linked.write_buffered::<()>(|_| {
                called = true;
                Ok(())
            }),
            Err(StagingError::Invalid(_))
        ));
        assert!(!called);
        std::fs::remove_file(&alias).unwrap();

        // Directory junction replacing the staged file.
        let junction_target = root.join("buffered-junction-target");
        std::fs::create_dir(&junction_target).unwrap();
        let junctioned = registry.stage_archive_file_for_publication(&root).unwrap();
        let junctioned_path = junctioned.path().unwrap().to_path_buf();
        std::fs::remove_file(&junctioned_path).unwrap();
        let made = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&junctioned_path)
            .arg(&junction_target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");
        assert!(matches!(
            junctioned.write_buffered::<()>(|_| {
                called = true;
                Ok(())
            }),
            Err(StagingError::Io { .. } | StagingError::Invalid(_))
        ));
        assert!(!called);
        assert!(
            std::fs::read_dir(&junction_target)
                .unwrap()
                .next()
                .is_none()
        );
        std::fs::remove_dir(&junctioned_path).unwrap();

        // Exclusively locked staged file.
        let locked = registry.stage_archive_file_for_publication(&root).unwrap();
        let locked_path = locked.path().unwrap().to_path_buf();
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&locked_path)
            .unwrap();
        let locked_error = locked
            .write_buffered::<()>(|_| {
                called = true;
                Ok(())
            })
            .unwrap_err();
        assert!(
            matches!(&locked_error, StagingError::Io { source, .. } if cao_winfs::is_sharing_violation(source)),
            "{locked_error:?}"
        );
        assert!(!called);
        drop(holder);

        // Closed registry.
        assert!(registry.cleanup().is_empty());
        assert!(matches!(
            locked.write_buffered::<()>(|_| {
                called = true;
                Ok(())
            }),
            Err(StagingError::Invalid(_))
        ));
        assert!(!called);

        // Dropped registry.
        let dropped_root = canonical_mod_root("write-buffered-dropped");
        let mut dropped_registry = TemporaryArtifactRegistry::new(create_run_id());
        let dropped_receipt = dropped_registry
            .stage_archive_file_for_publication(&dropped_root)
            .unwrap();
        drop(dropped_registry);
        assert!(matches!(
            dropped_receipt.write_buffered::<()>(|_| {
                called = true;
                Ok(())
            }),
            Err(StagingError::Invalid(_))
        ));
        assert!(!called);
    }

    #[test]
    fn open_for_write_and_write_all_reject_a_closed_or_dropped_registry() {
        let closed_root = canonical_mod_root("write-all-closed-registry");
        let mut closed_registry = TemporaryArtifactRegistry::new(create_run_id());
        let closed_receipt = closed_registry
            .stage_archive_file_for_publication(&closed_root)
            .unwrap();
        assert!(closed_registry.cleanup().is_empty());
        assert!(matches!(
            closed_receipt.open_for_write(),
            Err(StagingError::Invalid(_))
        ));
        assert!(matches!(
            closed_receipt.write_all(b"closed"),
            Err(StagingError::Invalid(_))
        ));

        let dropped_root = canonical_mod_root("write-all-dropped-registry");
        let mut dropped_registry = TemporaryArtifactRegistry::new(create_run_id());
        let dropped_receipt = dropped_registry
            .stage_archive_file_for_publication(&dropped_root)
            .unwrap();
        let staged = dropped_receipt.path().unwrap().to_path_buf();
        drop(dropped_registry);
        assert!(matches!(
            dropped_receipt.open_for_write(),
            Err(StagingError::Invalid(_))
        ));
        assert!(matches!(
            dropped_receipt.write_all(b"dropped"),
            Err(StagingError::Invalid(_))
        ));
        assert_eq!(std::fs::read(&staged).unwrap(), b"");
    }

    #[test]
    fn open_for_write_and_write_all_reject_a_non_empty_staged_file() {
        let root = canonical_mod_root("write-all-non-empty");
        let mut registry = TemporaryArtifactRegistry::new(create_run_id());
        let receipt = registry.stage_archive_file_for_publication(&root).unwrap();
        let staged = receipt.path().unwrap().to_path_buf();
        std::fs::write(&staged, b"existing").unwrap();

        assert!(matches!(
            receipt.open_for_write(),
            Err(StagingError::Invalid(_))
        ));
        assert!(matches!(
            receipt.write_all(b"overwrite"),
            Err(StagingError::Invalid(_))
        ));
        assert_eq!(std::fs::read(&staged).unwrap(), b"existing");

        assert!(registry.cleanup().is_empty());
    }

    #[test]
    fn open_for_write_and_write_all_reject_a_hard_linked_staged_file() {
        let root = canonical_mod_root("write-all-hard-link");
        let mut registry = TemporaryArtifactRegistry::new(create_run_id());
        let receipt = registry.stage_archive_file_for_publication(&root).unwrap();
        let staged = receipt.path().unwrap().to_path_buf();
        let alias = root.join("hard-link-alias");
        std::fs::hard_link(&staged, &alias).unwrap();

        assert!(matches!(
            receipt.open_for_write(),
            Err(StagingError::Invalid(_))
        ));
        assert!(matches!(
            receipt.write_all(b"linked"),
            Err(StagingError::Invalid(_))
        ));
        assert_eq!(std::fs::read(&staged).unwrap(), b"");

        std::fs::remove_file(&alias).unwrap();
        assert!(registry.cleanup().is_empty());
    }

    #[test]
    fn open_for_write_and_write_all_reject_a_directory_junction_replacing_the_staged_file() {
        let root = canonical_mod_root("write-all-junction");
        let target = root.join("junction-target");
        std::fs::create_dir(&target).unwrap();
        let mut registry = TemporaryArtifactRegistry::new(create_run_id());
        let receipt = registry.stage_archive_file_for_publication(&root).unwrap();
        let staged = receipt.path().unwrap().to_path_buf();
        std::fs::remove_file(&staged).unwrap();
        let made = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&staged)
            .arg(&target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");

        assert!(matches!(
            receipt.open_for_write(),
            Err(StagingError::Io { .. } | StagingError::Invalid(_))
        ));
        assert!(matches!(
            receipt.write_all(b"through-junction"),
            Err(StagingError::Io { .. } | StagingError::Invalid(_))
        ));
        assert!(
            std::fs::read_dir(&target).unwrap().next().is_none(),
            "junction target must stay empty"
        );

        std::fs::remove_dir(&staged).unwrap();
        assert!(registry.cleanup().is_empty());
    }

    #[test]
    fn open_for_write_and_write_all_reject_an_exclusively_locked_staged_file() {
        let root = canonical_mod_root("write-all-locked");
        let mut registry = TemporaryArtifactRegistry::new(create_run_id());
        let receipt = registry.stage_archive_file_for_publication(&root).unwrap();
        let staged = receipt.path().unwrap().to_path_buf();
        let holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&staged)
            .unwrap();

        let open_error = receipt.open_for_write().unwrap_err();
        assert!(
            matches!(&open_error, StagingError::Io { source, .. } if cao_winfs::is_sharing_violation(source)),
            "{open_error:?}"
        );
        let write_error = receipt.write_all(b"blocked").unwrap_err();
        assert!(
            matches!(&write_error, StagingError::Io { source, .. } if cao_winfs::is_sharing_violation(source)),
            "{write_error:?}"
        );

        drop(holder);
        assert_eq!(std::fs::read(&staged).unwrap(), b"");
        assert!(registry.cleanup().is_empty());
    }

    /// A file another program holds without sharing refuses the snapshot,
    /// on any host: an elevated administrator's backup-semantics open would
    /// have read it (audit CORE-2's capture relies on the refusal).
    #[test]
    fn an_exclusively_held_destination_refuses_the_snapshot() {
        let dir = scratch_dir("snapshot-held");
        let path = dir.join("held.nif");
        std::fs::write(&path, b"held").unwrap();
        let _holder = std::fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&path)
            .unwrap();

        let error = destination_snapshot(&path).unwrap_err();

        assert!(
            matches!(&error, StagingError::Io { source, .. } if cao_winfs::is_sharing_violation(source)),
            "{error:?}"
        );
    }

    #[test]
    fn a_directory_destination_has_no_snapshot() {
        let dir = scratch_dir("snapshot-directory");
        let leaf = dir.join("textures");
        std::fs::create_dir(&leaf).unwrap();

        assert!(destination_snapshot(&leaf).unwrap().is_none());
    }

    /// A junction is directory-like, so its data open is denied as a
    /// directory's is; it is still refused as a link, not taken for one.
    #[test]
    fn a_junction_destination_is_ineligible() {
        let dir = scratch_dir("snapshot-junction");
        let target = dir.join("target");
        std::fs::create_dir(&target).unwrap();
        let link = dir.join("link");
        let made = std::process::Command::new("cmd")
            .arg("/C")
            .arg("mklink")
            .arg("/J")
            .arg(&link)
            .arg(&target)
            .output()
            .unwrap();
        assert!(made.status.success(), "{made:?}");

        let error = destination_snapshot(&link).unwrap_err();

        assert!(
            matches!(error, StagingError::Ineligible { .. }),
            "{error:?}"
        );
    }

    #[test]
    fn a_file_destination_is_snapshotted() {
        let dir = scratch_dir("snapshot-file");
        let path = dir.join("plain.dds");
        std::fs::write(&path, b"plain").unwrap();

        let snapshot = destination_snapshot(&path).unwrap().unwrap();

        assert_eq!(snapshot.facts.size(), 5);
    }

    #[test]
    fn device_names_are_recognized_with_any_extension_and_trailing_spaces() {
        for name in [
            "NUL", "nul.pex", "Con.txt", "COM1.esp", "lpt9", "COM¹.x", "NUL .pex",
        ] {
            assert!(reserved_device_name(name), "{name}");
        }
        for name in [
            "NULL.pex",
            "COM0",
            "COM10",
            "console",
            "LPT",
            "aux_file.dds",
        ] {
            assert!(!reserved_device_name(name), "{name}");
        }
    }
}
