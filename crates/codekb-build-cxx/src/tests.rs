#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::indexing_slicing,
    reason = "test code"
)]

use std::path::{Path, PathBuf};

use crate::context::{CxxBuildContext, Define, DriverMode, IncludeDir, IncludeKind};
use crate::database::{load_compilation_database, parse_compilation_database};
use crate::error::CompileCommandsError;
use crate::normalize::{REMOVED_GCC_ONLY, build_context};
use crate::shell::split_shell_words;

fn argv(words: &[&str]) -> Vec<String> {
    words.iter().map(|w| (*w).to_owned()).collect()
}

/// `crates/codekb-build-cxx` -> `crates` -> repo root, matching the
/// convention `codekb-fixtures::repo_root` uses.
fn repo_root() -> PathBuf {
    let manifest = PathBuf::from(env!("CARGO_MANIFEST_DIR"));
    manifest
        .parent()
        .and_then(Path::parent)
        .map(Path::to_path_buf)
        .unwrap_or(manifest)
}

// ---------------------------------------------------------------------
// arguments-form vs. command-form parity
// ---------------------------------------------------------------------

#[test]
fn arguments_and_command_forms_produce_identical_contexts() {
    let from_arguments = argv(&[
        "clang++",
        "-std=c++17",
        "-DFOO=1",
        "-I",
        "include",
        "-c",
        "src/a.cpp",
        "-o",
        "a.o",
    ]);
    let command = r"clang++ -std=c++17 -DFOO=1 -I include -c src/a.cpp -o a.o";
    let from_command = split_shell_words(command).unwrap();
    assert_eq!(from_arguments, from_command);

    let ctx_a = build_context("/repo", "src/a.cpp", None, &from_arguments).unwrap();
    let ctx_b = build_context("/repo", "src/a.cpp", None, &from_command).unwrap();
    assert_eq!(ctx_a, ctx_b);
    assert_eq!(ctx_a.identity_hash(), ctx_b.identity_hash());
}

#[test]
fn command_form_with_quoted_define_matches_arguments_form() {
    let from_arguments = argv(&["clang++", "-DMSG=a b", "-c", "src/a.cpp"]);
    let from_command = split_shell_words(r"clang++ -DMSG='a b' -c src/a.cpp").unwrap();
    assert_eq!(from_arguments, from_command);
}

// ---------------------------------------------------------------------
// -std last-wins
// ---------------------------------------------------------------------

#[test]
fn std_flag_last_one_wins() {
    let args = argv(&["clang++", "-std=c++14", "-std=c++20", "-c", "src/a.cpp"]);
    let ctx = build_context("/repo", "src/a.cpp", None, &args).unwrap();
    assert_eq!(ctx.language_standard.as_deref(), Some("c++20"));
    assert!(!ctx.other_flags.iter().any(|f| f.starts_with("-std=")));
}

// ---------------------------------------------------------------------
// target triple: both spellings
// ---------------------------------------------------------------------

#[test]
fn target_triple_attached_form() {
    let args = argv(&[
        "clang++",
        "--target=x86_64-unknown-linux-gnu",
        "-c",
        "src/a.cpp",
    ]);
    let ctx = build_context("/repo", "src/a.cpp", None, &args).unwrap();
    assert_eq!(
        ctx.target_triple.as_deref(),
        Some("x86_64-unknown-linux-gnu")
    );
    assert!(ctx.other_flags.is_empty());
}

#[test]
fn target_triple_separate_token_form() {
    let args = argv(&[
        "clang++",
        "-target",
        "x86_64-unknown-linux-gnu",
        "-c",
        "src/a.cpp",
    ]);
    let ctx = build_context("/repo", "src/a.cpp", None, &args).unwrap();
    assert_eq!(
        ctx.target_triple.as_deref(),
        Some("x86_64-unknown-linux-gnu")
    );
    assert!(ctx.other_flags.is_empty());
}

// ---------------------------------------------------------------------
// sysroot: all three spellings
// ---------------------------------------------------------------------

