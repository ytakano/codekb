//! PCH acceleration Stage 2 (plan/codekb.md item 30): groups this update's
//! Extract-decided C++ translation units into flag-compatibility classes,
//! synthesizes an external-only prefix header per eligible class, builds a
//! shared precompiled header ahead of that class's members' driver
//! invocations, and tracks its run-scoped lifecycle.
//!
//! Stage 1 (commit b758f62) landed the driver-side `--emit-pch`/`--pch`
//! primitives (`codekb_extract_cxx::run_emit_pch`, and `run_driver`'s `pch`
//! parameter); this module is the orchestration that decides *which*
//! translation units share a PCH and *when* to build/discard one. PCH is a
//! pure parse accelerator throughout -- see `run_driver`'s own doc comment
//! -- so every failure here (a class too small to bother with, a class with
//! no external includes to build a prefix header from, a PCH build that
//! fails, a scratch directory that cannot be created) degrades gracefully
//! to unaccelerated extraction rather than failing the update.
//!
//! A child module of `update.rs` (Rust's file-plus-directory module
//! convention: `update.rs` declares `mod pch;`, and this file lives at
//! `update/pch.rs`), mirroring `update/incremental.rs`'s own layout. Every
//! item here is `pub(super)` and reaches back into `update.rs`
//! (`CxxDecisionEntry`, `panic_message`, `increment`) and into
//! `update::incremental` (`ShardDecision`) as an ordinary module-privacy
//! relationship, not a public API of this crate.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::thread;
use std::time::{Duration, Instant};

use codekb_build_cxx::CxxBuildContext;
use codekb_core::{PchMode, RepoRoot};
use codekb_extract_cxx::DriverConfig;

use super::incremental::ShardDecision;
use super::{CxxDecisionEntry, increment, panic_message};
use crate::error::CliError;

/// Minimum number of Extract-decided C++ translation units a
/// flag-compatibility class must contain before [`plan_classes`] considers
/// it worth building a shared PCH for.
///
/// Measured rationale (plan/codekb.md item 30): a PCH load costs roughly 4s
/// flat per translation unit regardless of class size, so a class small
/// enough that this load cost would exceed what sharing the PCH saves is
/// not worth accelerating. An incremental update -- which typically
/// re-extracts only the 1-2 translation units actually touched -- falls
/// under this threshold automatically, and that is intended: PCH sharing
/// only pays off for the batch/full-index case, not for a routine edit.
pub(super) const MIN_CLASS_MEMBERS: usize = 3;

/// C++ source-file extensions [`is_eligible_extension`] treats as eligible
/// for PCH acceleration: `.cpp`, `.cc`, `.cxx`, and `.C` (capitalized --
/// the traditional case-sensitive C++ spelling). `.c` lowercase is
/// deliberately excluded.
const ELIGIBLE_EXTENSIONS: [&str; 4] = ["cpp", "cc", "cxx", "C"];

/// Whether `main_file`'s extension is one [`ELIGIBLE_EXTENSIONS`] lists.
///
/// rosidl-generated `.c` translation units are excluded even when they
/// would otherwise share a flag-compatibility class with genuine C++
/// members: they are cheap to parse on their own, and a PCH's roughly-4s
/// flat load cost (see [`MIN_CLASS_MEMBERS`]'s doc comment) exceeds what
/// parsing one actually takes.
pub(super) fn is_eligible_extension(main_file: &Path) -> bool {
    main_file
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ELIGIBLE_EXTENSIONS.contains(&ext))
}

/// One flag-compatibility class of this run's Extract-decided C++
/// translation units eligible for a shared PCH (plan/codekb.md item 30).
///
/// `members` holds indices into whatever `entries`/`contexts` slice the
/// caller planned this class from (always [`super::CxxDecisionSet`]'s own
/// index space), in first-occurrence order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct PchClass {
    pub(super) compat_key: String,
    pub(super) members: Vec<usize>,
}

