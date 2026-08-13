//! The normalized C++ build context (docs/semantic-model.md section 2.1)
//! and its identity hashing and serialization.

use std::path::{Path, PathBuf};

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::error::CompileCommandsError;

/// Which Clang compilation mode a compile command runs in.
///
/// Resolved from the compiler's basename (`g++`/`clang++`/`c++` vs.
/// `gcc`/`clang`/`cc`) unless a `-x <language>` or `--driver-mode=<mode>`
/// flag overrides it (plan/codekb.md Phase 3: "resolve the driver mode").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum DriverMode {
    /// The C++ driver: `clang++`, `g++`, `c++`, or an explicit `-x c++`
    /// / `--driver-mode=g++` override.
    Cxx,
    /// The C driver: `clang`, `gcc`, `cc`, or an explicit `-x c`
    /// / `--driver-mode=gcc` override.
    C,
}

/// The kind of include-search-path flag an [`IncludeDir`] came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum IncludeKind {
    /// `-iquote`: searched only for `#include "..."`.
    Quote,
    /// `-I`: searched for both `#include "..."` and `#include <...>`.
    Angle,
    /// `-isystem`: searched like `-I`, but treated as a system directory
    /// (suppresses warnings, affects `#include_next`).
    System,
    /// `-idirafter`: searched after the normal and system search paths are
    /// exhausted.
    After,
}

/// One include-search-path entry, in the order it appeared on the command
/// line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct IncludeDir {
    /// Which flag produced this entry.
    pub kind: IncludeKind,
    /// The directory, exactly as spelled on the command line (not
    /// resolved against `working_directory`: Clang itself resolves
    /// include paths relative to its own working directory at invocation
    /// time).
    pub path: PathBuf,
}

/// One preprocessor definition or undefinition, in the order it appeared
/// on the command line. Order matters: `-DFOO -UFOO` and `-UFOO -DFOO`
/// have different meanings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Define {
    /// `-D name` or `-D name=value`, stored as the raw `name` or
    /// `name=value` text.
    Define(String),
    /// `-U name`, stored as the raw `name` text.
    Undefine(String),
}

/// A normalized C++ build context: one translation unit under one
/// normalized compile command (docs/semantic-model.md section 2.1).
///
/// Produced by [`crate::load_compilation_database`] from one
/// `compile_commands.json` entry. Flag normalization (GCC-only flag
/// removal, driver-mode resolution) has already happened by the time a
/// value of this type exists, so [`Self::identity_hash`] hashes the
/// command Clang would actually run, per plan/codekb.md Phase 3 and
/// docs/semantic-model.md section 2.1. Injecting sysroot and builtin
/// include paths is explicitly out of scope here: that is the Clang
/// driver's job (plan/codekb.md Phase 3), not ingestion's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CxxBuildContext {
    /// The entry's `file`, made absolute against `working_directory` when
    /// it was recorded as a relative path.
    pub main_file: PathBuf,
    /// The entry's `directory`, exactly as recorded.
    pub working_directory: PathBuf,
    /// `argv[0]` of the compile command, exactly as recorded. Resolving
    /// this to an actual executable (and probing its version) is out of
    /// scope for this crate (plan/codekb.md Phase 3 / extraction
    /// orchestration).
    pub compiler: String,
    /// Resolved compilation mode; see [`DriverMode`].
    pub driver_mode: DriverMode,
    /// The value of the last `-std=...` flag, if any (`-std=` wins,
    /// last one on the command line takes effect, matching Clang/GCC).
    pub language_standard: Option<String>,
    /// `--target=<triple>` or `-target <triple>`, if present.
    pub target_triple: Option<String>,
    /// `--sysroot=<path>`, `--sysroot <path>`, or `-isysroot <path>`, if
    /// present.
    pub sysroot: Option<PathBuf>,
    /// `-iquote`/`-I`/`-isystem`/`-idirafter` entries, in command-line
    /// order.
    pub include_dirs: Vec<IncludeDir>,
    /// `-D`/`-U` entries, in command-line order (mixed defines and
    /// undefines preserve their relative order).
    pub defines: Vec<Define>,
    /// Flags starting with `-fmodule`, `-fmodules`, or `-fcxx-modules`,
    /// kept verbatim and in order.
    pub module_flags: Vec<String>,
    /// Every other flag and positional argument that survives
    /// normalization and is relevant to compilation (this includes
    /// `-include`/`-imacros` and their values, `-x <language>` and its
    /// value, `--driver-mode=...`, and optimization/debug flags: `-O*`
    /// and `-g*` are kept here rather than dropped because they can
    /// change predefined macros such as `__OPTIMIZE__`, which is
    /// semantically visible).
    pub other_flags: Vec<String>,
    /// GCC-only or otherwise irrelevant flags that normalization dropped,
    /// kept only for diagnostics (never part of [`Self::identity_hash`]).
    pub removed_flags: Vec<String>,
    /// The entry's `output` field, if present.
    pub output: Option<PathBuf>,
}

