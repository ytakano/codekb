//! Flag normalization: turns one compile command's `argv` into a
//! [`CxxBuildContext`] (plan/codekb.md Phase 1 and Phase 3's
//! flag-normalization bullet; docs/semantic-model.md section 2.1).
//!
//! Injecting sysroot and builtin include paths is explicitly *not* done
//! here: plan/codekb.md Phase 3 assigns that to the Clang driver itself.
//! This module only normalizes and records what the compilation database
//! already says.

use std::path::{Path, PathBuf};

use crate::context::{CxxBuildContext, Define, DriverMode, IncludeDir, IncludeKind};
use crate::error::CompileCommandsError;

/// GCC-only flags that Clang rejects outright and that carry no semantic
/// meaning for extraction, so they are dropped rather than translated.
/// This list is deliberately conservative: it grows as real-world
/// `compile_commands.json` files surface more GCC-only flags that need
/// removal.
pub const REMOVED_GCC_ONLY: &[&str] = &[
    "-fno-canonical-system-headers",
    "-fstack-usage",
    "-fconserve-stack",
    "-mno-avx256-split-unaligned-load",
    "-mno-avx256-split-unaligned-store",
];

/// Exact (no attached value) dependency-generation flags Clang either
/// rejects or that are irrelevant to semantic extraction.
const DEPENDENCY_FLAGS_NO_VALUE: &[&str] = &["-M", "-MM", "-MG", "-MP", "-MD", "-MMD"];

/// Dependency-generation flags that consume the next token as a value.
const DEPENDENCY_FLAGS_WITH_VALUE: &[&str] = &["-MF", "-MT", "-MQ"];

#[derive(Debug, Default)]
struct Accumulator {
    language_standard: Option<String>,
    target_triple: Option<String>,
    sysroot: Option<PathBuf>,
    include_dirs: Vec<IncludeDir>,
    defines: Vec<Define>,
    module_flags: Vec<String>,
    other_flags: Vec<String>,
    removed_flags: Vec<String>,
    driver_override: Option<DriverMode>,
}

fn driver_mode_from_basename(compiler: &str) -> DriverMode {
    let base = Path::new(compiler)
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(compiler);
    if base.contains("clang++") || base.contains("g++") || base.contains("c++") {
        DriverMode::Cxx
    } else {
        DriverMode::C
    }
}

/// Resolve the driver mode implied by an `-x <language>` value (for
/// example `c++`, `c++-header`, `c`, `c-header`, `assembler-with-cpp`).
fn driver_mode_from_language_flag(value: &str) -> DriverMode {
    if value.starts_with("c++") {
        DriverMode::Cxx
    } else {
        DriverMode::C
    }
}

/// Resolve the driver mode implied by a `--driver-mode=<mode>` value (for
/// example `gcc`, `g++`, `cc`, `c++`).
fn driver_mode_from_driver_mode_flag(value: &str) -> DriverMode {
    if value.contains("++") {
        DriverMode::Cxx
    } else {
        DriverMode::C
    }
}

/// Resolve `file` against `working_directory` when `file` is relative,
/// matching docs/semantic-model.md section 2.1's `main_file` field.
fn absolutize(working_directory: &Path, file: &str) -> PathBuf {
    let candidate = Path::new(file);
    if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        working_directory.join(candidate)
    }
}

/// Consume the token at `*idx` as the value for `flag`, advancing `*idx`
/// past it.
///
/// # Errors
///
/// Returns [`CompileCommandsError::UnsupportedEntry`] if there is no token
/// left to consume, or if advancing the index would overflow `usize`.
fn next_value(
    tokens: &[String],
    idx: &mut usize,
    flag: &str,
    file: &str,
) -> Result<String, CompileCommandsError> {
    let value = tokens
        .get(*idx)
        .ok_or_else(|| CompileCommandsError::UnsupportedEntry {
            file: file.to_owned(),
            reason: format!("flag `{flag}` expects a value but none follows"),
        })?
        .clone();
    *idx = idx
        .checked_add(1)
        .ok_or_else(|| CompileCommandsError::UnsupportedEntry {
            file: file.to_owned(),
            reason: "argument index overflowed".to_owned(),
        })?;
    Ok(value)
}

