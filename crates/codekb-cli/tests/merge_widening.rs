//! Merge-level goldens for Part 3 (merge-time candidate-set widening and
//! degradation): runs a real `codekb init`/`codekb update` (with the real
//! `codekb-clang-driver`) and checks the *merge-time* answer `codekb query`
//! reports, through `--json`, exactly the way an agent would see it.
//!
//! Two scenarios, each requiring facts from more than one build context to
//! see the whole picture -- which is exactly why they could not be asserted
//! at the driver level alone (see `codekb-extract-cxx/tests/golden.rs`'s
//! module doc comment, harness exception 3, for the single-TU exception
//! this resolves):
//!
//! * [`partial_candidates_merge_golden_shows_effective_completeness_partial`]:
//!   `fixtures/cxx/partial_candidates` has one translation unit that fails
//!   to parse (`broken.cpp`, which would have contributed a `Square::area`
//!   override). The other translation unit's candidate-set call site was,
//!   at the driver level, `complete_within_build_context` -- accurate for
//!   that one TU, but the snapshot as a whole has an unindexed context that
//!   could hide an override, so the merge-time answer must degrade it to
//!   `partial` (docs/semantic-model.md section 3.2).
//! * [`cross_tu_override_widens_into_a_cross_context_may_edge`]: a from-scratch
//!   two-TU scratch splitting `fixtures/cxx/virtual_override`'s scenario so
//!   each translation unit only sees one of two sibling overrides of a
//!   shared virtual method; merge-time widening must close the
//!   `overrides` chain across both and add the TU2 override as a
//!   `cross_context` `may` edge on TU1's call site.
//!
//! `BUILD_DRIVER_ONCE`/`driver_binary`/`copy_dir_recursive` are duplicated
//! (rather than factored out) from `tests/cli.rs`/`tests/determinism.rs`'s
//! identical helpers -- an established pattern in this workspace (see
//! either file's doc comment for why).

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::indexing_slicing,
    clippy::panic,
    reason = "test code"
)]

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Once;

use codekb_extract_cxx::DRIVER_ENV_VAR;

static BUILD_DRIVER_ONCE: Once = Once::new();

fn build_driver() {
    let repo_root = codekb_fixtures::repo_root();
    let script = repo_root.join("tools").join("build-clang-driver.sh");
    let status = Command::new("bash")
        .arg(&script)
        .status()
        .unwrap_or_else(|err| panic!("failed to spawn {}: {err}", script.display()));
    assert!(
        status.success(),
        "{} exited with {status}",
        script.display()
    );
}

/// Resolves the real `codekb-clang-driver` binary, building it first (via
/// [`build_driver`]) if neither `$CODEKB_CLANG_DRIVER` nor an already-built
/// binary at the default location is available.
fn driver_binary() -> PathBuf {
    let repo_root = codekb_fixtures::repo_root();
    let env_is_set = std::env::var(DRIVER_ENV_VAR).is_ok();
    if !env_is_set && codekb_extract_cxx::locate_driver(Some(&repo_root)).is_none() {
        BUILD_DRIVER_ONCE.call_once(build_driver);
    }
    codekb_extract_cxx::locate_driver(Some(&repo_root)).unwrap_or_else(|| {
        panic!(
            "codekb-clang-driver not found after running tools/build-clang-driver.sh, \
             and {DRIVER_ENV_VAR} is unset"
        )
    })
}

fn temp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "codekb-cli-merge-widening-test-{tag}-{}",
        std::process::id()
    ));
    if fs::remove_dir_all(&dir).is_err() {
        // first run: nothing to clean up
    }
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn copy_dir_recursive(src: &Path, dst: &Path) {
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let file_type = entry.file_type().unwrap();
        let dst_path = dst.join(entry.file_name());
        if file_type.is_dir() {
            fs::create_dir_all(&dst_path).unwrap();
            copy_dir_recursive(&entry.path(), &dst_path);
        } else {
            fs::copy(entry.path(), &dst_path).unwrap();
        }
    }
}

fn codekb_with_driver(args: &[&str], dir: &Path, driver: &Path) -> Output {
    Command::new(env!("CARGO_BIN_EXE_codekb"))
        .args(args)
        .current_dir(dir)
        .env(DRIVER_ENV_VAR, driver)
        .env("CODEKB_NO_DAEMON", "1")
        .output()
        .expect("spawn codekb")
}