/// Groups `candidates` (each an eligible Extract-decided member's index and
/// its [`CxxBuildContext::pch_compat_key`]) into [`PchClass`]es, keeping
/// only classes with at least `min_members` members, in first-occurrence
/// order of both the class itself and its members.
///
/// Pure and independent of any driver or filesystem access, so this is
/// directly unit-testable (see this module's `tests` submodule) without a
/// real `codekb-clang-driver`.
pub(super) fn plan_classes(candidates: &[(usize, String)], min_members: usize) -> Vec<PchClass> {
    let mut order: Vec<String> = Vec::new();
    let mut members: HashMap<String, Vec<usize>> = HashMap::new();
    for (index, key) in candidates {
        if !members.contains_key(key) {
            order.push(key.clone());
        }
        members.entry(key.clone()).or_default().push(*index);
    }
    order
        .into_iter()
        .filter_map(|key| {
            let group = members.remove(&key)?;
            if group.len() >= min_members {
                Some(PchClass {
                    compat_key: key,
                    members: group,
                })
            } else {
                None
            }
        })
        .collect()
}

/// Scans `source` for direct angle-bracket includes (`#include <...>`),
/// tolerating whitespace between `#` and `include` and around the `<...>`
/// delimiters, in the order they appear.
///
/// Quote includes (`#include "..."`) are never matched: they are
/// package-local, and an external-only prefix header is what makes PCH
/// acceleration provably unable to change any fact this crate's driver
/// extracts -- `codekb-clang-driver`'s `PreprocessorRecorder` ignores every
/// non-`C_User` include, so a prefix header built only from system/external
/// angle includes cannot change the `includes` relation or the file table
/// (plan/codekb.md item 30). This is a correctness requirement, not a
/// heuristic.
///
/// Returns includes in the order found, without deduplication -- a repeat
/// within one file is preserved so [`synthesize_prefix_header`]'s frequency
/// tally reflects it.
pub(super) fn scan_angle_includes(source: &str) -> Vec<String> {
    let mut includes = Vec::new();
    for line in source.lines() {
        let Some(after_hash) = line.trim_start().strip_prefix('#') else {
            continue;
        };
        let Some(after_include) = after_hash.trim_start().strip_prefix("include") else {
            continue;
        };
        let Some(after_open) = after_include.trim_start().strip_prefix('<') else {
            continue;
        };
        let Some(end) = after_open.find('>') else {
            continue;
        };
        let Some(name) = after_open.get(..end) else {
            continue;
        };
        includes.push(name.to_owned());
    }
    includes
}

/// Synthesizes the ordered, deduplicated list of angle-bracket includes a
/// PCH class's shared prefix header should contain, from each member's own
/// [`scan_angle_includes`] result.
///
/// Ordered by descending frequency (a repeat within one member's own list
/// counts once per occurrence); ties break by first occurrence across
/// `includes_per_member`, in the order given. Returns an empty list if no
/// member's source directly `#include`s anything by angle bracket at all --
/// callers must skip PCH acceleration entirely for such a class
/// (plan/codekb.md item 30: "if the scan yields zero includes, skip PCH for
/// that class").
pub(super) fn synthesize_prefix_header(includes_per_member: &[Vec<String>]) -> Vec<String> {
    let mut first_seen_order: Vec<String> = Vec::new();
    let mut counts: HashMap<String, usize> = HashMap::new();
    for member_includes in includes_per_member {
        for include in member_includes {
            let count = counts.entry(include.clone()).or_insert(0);
            if *count == 0 {
                first_seen_order.push(include.clone());
            }
            *count = count.saturating_add(1);
        }
    }

    let mut ordered: Vec<(usize, String)> = first_seen_order.into_iter().enumerate().collect();
    ordered.sort_by(|(position_a, include_a), (position_b, include_b)| {
        let count_a = counts.get(include_a).copied().unwrap_or(0);
        let count_b = counts.get(include_b).copied().unwrap_or(0);
        count_b.cmp(&count_a).then(position_a.cmp(position_b))
    });
    ordered.into_iter().map(|(_, include)| include).collect()
}

/// Renders `includes` (already ordered and deduplicated by
/// [`synthesize_prefix_header`]) as prefix-header source text: one
/// `#include <...>` per line, in order.
pub(super) fn render_prefix_header(includes: &[String]) -> String {
    let mut text = String::new();
    for include in includes {
        text.push_str("#include <");
        text.push_str(include);
        text.push_str(">\n");
    }
    text
}