/// Handle a flag that consumes the next token as its value (or, for the
/// dependency-generation flags, one that never does), returning whether
/// `arg` matched one of them.
///
/// # Errors
///
/// Returns [`CompileCommandsError::UnsupportedEntry`] if `arg` requires a
/// value that is not present.
fn handle_value_flag(
    arg: &str,
    tokens: &[String],
    idx: &mut usize,
    file_for_errors: &str,
    acc: &mut Accumulator,
) -> Result<bool, CompileCommandsError> {
    if DEPENDENCY_FLAGS_NO_VALUE.contains(&arg) {
        acc.removed_flags.push(arg.to_owned());
        return Ok(true);
    }
    if DEPENDENCY_FLAGS_WITH_VALUE.contains(&arg) {
        let value = next_value(tokens, idx, arg, file_for_errors)?;
        acc.removed_flags.push(arg.to_owned());
        acc.removed_flags.push(value);
        return Ok(true);
    }

    match arg {
        "-c" => acc.removed_flags.push(arg.to_owned()),
        "-o" => {
            let value = next_value(tokens, idx, arg, file_for_errors)?;
            acc.removed_flags.push(arg.to_owned());
            acc.removed_flags.push(value);
        }
        "-target" => {
            acc.target_triple = Some(next_value(tokens, idx, arg, file_for_errors)?);
        }
        "--sysroot" | "-isysroot" => {
            let value = next_value(tokens, idx, arg, file_for_errors)?;
            acc.sysroot = Some(PathBuf::from(value));
        }
        "-I" => {
            let path = PathBuf::from(next_value(tokens, idx, arg, file_for_errors)?);
            acc.include_dirs.push(IncludeDir {
                kind: IncludeKind::Angle,
                path,
            });
        }
        "-iquote" => {
            let path = PathBuf::from(next_value(tokens, idx, arg, file_for_errors)?);
            acc.include_dirs.push(IncludeDir {
                kind: IncludeKind::Quote,
                path,
            });
        }
        "-isystem" => {
            let path = PathBuf::from(next_value(tokens, idx, arg, file_for_errors)?);
            acc.include_dirs.push(IncludeDir {
                kind: IncludeKind::System,
                path,
            });
        }
        "-idirafter" => {
            let path = PathBuf::from(next_value(tokens, idx, arg, file_for_errors)?);
            acc.include_dirs.push(IncludeDir {
                kind: IncludeKind::After,
                path,
            });
        }
        "-D" => {
            let value = next_value(tokens, idx, arg, file_for_errors)?;
            acc.defines.push(Define::Define(value));
        }
        "-U" => {
            let value = next_value(tokens, idx, arg, file_for_errors)?;
            acc.defines.push(Define::Undefine(value));
        }
        "-include" | "-imacros" => {
            let value = next_value(tokens, idx, arg, file_for_errors)?;
            acc.other_flags.push(arg.to_owned());
            acc.other_flags.push(value);
        }
        "-x" => {
            let value = next_value(tokens, idx, arg, file_for_errors)?;
            acc.driver_override = Some(driver_mode_from_language_flag(&value));
            acc.other_flags.push(arg.to_owned());
            acc.other_flags.push(value);
        }
        _ => return Ok(false),
    }
    Ok(true)
}

/// Handle a flag whose value (if any) is attached to it with no separating
/// token (`-Ifoo`, `-std=c++17`, `--target=...`), returning whether `arg`
/// matched one of them.
fn handle_prefix_flag(arg: &str, acc: &mut Accumulator) -> bool {
    if REMOVED_GCC_ONLY.contains(&arg) {
        acc.removed_flags.push(arg.to_owned());
        return true;
    }
    if let Some(value) = arg.strip_prefix("-std=") {
        acc.language_standard = Some(value.to_owned());
        return true;
    }
    if let Some(value) = arg.strip_prefix("--target=") {
        acc.target_triple = Some(value.to_owned());
        return true;
    }
    if let Some(value) = arg.strip_prefix("--sysroot=") {
        acc.sysroot = Some(PathBuf::from(value));
        return true;
    }
    if let Some(value) = arg.strip_prefix("-I") {
        acc.include_dirs.push(IncludeDir {
            kind: IncludeKind::Angle,
            path: PathBuf::from(value),
        });
        return true;
    }
    if let Some(value) = arg.strip_prefix("-D") {
        acc.defines.push(Define::Define(value.to_owned()));
        return true;
    }
    if let Some(value) = arg.strip_prefix("-U") {
        acc.defines.push(Define::Undefine(value.to_owned()));
        return true;
    }
    if arg.starts_with("-fmodule") || arg.starts_with("-fcxx-modules") {
        acc.module_flags.push(arg.to_owned());
        return true;
    }
    if let Some(value) = arg.strip_prefix("--driver-mode=") {
        acc.driver_override = Some(driver_mode_from_driver_mode_flag(value));
        acc.other_flags.push(arg.to_owned());
        return true;
    }
    false
}