#[test]
fn sysroot_all_three_spellings_agree() {
    let attached = argv(&["clang++", "--sysroot=/opt/sysroot", "-c", "src/a.cpp"]);
    let separate = argv(&["clang++", "--sysroot", "/opt/sysroot", "-c", "src/a.cpp"]);
    let isysroot = argv(&["clang++", "-isysroot", "/opt/sysroot", "-c", "src/a.cpp"]);

    for args in [&attached, &separate, &isysroot] {
        let ctx = build_context("/repo", "src/a.cpp", None, args).unwrap();
        assert_eq!(ctx.sysroot, Some(PathBuf::from("/opt/sysroot")));
        assert!(ctx.other_flags.is_empty());
    }
}

// ---------------------------------------------------------------------
// include kinds: ordered and classified
// ---------------------------------------------------------------------

#[test]
fn include_dirs_ordered_and_classified() {
    let args = argv(&[
        "clang++",
        "-iquote",
        "quote_dir",
        "-I",
        "angle_dir",
        "-isystem",
        "system_dir",
        "-idirafter",
        "after_dir",
        "-Iattached_dir",
        "-c",
        "src/a.cpp",
    ]);
    let ctx = build_context("/repo", "src/a.cpp", None, &args).unwrap();
    assert_eq!(
        ctx.include_dirs,
        vec![
            IncludeDir {
                kind: IncludeKind::Quote,
                path: PathBuf::from("quote_dir"),
            },
            IncludeDir {
                kind: IncludeKind::Angle,
                path: PathBuf::from("angle_dir"),
            },
            IncludeDir {
                kind: IncludeKind::System,
                path: PathBuf::from("system_dir"),
            },
            IncludeDir {
                kind: IncludeKind::After,
                path: PathBuf::from("after_dir"),
            },
            IncludeDir {
                kind: IncludeKind::Angle,
                path: PathBuf::from("attached_dir"),
            },
        ]
    );
    assert!(ctx.other_flags.is_empty());
}

// ---------------------------------------------------------------------
// -D/-U order preserved
// ---------------------------------------------------------------------

#[test]
fn defines_and_undefines_preserve_order() {
    let args = argv(&["clang++", "-DA", "-UB", "-DC=1", "-UA", "-c", "src/a.cpp"]);
    let ctx = build_context("/repo", "src/a.cpp", None, &args).unwrap();
    assert_eq!(
        ctx.defines,
        vec![
            Define::Define("A".to_owned()),
            Define::Undefine("B".to_owned()),
            Define::Define("C=1".to_owned()),
            Define::Undefine("A".to_owned()),
        ]
    );
}

// ---------------------------------------------------------------------
// -Wp, unwrapping
// ---------------------------------------------------------------------

#[test]
fn wp_comma_flags_unwrap_into_preprocessor_args() {
    let args = argv(&["clang++", "-Wp,-DFOO=1,-UBAR", "-c", "src/a.cpp"]);
    let ctx = build_context("/repo", "src/a.cpp", None, &args).unwrap();
    assert_eq!(
        ctx.defines,
        vec![
            Define::Define("FOO=1".to_owned()),
            Define::Undefine("BAR".to_owned()),
        ]
    );
    assert!(ctx.removed_flags.iter().any(|f| f == "-Wp,-DFOO=1,-UBAR"));
}

#[test]
fn wa_and_wl_flags_are_dropped() {
    let args = argv(&[
        "clang++",
        "-Wa,--noexecstack",
        "-Wl,-rpath,/lib",
        "-c",
        "src/a.cpp",
    ]);
    let ctx = build_context("/repo", "src/a.cpp", None, &args).unwrap();
    assert!(ctx.other_flags.is_empty());
    assert!(ctx.removed_flags.contains(&"-Wa,--noexecstack".to_owned()));
    assert!(ctx.removed_flags.contains(&"-Wl,-rpath,/lib".to_owned()));
}

#[test]
fn plain_warning_and_werror_flags_are_dropped() {
    let args = argv(&[
        "clang++",
        "-Wall",
        "-Wextra",
        "-Werror",
        "-Werror=unused",
        "-c",
        "src/a.cpp",
    ]);
    let ctx = build_context("/repo", "src/a.cpp", None, &args).unwrap();
    assert!(ctx.other_flags.is_empty());
    for flag in ["-Wall", "-Wextra", "-Werror", "-Werror=unused", "-c"] {
        assert!(
            ctx.removed_flags.iter().any(|f| f == flag),
            "expected {flag:?} in removed_flags, got {:?}",
            ctx.removed_flags
        );
    }
    assert_eq!(ctx.removed_flags.len(), 5);
}