/// A run-scoped scratch directory for this update's PCH files
/// (plan/codekb.md item 30: "PCHs live only for this update run"), created
/// lazily under `<repo>/.codekb/cache/pch-run-<pid>/` (a sibling of
/// [`RepoRoot::graph_cache_dir`]'s own on-disk cache, under the same
/// non-authoritative cache root) the first time a PCH build is actually
/// attempted.
///
/// [`Drop`] removes the whole directory best-effort: a failure there is
/// logged and otherwise ignored -- `Drop` cannot return a `Result`, and
/// every individual `.pch`/prefix-header file this directory holds is
/// itself only a disk-usage optimization by the time the run ends (see
/// [`PchScheduler::note_ingested`]), never correctness-bearing, so a
/// leftover scratch directory after a hard failure costs disk space, not
/// wrong facts.
struct PchScratchDir {
    path: PathBuf,
}

impl PchScratchDir {
    fn create(repo: &RepoRoot) -> std::io::Result<Self> {
        let path = repo
            .graph_cache_dir()
            .join(format!("pch-run-{}", std::process::id()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }

    fn path(&self) -> &Path {
        &self.path
    }
}

impl Drop for PchScratchDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            println!(
                "warning: failed to remove PCH scratch directory {}: {err}",
                self.path.display()
            );
        }
    }
}

/// Per-class PCH build state [`PchScheduler`] tracks.
#[derive(Debug)]
enum ClassState {
    /// Not yet attempted.
    Pending,
    /// Built successfully; extraction for this class's members passes this
    /// path to `--pch`.
    Built(PathBuf),
    /// A build was attempted and failed, or the class's members had no
    /// angle-bracket include to build a prefix header from at all --
    /// extraction proceeds without a PCH, and this class is never retried.
    Unavailable,
}

/// The outcome of attempting to build one class's shared PCH
/// ([`build_one_class`]).
enum ClassBuildOutcome {
    Built(PathBuf),
    /// No member's source directly `#include`s anything by angle bracket,
    /// so there is nothing to build a prefix header from -- not a failure,
    /// just nothing to accelerate.
    Skipped,
    Failed(String),
}

/// Schedules and tracks PCH builds for one `codekb update` C++ extraction
/// phase (plan/codekb.md item 30, Stage 2). Constructed once per
/// [`super::materialize_cxx`] call via [`Self::plan`]; [`PchMode::Off`] (or
/// zero eligible classes) makes every method here a no-op.
pub(super) struct PchScheduler {
    classes: Vec<PchClass>,
    /// Extract-decided entry index -> index into `classes`, for every
    /// member of an eligible class.
    member_class: HashMap<usize, usize>,
    state: Vec<ClassState>,
    /// Members of each class not yet ingested (plan/codekb.md item 30's
    /// per-class refcount); the class's `.pch` file is deleted the moment
    /// this reaches zero (see [`Self::note_ingested`]).
    remaining_members: Vec<usize>,
    scratch: Option<PchScratchDir>,
    scratch_attempted: bool,
    built_count: usize,
    failed_count: usize,
    build_duration: Duration,
}

impl PchScheduler {
    /// Plans this run's PCH classes from `contexts`/`entries` (the same
    /// index space [`super::CxxDecisionSet`] uses): every Extract-decided
    /// entry whose main file has an eligible extension
    /// ([`is_eligible_extension`]) is grouped by
    /// [`CxxBuildContext::pch_compat_key`] via [`plan_classes`]. Pure and
    /// infallible: no filesystem or driver access happens until
    /// [`Self::build_missing`] is actually called.
    pub(super) fn plan(
        mode: PchMode,
        contexts: &[CxxBuildContext],
        entries: &[CxxDecisionEntry],
    ) -> Self {
        let mut classes = Vec::new();
        if !matches!(mode, PchMode::Off) {
            let candidates: Vec<(usize, String)> = entries
                .iter()
                .enumerate()
                .filter(|(_, entry)| matches!(entry.decision, ShardDecision::Extract { .. }))
                .filter_map(|(index, _)| {
                    let context = contexts.get(index)?;
                    is_eligible_extension(&context.main_file)
                        .then(|| (index, context.pch_compat_key()))
                })
                .collect();
            classes = plan_classes(&candidates, MIN_CLASS_MEMBERS);
        }

        let mut member_class = HashMap::new();
        for (class_index, class) in classes.iter().enumerate() {
            for &member in &class.members {
                member_class.insert(member, class_index);
            }
        }
        let remaining_members = classes.iter().map(|class| class.members.len()).collect();
        let state = classes.iter().map(|_| ClassState::Pending).collect();

        Self {
            classes,
            member_class,
            state,
            remaining_members,
            scratch: None,
            scratch_attempted: false,
            built_count: 0,
            failed_count: 0,
            build_duration: Duration::ZERO,
        }
    }