fn stdout_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stdout).into_owned()
}

fn stderr_of(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn write_cxx_config(dir: &Path) {
    fs::write(
        dir.join(".codekb").join("config.toml"),
        "[config]\nversion = 1\n\n\
         [cxx]\ncompile_commands = \"compile_commands.json\"\n\n\
         [rust]\nenabled = false\n",
    )
    .unwrap();
}

/// `fixtures/cxx/partial_candidates` through a full `codekb init`/`update`:
/// `broken.cpp` fails to parse, so the snapshot has a failed extractor run.
/// `good.cpp`'s virtual call to `Shape::area` resolves, at the driver level,
/// to a `complete_within_build_context` candidate set naming only
/// `Circle::area` -- accurate for that one TU alone, but merge-time
/// degradation must report it as `partial` once the whole snapshot is
/// considered (the failed TU could have contributed another override).
/// This is the exact fixture `codekb-extract-cxx/tests/golden.rs`'s harness
/// exception 3 documents as a driver-level exception; this test is where
/// that exception is finally resolved at merge level.
#[test]
fn partial_candidates_merge_golden_shows_effective_completeness_partial() {
    let driver = driver_binary();
    let dir = temp_dir("partial-candidates");
    let fixture_dir = codekb_fixtures::repo_root().join("fixtures/cxx/partial_candidates");
    copy_dir_recursive(&fixture_dir, &dir);

    let init_output = codekb_with_driver(&["init", "--dir", dir.to_str().unwrap()], &dir, &driver);
    assert!(
        init_output.status.success(),
        "init failed: {}",
        stderr_of(&init_output)
    );
    write_cxx_config(&dir);

    let update_output =
        codekb_with_driver(&["update", "--dir", dir.to_str().unwrap()], &dir, &driver);
    assert!(
        update_output.status.success(),
        "update failed: {}",
        stderr_of(&update_output)
    );
    let update_text = stdout_of(&update_output);
    // Sanity check on the scenario itself: exactly one shard (`broken.cpp`)
    // must have failed to parse, or the degradation this test exists to
    // exercise would never trigger.
    assert!(
        update_text.contains("C++ failed shards: 1"),
        "{update_text}"
    );

    // `Circle::area` is the call's only base target (`Shape::area` itself is
    // pure virtual and never a target); querying its callers shows
    // `app::measure`'s candidate-set edge.
    let callers_output = codekb_with_driver(
        &[
            "query",
            "callers",
            "app::Circle::area",
            "--include-candidates",
            "--json",
            "--dir",
            dir.to_str().unwrap(),
        ],
        &dir,
        &driver,
    );
    assert!(
        callers_output.status.success(),
        "callers failed: {}",
        stderr_of(&callers_output)
    );
    let json_text = stdout_of(&callers_output);
    let envelope: serde_json::Value = serde_json::from_str(&json_text)
        .unwrap_or_else(|err| panic!("invalid JSON: {err}\n{json_text}"));
    let results = envelope["results"]
        .as_array()
        .unwrap_or_else(|| panic!("missing results array in {json_text}"));
    assert_eq!(results.len(), 1, "{json_text}");
    let edge = &results[0];
    assert_eq!(
        edge["from"]["qualified_name"], "app::measure",
        "{json_text}"
    );
    assert_eq!(edge["modality"], "may", "{json_text}");
    // The merge-time answer, not the driver-level `complete_within_build_context`.
    assert_eq!(edge["completeness"], "partial", "{json_text}");
    // No override for `Shape::area` is visible anywhere in this snapshot
    // (`broken.cpp` never parsed, so `Square::area`'s `overrides` relation
    // was never even emitted): nothing to widen, only to degrade.
    assert_eq!(edge["provenance"], "base", "{json_text}");
}

/// A from-scratch two-TU scratch splitting `fixtures/cxx/virtual_override`'s
/// scenario: TU1 declares `Base` and `DerivedA` and calls `b.run()` through
/// a `Base&` (the `invoke` pattern that fixture already exercises single-TU);
/// TU2 separately declares (an identical, frontend-only) `Base` and a
/// second override, `DerivedB`. Neither TU alone knows about the other's
/// override, but both `Base` symbols share the same stable key and
/// normalize to one norm id, so `codekb-normalize`'s snapshot-wide
/// `overrides` chain sees both `DerivedA::run` and `DerivedB::run`
/// overriding it -- merge-time widening must add `DerivedB::run` to TU1's
/// call site as a `cross_context` `may` edge, since TU1's own `call_target`
/// rows only ever named `DerivedA::run`.
#[test]
#[allow(
    clippy::too_many_lines,
    reason = "test code: one from-scratch two-TU scratch covering setup, update, and query"
)]
fn cross_tu_override_widens_into_a_cross_context_may_edge() {
    let driver = driver_binary();
    let dir = temp_dir("cross-tu-override");
    fs::create_dir_all(dir.join("src")).unwrap();

    fs::write(
        dir.join("src").join("tu1.cpp"),
        "namespace app {\n\
         \n\
         struct Base {\n\
         \x20\x20\x20\x20virtual ~Base() = default;\n\
         \x20\x20\x20\x20virtual int run() { return 0; }\n\
         };\n\
         \n\
         struct DerivedA : Base {\n\
         \x20\x20\x20\x20int run() override { return 1; }\n\
         };\n\
         \n\
         int invoke(Base& b) {\n\
         \x20\x20\x20\x20return b.run();\n\
         }\n\
         \n\
         }  // namespace app\n",
    )
    .unwrap();

    fs::write(
        dir.join("src").join("tu2.cpp"),
        "namespace app {\n\
         \n\
         struct Base {\n\
         \x20\x20\x20\x20virtual ~Base() = default;\n\
         \x20\x20\x20\x20virtual int run() { return 0; }\n\
         };\n\
         \n\
         struct DerivedB : Base {\n\
         \x20\x20\x20\x20int run() override { return 2; }\n\
         };\n\
         \n\
         }  // namespace app\n",
    )
    .unwrap();

    fs::write(
        dir.join("compile_commands.json"),
        serde_json::to_string_pretty(&serde_json::json!([
            {
                "directory": ".",
                "file": "src/tu1.cpp",
                "arguments": ["clang++", "-std=c++17", "-c", "src/tu1.cpp"],
            },
            {
                "directory": ".",
                "file": "src/tu2.cpp",
                "arguments": ["clang++", "-std=c++17", "-c", "src/tu2.cpp"],
            },
        ]))
        .unwrap(),
    )
    .unwrap();

    let init_output = codekb_with_driver(&["init", "--dir", dir.to_str().unwrap()], &dir, &driver);
    assert!(
        init_output.status.success(),
        "init failed: {}",
        stderr_of(&init_output)
    );
    write_cxx_config(&dir);

    let update_output =
        codekb_with_driver(&["update", "--dir", dir.to_str().unwrap()], &dir, &driver);
    assert!(
        update_output.status.success(),
        "update failed: {}",
        stderr_of(&update_output)
    );
    let update_text = stdout_of(&update_output);
    // Both TUs parse cleanly: this scratch's point is widening across two
    // *successful* contexts, not degradation from a failure.
    assert!(
        update_text.contains("C++ failed shards: 0"),
        "{update_text}"
    );
    assert!(
        update_text.contains("call site(s) widened"),
        "expected the merge-time widening summary line: {update_text}"
    );

    let callers_output = codekb_with_driver(
        &[
            "query",
            "callers",
            "app::DerivedB::run",
            "--include-candidates",
            "--json",
            "--dir",
            dir.to_str().unwrap(),
        ],
        &dir,
        &driver,
    );
    assert!(
        callers_output.status.success(),
        "callers failed: {}",
        stderr_of(&callers_output)
    );
    let json_text = stdout_of(&callers_output);
    let envelope: serde_json::Value = serde_json::from_str(&json_text)
        .unwrap_or_else(|err| panic!("invalid JSON: {err}\n{json_text}"));
    let results = envelope["results"]
        .as_array()
        .unwrap_or_else(|| panic!("missing results array in {json_text}"));
    assert_eq!(
        results.len(),
        1,
        "TU1's call site is the only caller of DerivedB::run: {json_text}"
    );
    let edge = &results[0];
    assert_eq!(edge["from"]["qualified_name"], "app::invoke", "{json_text}");
    assert_eq!(edge["modality"], "may", "{json_text}");
    assert_eq!(edge["provenance"], "cross_context", "{json_text}");
    assert_eq!(
        edge["call_site"]["file"], "src/tu1.cpp",
        "the widened edge must cite TU1's own call site: {json_text}"
    );
}

