//! Cross-process mutual exclusion for `codekb update` (`plan/codekb.md`
//! item 16, Phase 0).
//!
//! `codekb update`'s orphan-snapshot recovery
//! (`codekb_cli::commands::update::demote_orphaned_snapshots`) assumes a
//! single writer per repository: any snapshot found in a mutable lifecycle
//! state when an update starts is treated as a crash leftover, never as a
//! concurrently running update. Without this lock, two `codekb update`
//! processes racing on the same repository (for example two parallel
//! sub-agents) could each demote the other's in-flight snapshot. This
//! module makes the single-writer assumption true across processes: every
//! `codekb update` invocation holds an exclusive advisory lock on
//! `.codekb/update.lock` for the duration of its transaction, so a second
//! invocation blocks instead of racing.
//!
//! The lock is released automatically by the OS if a process holding it is
//! killed (`flock`/`LockFileEx` locks are tied to the open file
//! description, not to any on-disk state), so there is no stale-lock file
//! to clean up.

use std::fs::{File, OpenOptions};
use std::io;
use std::mem::ManuallyDrop;

use fd_lock::{RwLock, RwLockWriteGuard};

use crate::error::CoreError;
use crate::repo::RepoRoot;

/// RAII guard holding an exclusive lock on a repository's
/// `.codekb/update.lock`; the lock is released when this value is dropped.
///
/// # Implementation note: owning a borrowing guard
///
/// [`fd_lock::RwLockWriteGuard`] borrows the [`fd_lock::RwLock`] it was
/// produced from, so a struct cannot hold both the `RwLock<File>` and the
/// guard it produced as ordinary sibling fields: the guard's lifetime would
/// need to be tied to a field of the very struct it lives in, which safe
/// Rust has no lifetime for.
///
/// `UpdateLock` resolves this the way any owning-guard wrapper must: the
/// `RwLock<File>` is heap-allocated via [`Box::into_raw`], which fixes its
/// address independent of where `UpdateLock` itself is later moved, and the
/// write guard's borrow is asserted `'static` for as long as it lives
/// inside this struct. `Drop` then undoes both steps in the only sound
/// order -- the guard (whose own `Drop` releases the flock) *before* the
/// box (whose `Drop` closes the file descriptor); reversed, the box's drop
/// would free memory the guard's drop still reads.
pub struct UpdateLock {
    /// The write guard produced from `*lock`. Wrapped in [`ManuallyDrop`]
    /// because [`UpdateLock::drop`] must control exactly when it releases
    /// the flock, ahead of reclaiming `lock`'s allocation.
    guard: ManuallyDrop<RwLockWriteGuard<'static, File>>,
    /// The heap allocation `guard` borrows from, owned via
    /// [`Box::into_raw`]; reclaimed by exactly one [`Box::from_raw`] call,
    /// in [`UpdateLock::drop`].
    lock: *mut RwLock<File>,
}

impl UpdateLock {
    /// Opens `repo`'s `.codekb/update.lock`, creating it if necessary, and
    /// locks it either blocking (`blocking = true`, used by
    /// [`acquire_update_lock`]) or non-blocking (`blocking = false`, used by
    /// [`try_acquire_update_lock`]).
    ///
    /// A non-blocking lock that is already held returns
    /// `Err` with `kind() == io::ErrorKind::WouldBlock`, which
    /// [`try_acquire_update_lock`] turns into `Ok(None)`.
    fn open_and_lock(repo: &RepoRoot, blocking: bool) -> Result<Self, CoreError> {
        let path = repo.update_lock_path();
        let file = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)
            .map_err(|source| CoreError::UpdateLockIo {
                path: path.clone(),
                source,
            })?;

        let raw: *mut RwLock<File> = Box::into_raw(Box::new(RwLock::new(file)));
        // SAFETY: `raw` was just produced by `Box::into_raw` above, so it
        // points to a live, uniquely owned `RwLock<File>` that nothing else
        // has a reference to yet. This module never dereferences `raw`
        // again outside `UpdateLock::drop`, and reclaims it there via
        // exactly one matching `Box::from_raw`, so the pointee is kept
        // alive for at least as long as this `'static` reborrow (and the
        // guard produced from it) is used.
        #[allow(
            unsafe_code,
            reason = "owning-guard pattern: reborrow a just-created Box::into_raw pointer as \
                      'static; see UpdateLock's doc comment"
        )]
        let lock_ref: &'static mut RwLock<File> = unsafe { &mut *raw };

        let locked = if blocking {
            lock_ref.write()
        } else {
            lock_ref.try_write()
        };
        match locked {
            Ok(guard) => Ok(Self {
                guard: ManuallyDrop::new(guard),
                lock: raw,
            }),
            Err(source) => {
                // SAFETY: locking failed, so no `RwLockWriteGuard` was
                // produced from `raw` and nothing else can reach it; `raw`
                // is still exactly the pointer `Box::into_raw` returned
                // above, so reclaiming it with `Box::from_raw` here is the
                // one matching call for this allocation.
                #[allow(
                    unsafe_code,
                    reason = "reclaim the Box::into_raw allocation created just above; no \
                              guard was produced from it, so this is the only owner"
                )]
                drop(unsafe { Box::from_raw(raw) });
                Err(CoreError::UpdateLockIo { path, source })
            }
        }
    }
}