    /// The class index (into this scheduler's own planned classes) that
    /// `member_index` belongs to, if any.
    fn class_of(&self, member_index: usize) -> Option<usize> {
        self.member_class.get(&member_index).copied()
    }

    /// Every distinct, not-yet-attempted class that at least one member of
    /// `window` belongs to, in first-occurrence order.
    pub(super) fn classes_needing_build(&self, window: &[usize]) -> Vec<usize> {
        let mut seen = std::collections::HashSet::new();
        let mut result = Vec::new();
        for &member in window {
            let Some(class_index) = self.class_of(member) else {
                continue;
            };
            if matches!(self.state.get(class_index), Some(ClassState::Pending))
                && seen.insert(class_index)
            {
                result.push(class_index);
            }
        }
        result
    }

    /// The already-built PCH path for `member_index`'s class, if any.
    pub(super) fn pch_path_for(&self, member_index: usize) -> Option<&Path> {
        let class_index = self.class_of(member_index)?;
        match self.state.get(class_index)? {
            ClassState::Built(path) => Some(path.as_path()),
            ClassState::Pending | ClassState::Unavailable => None,
        }
    }

    /// Ensures the run-scoped scratch directory exists, creating it lazily
    /// on first use. `None` means it could not be created (or creation was
    /// already tried and failed once this run) -- PCH acceleration is
    /// disabled for the remainder of this update in that case, exactly as
    /// if `cxx.pch = "off"` had been configured.
    fn ensure_scratch(&mut self, repo: &RepoRoot) -> Option<PathBuf> {
        if self.scratch.is_none() && !self.scratch_attempted {
            self.scratch_attempted = true;
            match PchScratchDir::create(repo) {
                Ok(dir) => self.scratch = Some(dir),
                Err(err) => {
                    println!(
                        "warning: could not create the PCH scratch directory ({err}); \
                         continuing without PCH acceleration for this update"
                    );
                }
            }
        }
        self.scratch.as_ref().map(|dir| dir.path().to_path_buf())
    }