// ---------------------------------------------------------------------
// -MF (and friends) value consumption
// ---------------------------------------------------------------------

#[test]
fn mf_value_does_not_leak_into_other_flags() {
    let args = argv(&[
        "clang++",
        "-MD",
        "-MF",
        "build/a.d",
        "-MT",
        "a.o",
        "-c",
        "src/a.cpp",
    ]);
    let ctx = build_context("/repo", "src/a.cpp", None, &args).unwrap();
    assert!(ctx.other_flags.is_empty());
    assert!(!ctx.removed_flags.iter().any(String::is_empty));
    for token in ["-MD", "-MF", "build/a.d", "-MT", "a.o"] {
        assert!(
            ctx.removed_flags.iter().any(|f| f == token),
            "expected {token:?} in removed_flags, got {:?}",
            ctx.removed_flags
        );
    }
}

// ---------------------------------------------------------------------
// GCC-only flags recorded in removed_flags
// ---------------------------------------------------------------------

#[test]
fn gcc_only_flags_are_removed_and_recorded() {
    for flag in REMOVED_GCC_ONLY {
        let args = argv(&["g++", flag, "-c", "src/a.cpp"]);
        let ctx = build_context("/repo", "src/a.cpp", None, &args).unwrap();
        assert!(
            ctx.other_flags.is_empty(),
            "flag {flag} leaked into other_flags"
        );
        assert!(ctx.removed_flags.contains(&(*flag).to_owned()));
    }
}

// ---------------------------------------------------------------------
// -o and the input file are stripped
// ---------------------------------------------------------------------

#[test]
fn output_flag_and_input_file_are_stripped() {
    let args = argv(&["clang++", "-std=c++17", "-c", "src/a.cpp", "-o", "a.o"]);
    let ctx = build_context("/repo", "src/a.cpp", None, &args).unwrap();
    assert!(!ctx.other_flags.contains(&"-o".to_owned()));
    assert!(!ctx.other_flags.contains(&"a.o".to_owned()));
    assert!(!ctx.other_flags.contains(&"src/a.cpp".to_owned()));
    assert!(!ctx.removed_flags.contains(&"src/a.cpp".to_owned()));
    assert!(ctx.removed_flags.contains(&"-c".to_owned()));
    assert!(ctx.removed_flags.contains(&"-o".to_owned()));
    assert!(ctx.removed_flags.contains(&"a.o".to_owned()));
    assert_eq!(ctx.main_file, PathBuf::from("/repo/src/a.cpp"));
}

// ---------------------------------------------------------------------
// -include / -imacros are kept in other_flags
// ---------------------------------------------------------------------

#[test]
fn include_and_imacros_are_kept_as_two_tokens() {
    let args = argv(&[
        "clang++",
        "-include",
        "prefix.h",
        "-imacros",
        "macros.h",
        "-c",
        "src/a.cpp",
    ]);
    let ctx = build_context("/repo", "src/a.cpp", None, &args).unwrap();
    assert_eq!(
        ctx.other_flags,
        vec![
            "-include".to_owned(),
            "prefix.h".to_owned(),
            "-imacros".to_owned(),
            "macros.h".to_owned(),
        ]
    );
}

// ---------------------------------------------------------------------
// -O*/-g* survive normalization
// ---------------------------------------------------------------------

#[test]
fn optimization_and_debug_flags_survive_in_other_flags() {
    let args = argv(&["clang++", "-O2", "-g", "-c", "src/a.cpp"]);
    let ctx = build_context("/repo", "src/a.cpp", None, &args).unwrap();
    assert_eq!(ctx.other_flags, vec!["-O2".to_owned(), "-g".to_owned()]);
}

// ---------------------------------------------------------------------
// driver mode resolution
// ---------------------------------------------------------------------

#[test]
fn driver_mode_from_basename() {
    let cxx = build_context("/repo", "a.cpp", None, &argv(&["clang++", "-c", "a.cpp"])).unwrap();
    assert_eq!(cxx.driver_mode, DriverMode::Cxx);
    let c = build_context("/repo", "a.c", None, &argv(&["clang", "-c", "a.c"])).unwrap();
    assert_eq!(c.driver_mode, DriverMode::C);
    let gxx = build_context("/repo", "a.cpp", None, &argv(&["g++", "-c", "a.cpp"])).unwrap();
    assert_eq!(gxx.driver_mode, DriverMode::Cxx);
    let gcc = build_context("/repo", "a.c", None, &argv(&["gcc", "-c", "a.c"])).unwrap();
    assert_eq!(gcc.driver_mode, DriverMode::C);
}