/// Normalize `tokens` (a compile command with `argv[0]` already removed)
/// into `acc`.
///
/// Recurses once for `-Wp,<a>,<b>,...`, which unwraps into preprocessor
/// arguments that are re-normalized exactly like top-level flags.
///
/// # Errors
///
/// Returns [`CompileCommandsError::UnsupportedEntry`] if a flag that
/// requires a value has none following it.
fn process_tokens(
    tokens: &[String],
    main_file_display: &str,
    main_file_abs: &Path,
    file_for_errors: &str,
    acc: &mut Accumulator,
) -> Result<(), CompileCommandsError> {
    let mut idx = 0usize;
    while let Some(arg) = tokens.get(idx) {
        idx = idx
            .checked_add(1)
            .ok_or_else(|| CompileCommandsError::UnsupportedEntry {
                file: file_for_errors.to_owned(),
                reason: "argument index overflowed".to_owned(),
            })?;

        if let Some(rest) = arg.strip_prefix("-Wp,") {
            acc.removed_flags.push(arg.clone());
            let parts: Vec<String> = rest.split(',').map(str::to_owned).collect();
            process_tokens(
                &parts,
                main_file_display,
                main_file_abs,
                file_for_errors,
                acc,
            )?;
            continue;
        }
        // Every other `-W...` flag (`-Wa,`/`-Wl,` assembler/linker flags,
        // `-Werror*`, and plain diagnostic flags like `-Wall`) affects only
        // diagnostics, never semantic extraction.
        if arg.starts_with("-W") {
            acc.removed_flags.push(arg.clone());
            continue;
        }

        if handle_value_flag(arg, tokens, &mut idx, file_for_errors, acc)? {
            continue;
        }
        if handle_prefix_flag(arg, acc) {
            continue;
        }

        if !arg.starts_with('-')
            && (arg.as_str() == main_file_display || Path::new(arg.as_str()) == main_file_abs)
        {
            continue;
        }

        acc.other_flags.push(arg.clone());
    }
    Ok(())
}

/// Normalize one compilation-database entry into a [`CxxBuildContext`].
///
/// `argv` is the entry's full command line, including `argv[0]` (the
/// compiler).
///
/// # Errors
///
/// Returns [`CompileCommandsError::EmptyCommand`] if `argv` has no
/// tokens, or [`CompileCommandsError::UnsupportedEntry`] if a flag that
/// requires a value has none following it.
pub(crate) fn build_context(
    directory: &str,
    file: &str,
    output: Option<&str>,
    argv: &[String],
) -> Result<CxxBuildContext, CompileCommandsError> {
    let working_directory = PathBuf::from(directory);
    let main_file = absolutize(&working_directory, file);

    let (compiler_tok, rest) =
        argv.split_first()
            .ok_or_else(|| CompileCommandsError::EmptyCommand {
                file: file.to_owned(),
            })?;
    let compiler = compiler_tok.clone();

    let mut acc = Accumulator::default();
    process_tokens(rest, file, &main_file, file, &mut acc)?;

    let driver_mode = acc
        .driver_override
        .unwrap_or_else(|| driver_mode_from_basename(&compiler));

    Ok(CxxBuildContext {
        main_file,
        working_directory,
        compiler,
        driver_mode,
        language_standard: acc.language_standard,
        target_triple: acc.target_triple,
        sysroot: acc.sysroot,
        include_dirs: acc.include_dirs,
        defines: acc.defines,
        module_flags: acc.module_flags,
        other_flags: acc.other_flags,
        removed_flags: acc.removed_flags,
        output: output.map(PathBuf::from),
    })
}