fn driver_mode_tag(mode: DriverMode) -> u8 {
    match mode {
        DriverMode::Cxx => 0,
        DriverMode::C => 1,
    }
}

fn include_kind_tag(kind: IncludeKind) -> u8 {
    match kind {
        IncludeKind::Quote => 0,
        IncludeKind::Angle => 1,
        IncludeKind::System => 2,
        IncludeKind::After => 3,
    }
}

/// Hash the length of a field first so that concatenating two fields can
/// never be confused with one differently-split field (a length-prefixed
/// framing, per docs/semantic-model.md section 2.1's canonicalization
/// requirement).
fn hash_len(hasher: &mut Sha256, len: usize) {
    // `usize` never exceeds 64 bits on any platform this workspace
    // targets; the `u64::MAX` fallback only matters on a hypothetical
    // platform where it does, and only for a field with more than
    // u64::MAX elements.
    let encoded = u64::try_from(len).unwrap_or(u64::MAX);
    hasher.update(encoded.to_le_bytes());
}

fn hash_bytes(hasher: &mut Sha256, bytes: &[u8]) {
    hash_len(hasher, bytes.len());
    hasher.update(bytes);
}

fn hash_str(hasher: &mut Sha256, value: &str) {
    hash_bytes(hasher, value.as_bytes());
}

fn hash_path(hasher: &mut Sha256, value: &Path) {
    hash_str(hasher, &value.to_string_lossy());
}

fn hash_opt_str(hasher: &mut Sha256, value: Option<&str>) {
    match value {
        Some(v) => {
            hasher.update([1u8]);
            hash_str(hasher, v);
        }
        None => hasher.update([0u8]),
    }
}

fn hash_opt_path(hasher: &mut Sha256, value: Option<&Path>) {
    match value {
        Some(v) => {
            hasher.update([1u8]);
            hash_path(hasher, v);
        }
        None => hasher.update([0u8]),
    }
}

const HEX_DIGITS: [u8; 16] = *b"0123456789abcdef";

fn push_hex_byte(out: &mut String, byte: u8) {
    // A fixed shift of 4 on a `u8` can never fail; `unwrap_or` only
    // documents that fact for the type checker.
    let high = byte.checked_shr(4).unwrap_or(0);
    let low = byte & 0x0f;
    let high_char = HEX_DIGITS.get(usize::from(high)).copied().unwrap_or(b'0');
    let low_char = HEX_DIGITS.get(usize::from(low)).copied().unwrap_or(b'0');
    out.push(char::from(high_char));
    out.push(char::from(low_char));
}

/// Hashes every field [`CxxBuildContext::identity_hash`] and
/// [`CxxBuildContext::pch_compat_key`] have in common -- everything except
/// `main_file`/`working_directory` (which only `identity_hash` covers) and
/// `removed_flags`/`output` (which neither covers; see `identity_hash`'s
/// doc comment for why). Factored out so both hashes provably agree on how
/// every shared field is encoded, rather than keeping two hand-written
/// copies of the same field list in sync by hand.
fn hash_flags(hasher: &mut Sha256, ctx: &CxxBuildContext) {
    hash_str(hasher, &ctx.compiler);
    hasher.update([driver_mode_tag(ctx.driver_mode)]);
    hash_opt_str(hasher, ctx.language_standard.as_deref());
    hash_opt_str(hasher, ctx.target_triple.as_deref());
    hash_opt_path(hasher, ctx.sysroot.as_deref());

    hash_len(hasher, ctx.include_dirs.len());
    for include in &ctx.include_dirs {
        hasher.update([include_kind_tag(include.kind)]);
        hash_path(hasher, &include.path);
    }

    hash_len(hasher, ctx.defines.len());
    for define in &ctx.defines {
        match define {
            Define::Define(name) => {
                hasher.update([0u8]);
                hash_str(hasher, name);
            }
            Define::Undefine(name) => {
                hasher.update([1u8]);
                hash_str(hasher, name);
            }
        }
    }

    hash_len(hasher, ctx.module_flags.len());
    for flag in &ctx.module_flags {
        hash_str(hasher, flag);
    }

    hash_len(hasher, ctx.other_flags.len());
    for flag in &ctx.other_flags {
        hash_str(hasher, flag);
    }
}