#[test]
fn driver_mode_overridden_by_dash_x() {
    let ctx = build_context(
        "/repo",
        "a.c",
        None,
        &argv(&["clang", "-x", "c++", "-c", "a.c"]),
    )
    .unwrap();
    assert_eq!(ctx.driver_mode, DriverMode::Cxx);
}

#[test]
fn driver_mode_overridden_by_driver_mode_flag() {
    let ctx = build_context(
        "/repo",
        "a.c",
        None,
        &argv(&["clang", "--driver-mode=g++", "-c", "a.c"]),
    )
    .unwrap();
    assert_eq!(ctx.driver_mode, DriverMode::Cxx);
}

// ---------------------------------------------------------------------
// identity hash
// ---------------------------------------------------------------------

fn golden_context() -> CxxBuildContext {
    CxxBuildContext {
        main_file: PathBuf::from("/repo/src/main.cpp"),
        working_directory: PathBuf::from("/repo"),
        compiler: "clang++".to_owned(),
        driver_mode: DriverMode::Cxx,
        language_standard: Some("c++17".to_owned()),
        target_triple: Some("x86_64-unknown-linux-gnu".to_owned()),
        sysroot: Some(PathBuf::from("/usr")),
        include_dirs: vec![
            IncludeDir {
                kind: IncludeKind::Angle,
                path: PathBuf::from("/repo/include"),
            },
            IncludeDir {
                kind: IncludeKind::System,
                path: PathBuf::from("/usr/include"),
            },
        ],
        defines: vec![
            Define::Define("NDEBUG".to_owned()),
            Define::Define("VERSION=2".to_owned()),
        ],
        module_flags: Vec::new(),
        other_flags: vec!["-O2".to_owned()],
        removed_flags: Vec::new(),
        output: None,
    }
}

#[test]
fn identity_hash_is_a_stable_golden_value() {
    let expected = "5bfa76fb548d66f2d6dda150d1b5a80a8df49dbbd8c1c7e4361fd042d78edfb8";
    assert_eq!(golden_context().identity_hash(), expected);
}

#[test]
fn identity_hash_differs_when_a_define_changes() {
    let mut changed = golden_context();
    changed.defines.push(Define::Define("EXTRA".to_owned()));
    assert_ne!(golden_context().identity_hash(), changed.identity_hash());
}

#[test]
fn identity_hash_stable_across_repeated_calls() {
    let ctx = golden_context();
    assert_eq!(ctx.identity_hash(), ctx.identity_hash());
}

#[test]
fn identity_hash_differs_for_o2_vs_o0() {
    let mut o2 = golden_context();
    o2.other_flags = vec!["-O2".to_owned()];
    let mut o0 = golden_context();
    o0.other_flags = vec!["-O0".to_owned()];
    assert_ne!(
        o2.identity_hash(),
        o0.identity_hash(),
        "optimization level changes __OPTIMIZE__ and must change identity"
    );
}

#[test]
fn identity_hash_ignores_removed_flags_and_output() {
    let mut a = golden_context();
    let mut b = golden_context();
    a.removed_flags = vec!["-c".to_owned()];
    b.removed_flags = vec!["-c".to_owned(), "-Wall".to_owned()];
    a.output = None;
    b.output = Some(PathBuf::from("a.o"));
    assert_eq!(a.identity_hash(), b.identity_hash());
}

// ---------------------------------------------------------------------
// PCH flag-compatibility key (plan/codekb.md item 30, Stage 2)
// ---------------------------------------------------------------------

#[test]
fn pch_compat_key_is_stable_across_repeated_calls() {
    let ctx = golden_context();
    assert_eq!(ctx.pch_compat_key(), ctx.pch_compat_key());
}