    /// Builds a shared PCH for every class in `class_indices` that is not
    /// yet attempted, in parallel across up to `job_budget` threads at a
    /// time (plan/codekb.md item 30 Stage 2's "before dispatching a
    /// window" step). A build failure -- or a class whose members' sources
    /// contain no angle includes at all -- marks that class
    /// [`ClassState::Unavailable`] and is never retried; extraction for its
    /// members simply proceeds without a PCH (this module's own doc
    /// comment: PCH is a pure accelerator).
    ///
    /// # Errors
    ///
    /// Returns [`CliError::CountOverflow`] if this scheduler's own
    /// built/failed tallies would overflow `usize` -- not expected in
    /// practice, but modeled per this project's hardening rules rather than
    /// using unchecked arithmetic.
    pub(super) fn build_missing(
        &mut self,
        repo: &RepoRoot,
        driver: &DriverConfig,
        contexts: &[CxxBuildContext],
        entries: &[CxxDecisionEntry],
        class_indices: &[usize],
        job_budget: usize,
    ) -> Result<(), CliError> {
        if class_indices.is_empty() {
            return Ok(());
        }

        let Some(scratch_dir) = self.ensure_scratch(repo) else {
            for &class_index in class_indices {
                self.mark_unavailable(class_index);
                increment(&mut self.failed_count)?;
            }
            return Ok(());
        };

        let started = Instant::now();
        let window_size = job_budget.max(1);
        for chunk in class_indices.chunks(window_size) {
            let outcomes: Vec<(usize, ClassBuildOutcome)> = thread::scope(|scope| {
                let handles: Vec<(usize, thread::ScopedJoinHandle<'_, ClassBuildOutcome>)> = chunk
                    .iter()
                    .filter_map(|&class_index| {
                        let class = self.classes.get(class_index)?.clone();
                        let scratch_dir = scratch_dir.clone();
                        let handle = scope.spawn(move || {
                            build_one_class(driver, contexts, entries, &scratch_dir, &class)
                        });
                        Some((class_index, handle))
                    })
                    .collect();
                handles
                    .into_iter()
                    .map(|(class_index, handle)| {
                        let outcome = handle.join().unwrap_or_else(|payload| {
                            ClassBuildOutcome::Failed(format!(
                                "PCH build worker thread panicked: {}",
                                panic_message(payload.as_ref())
                            ))
                        });
                        (class_index, outcome)
                    })
                    .collect()
            });
            for (class_index, outcome) in outcomes {
                self.apply_outcome(class_index, outcome)?;
            }
        }
        self.build_duration = self.build_duration.saturating_add(started.elapsed());
        Ok(())
    }

    fn mark_unavailable(&mut self, class_index: usize) {
        if let Some(state) = self.state.get_mut(class_index) {
            *state = ClassState::Unavailable;
        }
    }

    fn apply_outcome(
        &mut self,
        class_index: usize,
        outcome: ClassBuildOutcome,
    ) -> Result<(), CliError> {
        match outcome {
            ClassBuildOutcome::Built(path) => {
                if let Some(state) = self.state.get_mut(class_index) {
                    *state = ClassState::Built(path);
                }
                increment(&mut self.built_count)?;
            }
            ClassBuildOutcome::Skipped => {
                self.mark_unavailable(class_index);
            }
            ClassBuildOutcome::Failed(reason) => {
                self.mark_unavailable(class_index);
                increment(&mut self.failed_count)?;
                let compat_key = self
                    .classes
                    .get(class_index)
                    .map_or("<unknown>", |class| class.compat_key.as_str());
                println!(
                    "warning: PCH build failed for flag-compatibility class {compat_key} \
                     ({reason}); its members will be extracted without a PCH"
                );
            }
        }
        Ok(())
    }

    /// Records that `member_index`'s own extraction has been ingested. Once
    /// every member of its class has been (this class's refcount reaching
    /// zero), that class's `.pch` file is deleted eagerly -- an eager
    /// disk-usage optimization, not the run's actual cleanup guarantee
    /// (that is [`PchScratchDir`]'s own `Drop`, which removes the whole
    /// scratch directory unconditionally at the end of the run) -- so a
    /// failure to remove the file here is logged and otherwise ignored.
    pub(super) fn note_ingested(&mut self, member_index: usize) {
        let Some(class_index) = self.class_of(member_index) else {
            return;
        };
        let Some(remaining) = self.remaining_members.get_mut(class_index) else {
            return;
        };
        // Each class's refcount starts at `members.len()` and this is
        // called at most once per member (`materialize_cxx`'s sequential
        // ingest loop calls it right after that member's own successful
        // ingestion), so this never underflows in correct operation. A
        // hypothetical double-call leaves the count and file alone rather
        // than attempting a second removal.
        let Some(next) = remaining.checked_sub(1) else {
            return;
        };
        *remaining = next;
        if next > 0 {
            return;
        }
        if let Some(ClassState::Built(path)) = self.state.get(class_index) {
            let path = path.clone();
            if let Err(err) = fs::remove_file(&path) {
                println!(
                    "warning: failed to remove PCH file {} after its last member was \
                     ingested: {err}",
                    path.display()
                );
            }
        }
    }

    pub(super) fn built_count(&self) -> usize {
        self.built_count
    }

    pub(super) fn failed_count(&self) -> usize {
        self.failed_count
    }

    pub(super) fn build_duration(&self) -> Duration {
        self.build_duration
    }
}

/// Builds one class's shared PCH: reads every member's main-file source
/// text, synthesizes its external-only prefix header (angle includes only
/// -- see [`scan_angle_includes`]'s doc comment for why that is a
/// correctness requirement, not a heuristic), writes it under
/// `scratch_dir`, and runs [`codekb_extract_cxx::run_emit_pch`] against the
/// class's representative member (its first, per [`PchClass::members`]'s
/// first-occurrence ordering).
///
/// A member whose source cannot be read contributes no includes rather than
/// failing the whole class outright: `main_file` existence/readability is
/// re-checked (and, if missing, counted) by [`super::record_main_file`]
/// once this class's members reach `materialize_cxx`'s own sequential
/// ingest loop, so this function degrades gracefully instead of duplicating
/// that check.
fn build_one_class(
    driver: &DriverConfig,
    contexts: &[CxxBuildContext],
    entries: &[CxxDecisionEntry],
    scratch_dir: &Path,
    class: &PchClass,
) -> ClassBuildOutcome {
    let mut includes_per_member = Vec::with_capacity(class.members.len());
    for &member in &class.members {
        let Some(context) = contexts.get(member) else {
            continue;
        };
        match fs::read_to_string(&context.main_file) {
            Ok(text) => includes_per_member.push(scan_angle_includes(&text)),
            Err(_) => includes_per_member.push(Vec::new()),
        }
    }

    let includes = synthesize_prefix_header(&includes_per_member);
    if includes.is_empty() {
        return ClassBuildOutcome::Skipped;
    }

    let Some(&representative) = class.members.first() else {
        return ClassBuildOutcome::Skipped;
    };
    let Some(context) = contexts.get(representative) else {
        return ClassBuildOutcome::Failed(
            "representative translation unit index out of bounds".to_owned(),
        );
    };
    let Some(entry) = entries.get(representative) else {
        return ClassBuildOutcome::Failed(
            "representative decision-entry index out of bounds".to_owned(),
        );
    };

    let prefix_header_path = scratch_dir.join(format!("{}.hpp", class.compat_key));
    if let Err(err) = fs::write(&prefix_header_path, render_prefix_header(&includes)) {
        return ClassBuildOutcome::Failed(format!("failed to write prefix header: {err}"));
    }

    let pch_out = scratch_dir.join(format!("{}.pch", class.compat_key));
    match codekb_extract_cxx::run_emit_pch(
        driver,
        &entry.source,
        &context.main_file,
        &prefix_header_path,
        &pch_out,
    ) {
        Ok(()) => ClassBuildOutcome::Built(pch_out),
        Err(err) => ClassBuildOutcome::Failed(err.to_string()),
    }
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "test code"
)]
mod tests {
    use super::*;