/// Stage FP-2 (plan/codekb.md item 43): `fixtures/cxx/c_function_pointers`
/// through a full `codekb init`/`update`. The driver-level golden
/// (`codekb-extract-cxx/tests/golden.rs`) already pins that `invoke`'s call
/// through `o->read(x)` stays `Unresolved(unknown_function_pointer_target)`
/// with `declared_target = ops::read` -- this test's own job is the
/// merge-time overlay that base fact feeds: `ops::read` has TWO
/// `binds_function_pointer` bindings within this single TU (`configure`'s
/// runtime-conditional assignments to `read_fast`/`read_slow`, plus
/// `default_ops`'s designated initializer, all naming the same two
/// functions), so widening must add BOTH `read_fast` and `read_slow` as
/// `function_pointer_binding` `may` candidates on `invoke`'s call site,
/// each with completeness `unknown` (Stage FP-2's documented, always
/// open-world value -- there is no per-context base completeness to weaken
/// from, unlike the `cross_context` case above).
#[test]
fn function_pointer_binding_widens_into_a_function_pointer_binding_may_edge() {
    let driver = driver_binary();
    let dir = temp_dir("function-pointer-binding");
    let fixture_dir = codekb_fixtures::repo_root().join("fixtures/cxx/c_function_pointers");
    copy_dir_recursive(&fixture_dir, &dir);

    let init_output = codekb_with_driver(&["init", "--dir", dir.to_str().unwrap()], &dir, &driver);
    assert!(
        init_output.status.success(),
        "init failed: {}",
        stderr_of(&init_output)
    );
    write_cxx_config(&dir);

    let update_output =
        codekb_with_driver(&["update", "--dir", dir.to_str().unwrap()], &dir, &driver);
    assert!(
        update_output.status.success(),
        "update failed: {}",
        stderr_of(&update_output)
    );
    let update_text = stdout_of(&update_output);
    assert!(
        update_text.contains("C++ failed shards: 0"),
        "{update_text}"
    );
    assert!(
        update_text.contains("call site(s) widened"),
        "expected the merge-time widening summary line: {update_text}"
    );

    for function_name in ["read_fast", "read_slow"] {
        let callers_output = codekb_with_driver(
            &[
                "query",
                "callers",
                function_name,
                "--include-candidates",
                "--json",
                "--dir",
                dir.to_str().unwrap(),
            ],
            &dir,
            &driver,
        );
        assert!(
            callers_output.status.success(),
            "callers failed for {function_name}: {}",
            stderr_of(&callers_output)
        );
        let json_text = stdout_of(&callers_output);
        let envelope: serde_json::Value = serde_json::from_str(&json_text)
            .unwrap_or_else(|err| panic!("invalid JSON: {err}\n{json_text}"));
        let results = envelope["results"]
            .as_array()
            .unwrap_or_else(|| panic!("missing results array in {json_text}"));
        assert_eq!(
            results.len(),
            1,
            "invoke's call site is the only caller of {function_name}: {json_text}"
        );
        let edge = &results[0];
        assert_eq!(edge["from"]["qualified_name"], "invoke", "{json_text}");
        assert_eq!(edge["modality"], "may", "{json_text}");
        assert_eq!(
            edge["provenance"], "function_pointer_binding",
            "{json_text}"
        );
        assert_eq!(edge["completeness"], "unknown", "{json_text}");
        assert!(
            envelope["unresolved_frontier"]
                .as_array()
                .unwrap_or_else(|| panic!("missing unresolved_frontier array in {json_text}"))
                .is_empty(),
            "invoke's call site widened, so it must leave the unresolved frontier attached to \
             {function_name}'s own callers: {json_text}"
        );
    }
}