#[test]
fn pch_compat_key_ignores_main_file() {
    let mut a = golden_context();
    let mut b = golden_context();
    a.main_file = PathBuf::from("/repo/src/a.cpp");
    b.main_file = PathBuf::from("/repo/src/completely_different.cpp");
    assert_eq!(
        a.pch_compat_key(),
        b.pch_compat_key(),
        "the compat key must group translation units regardless of their own main_file"
    );
    assert_ne!(
        a.identity_hash(),
        b.identity_hash(),
        "identity_hash, unlike the compat key, must still distinguish them"
    );
}

#[test]
fn pch_compat_key_ignores_working_directory() {
    let mut a = golden_context();
    let mut b = golden_context();
    a.working_directory = PathBuf::from("/repo/build-a");
    b.working_directory = PathBuf::from("/repo/build-b");
    assert_eq!(a.pch_compat_key(), b.pch_compat_key());
}

#[test]
fn pch_compat_key_ignores_removed_flags_and_output() {
    let mut a = golden_context();
    let mut b = golden_context();
    a.removed_flags = vec!["-c".to_owned()];
    b.removed_flags = vec!["-c".to_owned(), "-Wall".to_owned()];
    a.output = None;
    b.output = Some(PathBuf::from("a.o"));
    assert_eq!(a.pch_compat_key(), b.pch_compat_key());
}

#[test]
fn pch_compat_key_differs_when_a_define_changes() {
    let mut changed = golden_context();
    changed.defines.push(Define::Define("EXTRA".to_owned()));
    assert_ne!(golden_context().pch_compat_key(), changed.pch_compat_key());
}

#[test]
fn pch_compat_key_differs_from_identity_hash() {
    let ctx = golden_context();
    assert_ne!(
        ctx.pch_compat_key(),
        ctx.identity_hash(),
        "the compat key and identity_hash must never collide for the same context"
    );
}

#[test]
fn payload_json_round_trips_and_is_stable() {
    let ctx = golden_context();
    let payload = ctx.payload_json().unwrap();
    let again = ctx.payload_json().unwrap();
    assert_eq!(payload, again);
    let value: serde_json::Value = serde_json::from_str(&payload).unwrap();
    assert_eq!(value["compiler"], "clang++");
    assert_eq!(value["driver_mode"], "cxx");
}

// ---------------------------------------------------------------------
// relative file made absolute against directory
// ---------------------------------------------------------------------

#[test]
fn relative_file_is_resolved_against_directory() {
    let ctx = build_context(
        "/repo/build",
        "../src/a.cpp",
        None,
        &argv(&["clang++", "-c", "../src/a.cpp"]),
    )
    .unwrap();
    assert_eq!(ctx.main_file, PathBuf::from("/repo/build/../src/a.cpp"));
}

#[test]
fn relative_directory_is_anchored_at_database_location() {
    let json = r#"[{
        "directory": ".",
        "file": "src/a.cpp",
        "arguments": ["clang++", "-c", "src/a.cpp"]
    }]"#;
    let contexts = parse_compilation_database(json, Path::new("/repo/compile_commands.json"))
        .unwrap()
        .contexts;
    assert_eq!(contexts[0].working_directory, PathBuf::from("/repo/."));
    assert_eq!(contexts[0].main_file, PathBuf::from("/repo/./src/a.cpp"));
}

#[test]
fn absolute_file_is_kept_as_is() {
    let ctx = build_context(
        "/repo",
        "/abs/src/a.cpp",
        None,
        &argv(&["clang++", "-c", "/abs/src/a.cpp"]),
    )
    .unwrap();
    assert_eq!(ctx.main_file, PathBuf::from("/abs/src/a.cpp"));
}

// ---------------------------------------------------------------------
// multi-config and exact-duplicate handling
// ---------------------------------------------------------------------

#[test]
fn multi_config_database_keeps_both_contexts() {
    let json = r#"[
        {"directory": "/repo", "file": "src/a.cpp", "arguments": ["clang++", "-std=c++17", "-c", "src/a.cpp"]},
        {"directory": "/repo", "file": "src/a.cpp", "arguments": ["clang++", "-std=c++20", "-c", "src/a.cpp"]}
    ]"#;
    let contexts = parse_compilation_database(json, Path::new("compile_commands.json"))
        .unwrap()
        .contexts;
    assert_eq!(contexts.len(), 2);
    assert_ne!(contexts[0].identity_hash(), contexts[1].identity_hash());
}