    // -------------------------------------------------------------------
    // is_eligible_extension
    // -------------------------------------------------------------------

    #[test]
    fn eligible_extensions_are_accepted() {
        for ext in ["cpp", "cc", "cxx", "C"] {
            assert!(is_eligible_extension(&PathBuf::from(format!("a.{ext}"))));
        }
    }

    #[test]
    fn plain_c_extension_is_not_eligible() {
        assert!(!is_eligible_extension(&PathBuf::from("a.c")));
    }

    #[test]
    fn header_extension_is_not_eligible() {
        assert!(!is_eligible_extension(&PathBuf::from("a.hpp")));
    }

    // -------------------------------------------------------------------
    // plan_classes / threshold filtering
    // -------------------------------------------------------------------

    #[test]
    fn classes_below_threshold_are_dropped() {
        let candidates = vec![
            (0, "key-a".to_owned()),
            (1, "key-a".to_owned()),
            (2, "key-b".to_owned()),
        ];
        let classes = plan_classes(&candidates, 3);
        assert!(
            classes.is_empty(),
            "no class here reaches 3 members, so none should be planned"
        );
    }

    #[test]
    fn classes_meeting_threshold_are_kept_in_first_occurrence_order() {
        let candidates = vec![
            (0, "key-b".to_owned()),
            (1, "key-a".to_owned()),
            (2, "key-b".to_owned()),
            (3, "key-a".to_owned()),
            (4, "key-b".to_owned()),
            (5, "key-a".to_owned()),
        ];
        let classes = plan_classes(&candidates, 3);
        assert_eq!(classes.len(), 2);
        assert_eq!(classes[0].compat_key, "key-b");
        assert_eq!(classes[0].members, vec![0, 2, 4]);
        assert_eq!(classes[1].compat_key, "key-a");
        assert_eq!(classes[1].members, vec![1, 3, 5]);
    }