impl Drop for UpdateLock {
    fn drop(&mut self) {
        // SAFETY: `self.guard` is read/dropped from exactly once (`Drop`
        // itself runs at most once per value), and dropping it here -- via
        // fd-lock's own `RwLockWriteGuard::drop`, which releases the flock
        // -- happens before `self.lock`'s allocation is reclaimed just
        // below, so the guard never outlives the memory it borrows from.
        #[allow(
            unsafe_code,
            reason = "release the flock by dropping fd-lock's own guard exactly once, before \
                      reclaiming the allocation it borrows from below"
        )]
        unsafe {
            ManuallyDrop::drop(&mut self.guard);
        }
        // SAFETY: `self.lock` was produced by exactly one `Box::into_raw`
        // call in `UpdateLock::open_and_lock` and is reclaimed by exactly
        // one `Box::from_raw` call here, after the guard above stopped
        // referencing it, and `Drop::drop` runs at most once per value.
        #[allow(
            unsafe_code,
            reason = "reclaim the Box::into_raw allocation created in open_and_lock; this \
                      Drop impl is the sole, single-use owner of that pointer"
        )]
        drop(unsafe { Box::from_raw(self.lock) });
    }
}

/// Blocks until an exclusive lock on `repo`'s `.codekb/update.lock` can be
/// acquired, then returns it as an [`UpdateLock`] RAII guard.
///
/// Used by `codekb update` once [`try_acquire_update_lock`] reports the
/// lock is already held by another process: the caller can print a
/// "waiting" message first, then call this to block for the lock instead
/// of racing.
///
/// # Errors
///
/// Returns [`CoreError::UpdateLockIo`] if `.codekb/update.lock` cannot be
/// opened, or if the underlying blocking-lock syscall fails for a reason
/// other than contention (contention itself never surfaces here: this
/// function blocks through it).
pub fn acquire_update_lock(repo: &RepoRoot) -> Result<UpdateLock, CoreError> {
    UpdateLock::open_and_lock(repo, true)
}

/// Attempts to acquire an exclusive lock on `repo`'s `.codekb/update.lock`
/// without blocking: `Ok(Some(_))` if the lock was free and is now held by
/// the returned [`UpdateLock`], `Ok(None)` if another process already
/// holds it.
///
/// # Errors
///
/// Returns [`CoreError::UpdateLockIo`] if `.codekb/update.lock` cannot be
/// opened, or if the underlying non-blocking-lock syscall fails for a
/// reason other than contention.
pub fn try_acquire_update_lock(repo: &RepoRoot) -> Result<Option<UpdateLock>, CoreError> {
    match UpdateLock::open_and_lock(repo, false) {
        Ok(lock) => Ok(Some(lock)),
        Err(CoreError::UpdateLockIo { source, .. })
            if source.kind() == io::ErrorKind::WouldBlock =>
        {
            Ok(None)
        }
        Err(other) => Err(other),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    reason = "test code"
)]
mod tests {
    use super::*;
    use std::fs;

    fn temp_repo(tag: &str) -> RepoRoot {
        let root = std::env::temp_dir().join(format!(
            "codekb-core-lock-test-{tag}-{}",
            std::process::id()
        ));
        if fs::remove_dir_all(&root).is_err() {
            // first run: nothing to clean up
        }
        fs::create_dir_all(root.join(".codekb")).unwrap();
        RepoRoot::new_unchecked(root)
    }

    #[test]
    fn two_independent_lock_instances_on_the_same_path_contend() {
        // flock (and fd-lock's cross-platform equivalent) locks the *open
        // file description*, not the process, so two separate `open()`
        // calls -- even from within this single test process -- must
        // contend exactly as two separate processes would.
        let repo = temp_repo("contend");
        let _held = acquire_update_lock(&repo).unwrap();

        let second = try_acquire_update_lock(&repo).unwrap();
        assert!(
            second.is_none(),
            "a second, independently opened lock instance must not acquire \
             the same update.lock while the first is held"
        );
    }

    #[test]
    fn drop_releases_the_lock_so_reacquisition_succeeds() {
        let repo = temp_repo("release");
        let held = acquire_update_lock(&repo).unwrap();
        assert!(try_acquire_update_lock(&repo).unwrap().is_none());

        drop(held);

        let reacquired = try_acquire_update_lock(&repo).unwrap();
        assert!(
            reacquired.is_some(),
            "dropping the first guard must release the flock"
        );
    }

    #[test]
    fn try_acquire_on_a_free_lock_succeeds_without_blocking() {
        let repo = temp_repo("try-free");
        let lock = try_acquire_update_lock(&repo).unwrap();
        assert!(lock.is_some());
    }
}