#[test]
fn exact_duplicate_entries_deduplicate() {
    let json = r#"[
        {"directory": "/repo", "file": "src/a.cpp", "arguments": ["clang++", "-std=c++17", "-c", "src/a.cpp"]},
        {"directory": "/repo", "file": "src/a.cpp", "arguments": ["clang++", "-std=c++17", "-c", "src/a.cpp"]}
    ]"#;
    let contexts = parse_compilation_database(json, Path::new("compile_commands.json"))
        .unwrap()
        .contexts;
    assert_eq!(contexts.len(), 1);
}

#[test]
fn command_form_is_supported_end_to_end() {
    let json = r#"[
        {"directory": "/repo", "file": "src/a.cpp", "command": "clang++ -std=c++17 -c src/a.cpp"}
    ]"#;
    let contexts = parse_compilation_database(json, Path::new("compile_commands.json"))
        .unwrap()
        .contexts;
    assert_eq!(contexts.len(), 1);
    assert_eq!(contexts[0].language_standard.as_deref(), Some("c++17"));
}

// ---------------------------------------------------------------------
// assembly source exclusion (plan/codekb.md item 43 DEFECT-A)
// ---------------------------------------------------------------------

/// A `compile_commands.json` with one ordinary `.c`-style entry and one
/// `.S` (uppercase, preprocessed-assembly) entry -- the Linux kernel's
/// `gen_compile_commands.py` shape (`arch/x86/boot/bioscall.S` alongside
/// its C translation units) -- must intern exactly the `.c` entry as a
/// build context and report the `.S` entry as excluded, never as a build
/// context Clang could only ever fail to parse.
#[test]
fn assembly_entry_is_excluded_not_interned() {
    let json = r#"[
        {"directory": "/repo", "file": "src/good.c", "arguments": ["gcc", "-c", "src/good.c"]},
        {"directory": "/repo", "file": "src/bad.S", "arguments": ["gcc", "-c", "src/bad.S"]}
    ]"#;
    let loaded = parse_compilation_database(json, Path::new("compile_commands.json")).unwrap();
    assert_eq!(loaded.contexts.len(), 1);
    assert_eq!(
        loaded.contexts[0].main_file,
        PathBuf::from("/repo/src/good.c")
    );
    assert_eq!(loaded.excluded_assembly, 1);
}

/// Every documented assembler extension (`.S`, `.s`, `.sx`, `.asm`) is
/// excluded, case-sensitively: `.S` (preprocessed) and `.s` (plain) are
/// genuinely distinct GNU conventions and both must be caught.
#[test]
fn every_documented_assembly_extension_is_excluded() {
    let json = r#"[
        {"directory": "/repo", "file": "src/a.S", "arguments": ["gcc", "-c", "src/a.S"]},
        {"directory": "/repo", "file": "src/b.s", "arguments": ["gcc", "-c", "src/b.s"]},
        {"directory": "/repo", "file": "src/c.sx", "arguments": ["gcc", "-c", "src/c.sx"]},
        {"directory": "/repo", "file": "src/d.asm", "arguments": ["gcc", "-c", "src/d.asm"]}
    ]"#;
    let loaded = parse_compilation_database(json, Path::new("compile_commands.json")).unwrap();
    assert!(loaded.contexts.is_empty());
    assert_eq!(loaded.excluded_assembly, 4);
}

/// A capitalized `.ASM`/`.SX`/etc. extension is not one of the exact,
/// case-sensitive spellings this crate recognizes (matching GCC/Clang's own
/// convention, where `.S` vs `.s` is itself case-sensitive) -- documented
/// behavior, not an oversight: `is_assembly_source` never guesses at
/// case-insensitive matching.
#[test]
fn uppercase_asm_extension_is_not_recognized() {
    let json = r#"[
        {"directory": "/repo", "file": "src/weird.ASM", "arguments": ["gcc", "-c", "src/weird.ASM"]}
    ]"#;
    let loaded = parse_compilation_database(json, Path::new("compile_commands.json")).unwrap();
    assert_eq!(loaded.contexts.len(), 1);
    assert_eq!(loaded.excluded_assembly, 0);
}

// ---------------------------------------------------------------------
// real fixtures
// ---------------------------------------------------------------------