/// Renders a finished [`Sha256`] hasher's digest as a lowercase hex string.
fn digest_to_hex(hasher: Sha256) -> String {
    let digest = hasher.finalize();
    let mut hex = String::with_capacity(digest.len().saturating_mul(2));
    for byte in digest.as_slice() {
        push_hex_byte(&mut hex, *byte);
    }
    hex
}

impl CxxBuildContext {
    /// Compute the docs/semantic-model.md section 2.1 identity hash of
    /// this build context, as a lowercase hex-encoded SHA-256 digest.
    ///
    /// Covers exactly the identity fields section 2.1 lists: `main_file`,
    /// `working_directory`, `compiler`, `driver_mode`,
    /// `language_standard`, `target_triple`, `sysroot`, the ordered
    /// `include_dirs`, the ordered `defines`, `module_flags`, and
    /// `other_flags`. Deliberately excludes `removed_flags` (diagnostics
    /// only, not part of the command Clang runs) and `output` (identifies
    /// where the compiler writes its result, not what it compiles).
    /// Every field is length- or presence-prefixed before its bytes are
    /// hashed, so the concatenation of fields is unambiguous.
    ///
    /// **Distinct from [`Self::pch_compat_key`]**: this hash identifies one
    /// specific translation unit's build (it is keyed on `main_file` and
    /// `working_directory`, which vary per translation unit); the PCH
    /// compatibility key instead groups every translation unit whose flags
    /// are interchangeable for PCH purposes, and deliberately excludes
    /// both those fields. The two must never be confused for one another.
    #[must_use]
    pub fn identity_hash(&self) -> String {
        let mut hasher = Sha256::new();
        hash_path(&mut hasher, &self.main_file);
        hash_path(&mut hasher, &self.working_directory);
        hash_flags(&mut hasher, self);
        digest_to_hex(hasher)
    }

    /// Compute this build context's PCH flag-compatibility key
    /// (plan/codekb.md item 30, PCH acceleration Stage 2), as a lowercase
    /// hex-encoded SHA-256 digest: every translation unit whose build
    /// context shares this key can be accelerated by the same shared PCH,
    /// since everything a PCH built under these flags would need to match
    /// (`compiler`, `driver_mode`, `language_standard`, `target_triple`,
    /// `sysroot`, the ordered `include_dirs`, the ordered `defines`,
    /// `module_flags`, and `other_flags` -- exactly [`Self::identity_hash`]'s
    /// own field list minus the two below) is identical between them.
    ///
    /// **Distinct from [`Self::identity_hash`]**: `identity_hash` identifies
    /// one specific translation unit's build and is keyed on `main_file`
    /// and `working_directory` among other fields; this key is a *grouping*
    /// key over everything else and deliberately excludes both of those --
    /// `main_file` is exactly what varies between translation units of the
    /// same class, and `working_directory` is excluded because it never
    /// affects what a PCH built under this context's flags would contain
    /// (measured on Autoware: every `-I`/`-isystem` entry there is
    /// absolute, so resolving them does not depend on the working
    /// directory). A caller that mixes up these two hashes would either
    /// build a PCH per translation unit (defeating PCH sharing entirely) or
    /// share a PCH across translation units with genuinely different
    /// flags (unsound) -- so this is a separate method, not an alternate
    /// reading of `identity_hash`'s own output.
    #[must_use]
    pub fn pch_compat_key(&self) -> String {
        let mut hasher = Sha256::new();
        hash_flags(&mut hasher, self);
        digest_to_hex(hasher)
    }

    /// Serialize this build context to canonical JSON for storage in
    /// `codekb-store`'s `build_contexts.payload` column.
    ///
    /// Field order is stable because it comes directly from this struct's
    /// declaration order, which `serde`'s derived `Serialize` preserves.
    ///
    /// # Errors
    ///
    /// Returns [`CompileCommandsError::Json`] if serialization fails (for
    /// example, a path on this build context is not valid Unicode).
    pub fn payload_json(&self) -> Result<String, CompileCommandsError> {
        serde_json::to_string(self).map_err(|source| CompileCommandsError::Json {
            path: self.main_file.clone(),
            source: Box::new(source),
        })
    }
}