    #[test]
    fn incremental_sized_class_falls_under_the_default_threshold() {
        // Exactly the scenario plan/codekb.md item 30 calls out: an
        // incremental update that only re-extracts 1-2 translation units
        // must not build a PCH for them.
        let candidates = vec![(0, "key".to_owned()), (1, "key".to_owned())];
        let classes = plan_classes(&candidates, MIN_CLASS_MEMBERS);
        assert!(classes.is_empty());
    }

    // -------------------------------------------------------------------
    // scan_angle_includes
    // -------------------------------------------------------------------

    #[test]
    fn angle_includes_are_found_in_order() {
        let source = "#include <a.hpp>\n#include <b.hpp>\n";
        assert_eq!(scan_angle_includes(source), vec!["a.hpp", "b.hpp"]);
    }

    #[test]
    fn quote_includes_are_excluded() {
        let source = "#include \"local.hpp\"\n#include <external.hpp>\n";
        assert_eq!(scan_angle_includes(source), vec!["external.hpp"]);
    }

    #[test]
    fn whitespace_variants_are_tolerated() {
        let source = "#  include   <a.hpp>\n#\tinclude<b.hpp>\n";
        assert_eq!(scan_angle_includes(source), vec!["a.hpp", "b.hpp"]);
    }

    #[test]
    fn indented_include_is_found() {
        let source = "  #include <a.hpp>\n";
        assert_eq!(scan_angle_includes(source), vec!["a.hpp"]);
    }

    #[test]
    fn lookalike_directive_is_not_matched() {
        let source = "#includefoo <a.hpp>\n";
        assert!(scan_angle_includes(source).is_empty());
    }

    #[test]
    fn no_includes_at_all_yields_empty() {
        let source = "int main() { return 0; }\n";
        assert!(scan_angle_includes(source).is_empty());
    }

    // -------------------------------------------------------------------
    // synthesize_prefix_header
    // -------------------------------------------------------------------

    #[test]
    fn synthesis_orders_by_descending_frequency() {
        let per_member = vec![
            vec!["a.hpp".to_owned(), "b.hpp".to_owned()],
            vec!["b.hpp".to_owned()],
            vec!["b.hpp".to_owned(), "a.hpp".to_owned()],
        ];
        // b.hpp: 3 occurrences, a.hpp: 2 occurrences.
        assert_eq!(
            synthesize_prefix_header(&per_member),
            vec!["b.hpp".to_owned(), "a.hpp".to_owned()]
        );
    }

    #[test]
    fn synthesis_breaks_ties_by_first_occurrence() {
        let per_member = vec![vec!["a.hpp".to_owned()], vec!["b.hpp".to_owned()]];
        assert_eq!(
            synthesize_prefix_header(&per_member),
            vec!["a.hpp".to_owned(), "b.hpp".to_owned()]
        );
    }

    #[test]
    fn synthesis_deduplicates() {
        let per_member = vec![
            vec!["a.hpp".to_owned(), "a.hpp".to_owned()],
            vec!["a.hpp".to_owned()],
        ];
        assert_eq!(
            synthesize_prefix_header(&per_member),
            vec!["a.hpp".to_owned()]
        );
    }

    #[test]
    fn synthesis_of_no_includes_is_empty() {
        let per_member: Vec<Vec<String>> = vec![Vec::new(), Vec::new()];
        assert!(synthesize_prefix_header(&per_member).is_empty());
    }

    #[test]
    fn render_prefix_header_emits_one_include_per_line() {
        let includes = vec!["a.hpp".to_owned(), "b.hpp".to_owned()];
        assert_eq!(
            render_prefix_header(&includes),
            "#include <a.hpp>\n#include <b.hpp>\n"
        );
    }