#[test]
fn loads_virtual_override_fixture() {
    let fixture_dir = repo_root().join("fixtures/cxx/virtual_override");
    let contexts = load_compilation_database(&fixture_dir.join("compile_commands.json"))
        .unwrap()
        .contexts;
    assert_eq!(contexts.len(), 1);
    // The fixture's relative `directory: "."` is anchored at the database's
    // own location, so the main file is absolute under the fixture dir.
    assert_eq!(
        contexts[0].main_file,
        fixture_dir.join("./src/virtual_override.cpp")
    );
    assert_eq!(contexts[0].language_standard.as_deref(), Some("c++17"));
}

#[test]
fn loads_partial_candidates_fixture() {
    let fixture_dir = repo_root().join("fixtures/cxx/partial_candidates");
    let contexts = load_compilation_database(&fixture_dir.join("compile_commands.json"))
        .unwrap()
        .contexts;
    assert_eq!(contexts.len(), 2);
    assert_eq!(contexts[0].main_file, fixture_dir.join("./src/good.cpp"));
    assert_eq!(contexts[1].main_file, fixture_dir.join("./src/broken.cpp"));
}

// ---------------------------------------------------------------------
// malformed input
// ---------------------------------------------------------------------

#[test]
fn malformed_json_is_reported() {
    let err = parse_compilation_database("{ not valid json", Path::new("compile_commands.json"))
        .unwrap_err();
    assert!(matches!(err, CompileCommandsError::Json { .. }));
}

#[test]
fn missing_required_field_is_reported() {
    let json = r#"[{"directory": "/repo", "arguments": ["clang++", "-c", "a.cpp"]}]"#;
    let err = parse_compilation_database(json, Path::new("compile_commands.json")).unwrap_err();
    assert!(matches!(err, CompileCommandsError::Json { .. }));
}

#[test]
fn entry_without_arguments_or_command_is_unsupported() {
    let json = r#"[{"directory": "/repo", "file": "src/a.cpp"}]"#;
    let err = parse_compilation_database(json, Path::new("compile_commands.json")).unwrap_err();
    assert!(matches!(err, CompileCommandsError::UnsupportedEntry { .. }));
}

#[test]
fn empty_arguments_list_is_an_error() {
    let json = r#"[{"directory": "/repo", "file": "src/a.cpp", "arguments": []}]"#;
    let err = parse_compilation_database(json, Path::new("compile_commands.json")).unwrap_err();
    assert!(matches!(err, CompileCommandsError::EmptyCommand { .. }));
}

#[test]
fn unterminated_quote_in_command_is_unsupported() {
    let json =
        r#"[{"directory": "/repo", "file": "src/a.cpp", "command": "clang++ 'unterminated"}]"#;
    let err = parse_compilation_database(json, Path::new("compile_commands.json")).unwrap_err();
    assert!(matches!(err, CompileCommandsError::UnsupportedEntry { .. }));
}

#[test]
fn flag_missing_required_value_is_unsupported() {
    let args = argv(&["clang++", "-I"]);
    let err = build_context("/repo", "a.cpp", None, &args).unwrap_err();
    assert!(matches!(err, CompileCommandsError::UnsupportedEntry { .. }));
}

#[test]
fn missing_database_file_is_an_io_error() {
    let err =
        load_compilation_database(Path::new("/nonexistent/compile_commands.json")).unwrap_err();
    assert!(matches!(err, CompileCommandsError::Io { .. }));
}

#[test]
fn extra_unknown_fields_are_ignored() {
    let json = r#"[{
        "directory": "/repo",
        "file": "src/a.cpp",
        "arguments": ["clang++", "-c", "src/a.cpp"],
        "vendor_extra_field": {"nested": true}
    }]"#;
    let contexts = parse_compilation_database(json, Path::new("compile_commands.json"))
        .unwrap()
        .contexts;
    assert_eq!(contexts.len(), 1);
}

#[test]
fn output_field_is_recorded() {
    let json = r#"[{
        "directory": "/repo",
        "file": "src/a.cpp",
        "arguments": ["clang++", "-c", "src/a.cpp", "-o", "build/a.o"],
        "output": "build/a.o"
    }]"#;
    let contexts = parse_compilation_database(json, Path::new("compile_commands.json"))
        .unwrap()
        .contexts;
    assert_eq!(contexts[0].output, Some(PathBuf::from("build/a.o")));
}