    // -------------------------------------------------------------------
    // PchScheduler refcount / eager-delete bookkeeping (pure logic parts,
    // no driver involved -- state is constructed directly).
    // -------------------------------------------------------------------

    fn scheduler_with_one_built_class(pch_path: PathBuf, member_count: usize) -> PchScheduler {
        let members: Vec<usize> = (0..member_count).collect();
        let mut member_class = HashMap::new();
        for &member in &members {
            member_class.insert(member, 0);
        }
        PchScheduler {
            classes: vec![PchClass {
                compat_key: "key".to_owned(),
                members: members.clone(),
            }],
            member_class,
            state: vec![ClassState::Built(pch_path)],
            remaining_members: vec![member_count],
            scratch: None,
            scratch_attempted: true,
            built_count: 1,
            failed_count: 0,
            build_duration: Duration::ZERO,
        }
    }

    fn scratch_test_file(tag: &str) -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "codekb-cli-pch-refcount-test-{tag}-{}.pch",
            std::process::id()
        ));
        fs::write(&path, b"fake pch bytes").unwrap();
        path
    }

    #[test]
    fn pch_file_is_not_deleted_before_the_last_member_is_ingested() {
        let pch_path = scratch_test_file("not-last");
        let mut scheduler = scheduler_with_one_built_class(pch_path.clone(), 3);

        scheduler.note_ingested(0);
        scheduler.note_ingested(1);
        assert!(
            pch_path.is_file(),
            "the pch file must survive until every member has been ingested"
        );

        // cleanup regardless of assertion outcome above
        scheduler.note_ingested(2);
        match fs::remove_file(&pch_path) {
            Ok(()) | Err(_) => {}
        }
    }

    #[test]
    fn pch_file_is_deleted_eagerly_after_the_last_member_is_ingested() {
        let pch_path = scratch_test_file("last");
        let mut scheduler = scheduler_with_one_built_class(pch_path.clone(), 2);

        scheduler.note_ingested(0);
        assert!(pch_path.is_file());
        scheduler.note_ingested(1);
        assert!(
            !pch_path.is_file(),
            "the pch file must be removed as soon as its last member is ingested"
        );
    }

    #[test]
    fn note_ingested_on_an_unrelated_member_is_a_no_op() {
        let pch_path = scratch_test_file("unrelated");
        let mut scheduler = scheduler_with_one_built_class(pch_path.clone(), 1);

        // Index 99 belongs to no class in this scheduler.
        scheduler.note_ingested(99);
        assert!(pch_path.is_file());

        scheduler.note_ingested(0);
        match fs::remove_file(&pch_path) {
            Ok(()) | Err(_) => {}
        }
    }

    #[test]
    fn classes_needing_build_skips_already_attempted_classes() {
        let mut member_class = HashMap::new();
        member_class.insert(0, 0);
        member_class.insert(1, 0);
        let scheduler = PchScheduler {
            classes: vec![PchClass {
                compat_key: "key".to_owned(),
                members: vec![0, 1],
            }],
            member_class,
            state: vec![ClassState::Unavailable],
            remaining_members: vec![2],
            scratch: None,
            scratch_attempted: true,
            built_count: 0,
            failed_count: 1,
            build_duration: Duration::ZERO,
        };
        assert!(scheduler.classes_needing_build(&[0, 1]).is_empty());
    }

    #[test]
    fn classes_needing_build_dedupes_across_a_window() {
        let mut member_class = HashMap::new();
        member_class.insert(0, 0);
        member_class.insert(1, 0);
        let scheduler = PchScheduler {
            classes: vec![PchClass {
                compat_key: "key".to_owned(),
                members: vec![0, 1],
            }],
            member_class,
            state: vec![ClassState::Pending],
            remaining_members: vec![2],
            scratch: None,
            scratch_attempted: false,
            built_count: 0,
            failed_count: 0,
            build_duration: Duration::ZERO,
        };
        assert_eq!(scheduler.classes_needing_build(&[0, 1]), vec![0]);
    }
}
