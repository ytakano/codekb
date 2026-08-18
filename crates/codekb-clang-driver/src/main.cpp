// codekb-clang-driver: an isolated Clang LibTooling executable that speaks
// codekb's versioned extractor wire protocol (plan/codekb.md section 5,
// Phase 3: "Compiler-Backed C++ Semantic Extractor").
//
// Usage:
//   codekb-clang-driver --compile-commands <path> --file <main file>
//                        --build-context <u32> [--repo-root <path>]
//                        [--pch <path>] [--extra-arg <arg>]...
//   codekb-clang-driver --emit-pch --compile-commands <path>
//                        --file <representative TU>
//                        --prefix-header <path> --pch-out <path>
//                        [--extra-arg <arg>]...
//   codekb-clang-driver --print-extractor-version
//
// `--print-extractor-version` is a standalone probe (plan/codekb.md's live
// extractor-version staleness fix): prints `kExtractorVersion` (exactly, no
// decoration) to stdout and exits 0, ignoring every other argument. Handled
// before any other CLI parsing or compilation-database work, so it never
// needs `--compile-commands`/`--file`/`--build-context`.
//
// Loads the exact compile command for `--file` out of the JSON compilation
// database at `--compile-commands`, builds the Clang AST for it under a
// `SyntaxOnlyAction`, and streams the extractor protocol (a `Header`, any
// diagnostics produced while parsing, then a terminal `Done`) to stdout.
// stdout carries only protocol frames; every human-readable message goes
// to stderr.
//
// Every command line loaded from the compilation database has `-Wno-error`
// appended (see the `ArgumentsAdjuster` installed on `tool` below): indexing
// is a read-only analysis of the translation unit, not a rebuild of it, so a
// warning the project's own build treats as fatal (`-Werror`, e.g. a
// clang-only system-header deprecation gcc never warned about) must not
// abort extraction. This is an index-vs-build policy distinction, not a
// diagnostic-suppression choice: `Done`'s `failed` flag and any diagnostics
// this driver forwards are computed from the (adjusted) parse exactly as
// before, so a genuine parse error still reports failure.
//
// `--repo-root`, when given, scopes this driver's *full* fact emission
// (definitions, relations, call sites located there) to entities whose
// primary location resolves under it; anything outside is only emitted as a
// declaration-only stub when code inside the root references it (see
// `FactBuilder::is_external`'s doc comment, docs/semantic-model.md section
// 9.1, and plan/codekb.md item 24 -- the "external-header volume bound",
// mirroring codekb-ra-worker's sysroot bound). Omitting it preserves this
// driver's original behavior, where only actual system headers get that
// treatment.
//
// PCH acceleration (plan's PCH acceleration plan, Stage 1) has two modes,
// both driven by the args-building logic every mode shares
// (`load_matched_command`):
//
//   * `--emit-pch` (`run_emit_pch`): builds a precompiled header from
//     `--prefix-header`, borrowing `--file`'s own compile flags (the
//     representative translation unit whose build context the prefix
//     header is meant to accelerate). This mode never touches the
//     protocol at all -- no `FrameWriter` is constructed, nothing is
//     written to stdout -- since generating a PCH is not a translation
//     unit extraction; a failure here is a process-level error (exit code
//     2), not a `Done.failed`.
//   * `--pch <path>` (consumption, extraction mode only): appends
//     `-include-pch <path>` to the borrowed compile command. PCH is a
//     *pure parse accelerator*: facts must be byte-identical whether or
//     not `--pch` is given. `run`'s fallback contract (see its own doc
//     comment) is what makes that soundness guarantee hold even when the
//     PCH itself is stale, corrupt, or otherwise unusable.
//
// Exit codes:
//   0 - a complete protocol session was streamed to stdout (extraction
//       mode), a PCH was written to `--pch-out` (`--emit-pch` mode), or the
//       extractor version was printed (`--print-extractor-version` mode).
//       This is the exit code even when the translation unit itself
//       failed to parse: `Done.failed` records that as data, not a
//       process error (see the comment on `main`'s try block below).
//   2 - the driver could not even begin a session: bad CLI arguments, the
//       compilation database could not be loaded, no entry in it matches
//       `--file`, or (`--emit-pch` mode only) the prefix header itself
//       failed to compile. Nothing is written to stdout in the extraction
//       mode case.

#include <clang/Basic/Diagnostic.h>
#include <clang/Basic/SourceManager.h>
#include <clang/Frontend/FrontendActions.h>
#include <clang/Tooling/ArgumentsAdjusters.h>
#include <clang/Tooling/CompilationDatabase.h>
#include <clang/Tooling/JSONCompilationDatabase.h>
#include <clang/Tooling/Tooling.h>

#include <llvm/ADT/SmallString.h>
#include <llvm/ADT/StringRef.h>
#include <llvm/Support/FileSystem.h>
#include <llvm/Support/Path.h>

#include <exception>
#include <iostream>
#include <optional>
#include <string>
#include <vector>

#include "extractor.hpp"
#include "facts.hpp"
#include "grouping.hpp"
#include "protocol.hpp"

namespace {

// Forwards each Clang diagnostic produced while building the AST as one
// `Diagnostic` protocol message (plan/codekb.md Phase 3: "Preserve
// diagnostics from failed translation units") -- or, in buffering mode
// (`set_buffering`), collects them instead so they can be discarded
// wholesale (a failed PCH attempt, see `run`'s doc comment) or flushed in
// order once the attempt that produced them is known to have succeeded.
class ProtocolDiagnosticConsumer : public clang::DiagnosticConsumer {
public:
  // One diagnostic recorded while buffering: captured in exactly the form
  // `emit_diagnostic` would have written it immediately, so `flush` can
  // reproduce a streaming run's output byte-for-byte.
  struct BufferedDiagnostic {
    codekb::Severity severity;
    std::string text;
    std::optional<std::string> file;
    std::optional<uint32_t> line;
  };

  explicit ProtocolDiagnosticConsumer(codekb::FrameWriter &writer)
      : writer_(writer) {}

  // Switches this consumer into buffering mode: diagnostics are recorded
  // into `buffered()` instead of being written to the protocol stream
  // immediately. See this file's top doc comment ("PCH acceleration") and
  // `run`'s own doc comment for why the PCH attempt buffers rather than
  // streams.
  void set_buffering(bool buffering) { buffering_ = buffering; }

  void HandleDiagnostic(clang::DiagnosticsEngine::Level level,
                         const clang::Diagnostic &info) override {
    // Keeps the base class's own error/warning counters correct; several
    // Clang subsystems consult those independently of this consumer.
    clang::DiagnosticConsumer::HandleDiagnostic(level, info);

    const std::optional<codekb::Severity> severity = map_severity(level);
    if (!severity.has_value()) {
      return;
    }
    if (*severity == codekb::Severity::Error) {
      saw_error_ = true;
    }

    llvm::SmallString<256> text;
    info.FormatDiagnostic(text);

    std::optional<std::string> file;
    std::optional<uint32_t> line;
    if (info.hasSourceManager() && info.getLocation().isValid()) {
      clang::SourceManager &source_manager = info.getSourceManager();
      const clang::SourceLocation loc =
          source_manager.getExpansionLoc(info.getLocation());
      if (loc.isValid()) {
        file = std::string(source_manager.getFilename(loc));
        line = source_manager.getExpansionLineNumber(loc);
      }
    }

    if (buffering_) {
      buffered_.push_back(BufferedDiagnostic{*severity, std::string(text), file, line});
      return;
    }
    writer_.emit_diagnostic(*severity, std::string(text), file, line);
  }

  bool saw_error() const { return saw_error_; }

  // Writes every buffered diagnostic to the writer, in the order they were
  // recorded, then clears the buffer. Only meaningful in buffering mode;
  // a harmless no-op otherwise (`buffered_` is always empty when streaming
  // directly).
  void flush() {
    for (const BufferedDiagnostic &diagnostic : buffered_) {
      writer_.emit_diagnostic(diagnostic.severity, diagnostic.text, diagnostic.file,
                               diagnostic.line);
    }
    buffered_.clear();
  }

private:
  static std::optional<codekb::Severity>
  map_severity(clang::DiagnosticsEngine::Level level) {
    switch (level) {
    case clang::DiagnosticsEngine::Ignored:
      return std::nullopt;
    case clang::DiagnosticsEngine::Note:
    case clang::DiagnosticsEngine::Remark:
      return codekb::Severity::Note;
    case clang::DiagnosticsEngine::Warning:
      return codekb::Severity::Warning;
    case clang::DiagnosticsEngine::Error:
    case clang::DiagnosticsEngine::Fatal:
      return codekb::Severity::Error;
    }
    return codekb::Severity::Note;
  }

  codekb::FrameWriter &writer_;
  bool saw_error_ = false;
  bool buffering_ = false;
  std::vector<BufferedDiagnostic> buffered_;
};

std::string current_working_directory() {
  llvm::SmallString<256> cwd;
  if (llvm::sys::fs::current_path(cwd)) {
    // Falling back to an empty base only degrades path resolution for a
    // relative `--file`/`--compile-commands` argument; an absolute one
    // still works. `current_path` failing at all is exceedingly rare
    // (a removed/inaccessible cwd), not worth turning into a hard error.
    return std::string();
  }
  return std::string(cwd.str());
}

// Resolves `path` against `base` if `path` is relative, then removes `.`
// and `..` components. Comparisons between two resolved paths are plain
// string equality, not filesystem equivalence (`llvm::sys::fs::
// equivalent`), which would require the paths to already exist on disk --
// this function is also used to resolve compilation-database entries that
// may not exist yet (missing_build_context / parse_failure fixtures).
std::string resolve_path(llvm::StringRef base, llvm::StringRef path) {
  llvm::SmallString<256> result;
  if (llvm::sys::path::is_absolute(path)) {
    result = path;
  } else {
    result = base;
    llvm::sys::path::append(result, path);
  }
  llvm::sys::path::remove_dots(result, /*remove_dot_dot=*/true);
  return std::string(result.str());
}

struct Cli {
  std::string compile_commands;
  std::string file;
  uint32_t build_context = 0;
  std::optional<std::string> repo_root;
  std::vector<std::string> extra_args;
  // `--emit-pch` mode (see this file's top doc comment): builds a PCH
  // instead of running extraction. `prefix_header`/`pch_out` are required
  // when `emit_pch` is set; `build_context` is not required (and, if
  // given, is simply unused) in this mode, since no protocol session is
  // ever produced.
  bool emit_pch = false;
  std::optional<std::string> prefix_header;
  std::optional<std::string> pch_out;
  // `--pch` (consumption, extraction mode only): a previously built PCH to
  // include via `-include-pch`. See `run`'s doc comment for the fallback
  // contract that makes this a sound pure accelerator.
  std::optional<std::string> pch;
};

std::optional<Cli> parse_cli(int argc, char **argv, std::string &error) {
  Cli cli;
  bool has_compile_commands = false;
  bool has_file = false;
  bool has_build_context = false;

  auto next_value = [&](int &i) -> std::optional<std::string> {
    if (i + 1 >= argc) {
      return std::nullopt;
    }
    ++i;
    return std::string(argv[i]);
  };

  for (int i = 1; i < argc; ++i) {
    const llvm::StringRef arg(argv[i]);
    if (arg == "--compile-commands") {
      const std::optional<std::string> value = next_value(i);
      if (!value.has_value()) {
        error = "--compile-commands requires a value";
        return std::nullopt;
      }
      cli.compile_commands = *value;
      has_compile_commands = true;
    } else if (arg == "--file") {
      const std::optional<std::string> value = next_value(i);
      if (!value.has_value()) {
        error = "--file requires a value";
        return std::nullopt;
      }
      cli.file = *value;
      has_file = true;
    } else if (arg == "--build-context") {
      const std::optional<std::string> value = next_value(i);
      if (!value.has_value()) {
        error = "--build-context requires a value";
        return std::nullopt;
      }
      unsigned long parsed = 0;
      try {
        size_t consumed = 0;
        parsed = std::stoul(*value, &consumed);
        if (consumed != value->size()) {
          error = "--build-context must be an unsigned integer";
          return std::nullopt;
        }
      } catch (const std::exception &) {
        error = "--build-context must be an unsigned integer";
        return std::nullopt;
      }
      if (parsed > 0xffffffffUL) {
        error = "--build-context does not fit in a u32";
        return std::nullopt;
      }
      cli.build_context = static_cast<uint32_t>(parsed);
      has_build_context = true;
    } else if (arg == "--repo-root") {
      const std::optional<std::string> value = next_value(i);
      if (!value.has_value()) {
        error = "--repo-root requires a value";
        return std::nullopt;
      }
      cli.repo_root = *value;
    } else if (arg == "--extra-arg") {
      const std::optional<std::string> value = next_value(i);
      if (!value.has_value()) {
        error = "--extra-arg requires a value";
        return std::nullopt;
      }
      cli.extra_args.push_back(*value);
    } else if (arg == "--emit-pch") {
      cli.emit_pch = true;
    } else if (arg == "--prefix-header") {
      const std::optional<std::string> value = next_value(i);
      if (!value.has_value()) {
        error = "--prefix-header requires a value";
        return std::nullopt;
      }
      cli.prefix_header = *value;
    } else if (arg == "--pch-out") {
      const std::optional<std::string> value = next_value(i);
      if (!value.has_value()) {
        error = "--pch-out requires a value";
        return std::nullopt;
      }
      cli.pch_out = *value;
    } else if (arg == "--pch") {
      const std::optional<std::string> value = next_value(i);
      if (!value.has_value()) {
        error = "--pch requires a value";
        return std::nullopt;
      }
      cli.pch = *value;
    } else {
      error = "unrecognized argument: " + arg.str();
      return std::nullopt;
    }
  }

  if (cli.emit_pch) {
    if (cli.pch.has_value()) {
      error = "--emit-pch cannot be combined with --pch";
      return std::nullopt;
    }
    if (!has_compile_commands || !has_file || !cli.prefix_header.has_value() ||
        !cli.pch_out.has_value()) {
      error = "usage: codekb-clang-driver --emit-pch --compile-commands <path> "
              "--file <representative TU> --prefix-header <path> --pch-out <path> "
              "[--extra-arg <arg>]...";
      return std::nullopt;
    }
    return cli;
  }

  if (!has_compile_commands || !has_file || !has_build_context) {
    error = "usage: codekb-clang-driver --compile-commands <path> --file "
            "<main file> --build-context <u32> [--repo-root <path>] "
            "[--pch <path>] [--extra-arg <arg>]...";
    return std::nullopt;
  }
  return cli;
}

// The result of matching one compilation-database entry: the directory the
// matched command should be interpreted relative to, and the exact
// argument list to run with (see `load_matched_command`'s doc comment for
// how `args` is derived).
struct MatchedCommand {
  std::string matched_directory;
  std::vector<std::string> args;
};

// Shared setup for every mode this driver has (`run`'s extraction mode and
// `run_emit_pch`'s PCH-emit mode): loads the compilation database at
// `compile_commands_path` and returns the matched entry's own compile
// flags for whichever entry's resolved file equals `requested_file`
// (already resolved to an absolute path, exactly like `--file`/
// `--prefix-header` are resolved by their own callers).
//
// `matched->CommandLine` is argv[0] (the compiler) followed by flags and
// the source file, exactly as recorded in the database ("Load the exact
// compile command", plan/codekb.md Phase 3). `FixedCompilationDatabase`
// supplies its own argv[0] and appends its own source file, so both are
// stripped here to avoid passing the source file twice; `extra_args` is
// appended afterward, exactly as `--extra-arg` always has been.
//
// Returns `std::nullopt` (with a human-readable message written to
// `error`) if the database cannot be loaded or no entry matches.
std::optional<MatchedCommand>
load_matched_command(const std::string &compile_commands_path, const std::string &requested_file,
                      const std::vector<std::string> &extra_args, std::string &error) {
  std::string load_error;
  const std::unique_ptr<clang::tooling::JSONCompilationDatabase> database =
      clang::tooling::JSONCompilationDatabase::loadFromFile(
          compile_commands_path, load_error,
          clang::tooling::JSONCommandLineSyntax::AutoDetect);
  if (!database) {
    error = "failed to load compilation database " + compile_commands_path + ": " + load_error;
    return std::nullopt;
  }

  const std::string cwd = current_working_directory();

  // compile_commands.json entries whose "directory" is relative (as in
  // codekb's own fixtures) are meant relative to the database file's own
  // location, not to whatever directory this driver happens to be
  // invoked from -- and `JSONCompilationDatabase::getCompileCommands`
  // cannot look those up at all (its match trie rejects relative paths
  // outright), so this driver resolves and matches entries itself instead
  // of relying on it.
  const std::string abs_compile_commands = resolve_path(cwd, compile_commands_path);
  const std::string compile_commands_dir =
      std::string(llvm::sys::path::parent_path(abs_compile_commands));

  const std::vector<clang::tooling::CompileCommand> commands = database->getAllCompileCommands();

  const clang::tooling::CompileCommand *matched = nullptr;
  std::string matched_directory;
  for (const clang::tooling::CompileCommand &command : commands) {
    const std::string abs_dir = resolve_path(compile_commands_dir, command.Directory);
    const std::string abs_file = resolve_path(abs_dir, command.Filename);
    if (abs_file == requested_file) {
      matched = &command;
      matched_directory = abs_dir;
      break;
    }
  }

  if (matched == nullptr) {
    error =
        "no compile command found for " + requested_file + " in " + compile_commands_path;
    return std::nullopt;
  }

  std::vector<std::string> args(matched->CommandLine.begin() + 1, matched->CommandLine.end());
  // Strip the trailing source-file argument: `FixedCompilationDatabase`
  // appends the (absolute) source path itself, so leaving the database's
  // copy in place hands clang TWO input files and the tool invocation
  // dies with "expected exactly one compiler job". A plain string compare
  // against `matched->Filename` is not enough -- the Linux kernel's
  // `gen_compile_commands.py` writes an absolute `file` field but ends the
  // command string with the RELATIVE source path (`arch/x86/...`), which
  // is how every one of its 3,089 TUs failed at once. Resolve the last
  // argument against the compile directory and compare absolutes instead.
  if (!args.empty() &&
      (args.back() == matched->Filename ||
       resolve_path(matched_directory, args.back()) ==
           resolve_path(matched_directory, matched->Filename))) {
    args.pop_back();
  }
  for (const std::string &extra : extra_args) {
    args.push_back(extra);
  }

  return MatchedCommand{matched_directory, args};
}

// Strips `-c` and any `-o`/its value from `args` before borrowing the rest
// of the representative TU's flags for a PCH-emit job (`run_emit_pch`): a
// PCH job has its own input type (`-x c++-header`) and its own
// `-o <pch-out>`, both inserted at `ArgumentInsertPosition::BEGIN` (see
// `run_emit_pch`). A borrowed `-o` from the TU's own compile command would
// come *after* that insertion and so would win positionally, silently
// redirecting the PCH output back to the TU's own object-file path; `-c`
// is simply irrelevant to a header-precompile job and dropped for the same
// "borrow only the flags, not the job type" reason.
std::vector<std::string> strip_output_flags(const std::vector<std::string> &args) {
  std::vector<std::string> filtered;
  filtered.reserve(args.size());
  for (std::size_t i = 0; i < args.size(); ++i) {
    if (args.at(i) == "-c") {
      continue;
    }
    if (args.at(i) == "-o") {
      ++i; // also drop the output path that follows, if any.
      continue;
    }
    filtered.push_back(args.at(i));
  }
  return filtered;
}

// Appends this driver's index-vs-build policy adjusters (see this file's
// top doc comment) to `tool`, in the same order `run` and `run_emit_pch`
// have always used them in.
void append_wno_adjusters(clang::tooling::ClangTool &tool) {
  // Index-vs-build policy (see this file's top doc comment): neutralize any
  // `-Werror`/`-Werror=<group>` the compilation database recorded, appended
  // after the database's own arguments so it always wins. `-Wno-error`
  // (unlike `-Wno-error=<group>`) resets warnings-as-errors globally,
  // regardless of how many `-Werror`/`-Werror=<group>` flags preceded it.
  tool.appendArgumentsAdjuster(clang::tooling::getInsertArgumentAdjuster(
      "-Wno-error", clang::tooling::ArgumentInsertPosition::END));
  // Same policy, one grade further: clang 16 hardened
  // enum-constexpr-conversion from a warning into a default error, which
  // rejects a well-known Boost.Geometry constant-evaluation pattern
  // (`udt_builtin_mixture` casts -1 into a [0,3] enum) that gcc -- the
  // compiler that actually built the indexed project -- accepts. Clang 18
  // still honors the downgrade flag; on Autoware it recovers 19 otherwise
  // well-formed translation units (plan/codekb.md item 24). If a future
  // LLVM removes the flag, an unknown `-Wno-*` is a warning, not an error.
  tool.appendArgumentsAdjuster(clang::tooling::getInsertArgumentAdjuster(
      "-Wno-enum-constexpr-conversion", clang::tooling::ArgumentInsertPosition::END));
}

// Runs one extraction attempt over `requested_file` under `fixed_database`,
// optionally with `pch` included via `-include-pch`. Shared by both of
// `run`'s attempts (the PCH attempt and the no-PCH fallback) so the two
// differ only in whether the PCH adjuster is installed and in which
// `ProtocolDiagnosticConsumer` receives the diagnostics.
int run_one_attempt(const clang::tooling::FixedCompilationDatabase &fixed_database,
                     const std::string &requested_file, codekb::FactBuilder &builder,
                     ProtocolDiagnosticConsumer &diagnostics,
                     const std::optional<std::string> &pch) {
  codekb::SemanticActionFactory factory(builder);

  // `ClangTool` resolves the source paths given to its constructor to
  // absolute paths immediately, using the process's *current* working
  // directory -- before it `chdir`s into any compile command's own
  // `Directory` -- so a relative path here would resolve against the
  // wrong base. `requested_file` is already absolute, which sidesteps
  // that entirely.
  clang::tooling::ClangTool tool(fixed_database, {requested_file});
  tool.setDiagnosticConsumer(&diagnostics);
  if (pch.has_value()) {
    // `-include-pch`'s position relative to the rest of the command line
    // is not order-sensitive, but `BEGIN` (right after argv0) is used
    // uniformly with `run_emit_pch`'s own `-x`/`-o` insertions.
    tool.appendArgumentsAdjuster(clang::tooling::getInsertArgumentAdjuster(
        {"-include-pch", *pch}, clang::tooling::ArgumentInsertPosition::BEGIN));
  }
  append_wno_adjusters(tool);
  return tool.run(&factory);
}

// Runs one driver session (loads the compilation database, streams the
// extractor protocol for the matched entry) and returns the process exit
// code. Isolated from `main` so `main` only needs one `try`/`catch`.
//
// # The `--pch` fallback contract
//
// PCH is a pure parse *accelerator*: with or without `--pch`, this
// function's output must be byte-identical (crates/codekb-extract-cxx/
// tests/pch.rs's golden-equality test is the gate). When `--pch` is given,
// this function therefore runs the PCH attempt *speculatively*: its
// diagnostics are buffered (`ProtocolDiagnosticConsumer::set_buffering`)
// rather than streamed, so nothing about that attempt reaches the protocol
// stream until it is known to have succeeded. On success, the buffered
// diagnostics are flushed (in their original order, before the `Facts`
// frame, matching a normal run's frame order) and that attempt's facts are
// used. On failure -- a nonzero tool result *or* any error-level
// diagnostic, deliberately not narrowed to PCH-load errors specifically --
// the whole attempt (diagnostics and facts alike) is discarded, and the
// same translation unit is re-run once more, from scratch, without the
// PCH: a fresh streaming `ProtocolDiagnosticConsumer` and a fresh
// `FactBuilder`, exactly the code path this function has always used when
// `--pch` is absent. Retrying on *any* failure rather than only a
// PCH-specific one is deliberate: it is what guarantees byte-equality with
// the no-PCH run even for a translation unit that was always going to fail
// to parse (it simply parses -- and fails -- twice), and PCH-attempt
// failures are rare enough that the extra work is not a concern. The
// protocol header is emitted exactly once, before the first attempt,
// regardless of which attempt's facts end up being used.
int run(const Cli &cli) {
  const std::string cwd = current_working_directory();
  const std::string requested_file = resolve_path(cwd, cli.file);

  // `--repo-root` is resolved the same way as `--file`: relative to this
  // process's own working directory, since it too is a path the caller
  // typed on the command line rather than a compilation-database field.
  std::optional<std::string> repo_root;
  if (cli.repo_root.has_value()) {
    repo_root = resolve_path(cwd, *cli.repo_root);
  }

  std::string match_error;
  const std::optional<MatchedCommand> matched =
      load_matched_command(cli.compile_commands, requested_file, cli.extra_args, match_error);
  if (!matched.has_value()) {
    std::cerr << "error: " << match_error << "\n";
    return 2;
  }

  const clang::tooling::FixedCompilationDatabase fixed_database(matched->matched_directory,
                                                                  matched->args);

  codekb::FrameWriter writer(std::cout);

  // Symbols, references, calls (direct, virtual, function-pointer,
  // member-pointer), inheritance, overrides, templates, and macro
  // provenance are all extracted (see extractor.cpp).
  writer.emit_header(cli.build_context, {"symbols", "references", "calls", "types", "inheritance",
                                          "overrides", "templates", "macro_provenance",
                                          "diagnostics"});

  std::optional<std::string> resolved_pch;
  if (cli.pch.has_value()) {
    resolved_pch = resolve_path(cwd, *cli.pch);
  }

  ProtocolDiagnosticConsumer primary_diagnostics(writer);
  primary_diagnostics.set_buffering(resolved_pch.has_value());
  codekb::FactBuilder primary_builder(cli.build_context, std::string(codekb::kExtractorVersion),
                                       matched->matched_directory, repo_root);
  int tool_result =
      run_one_attempt(fixed_database, requested_file, primary_builder, primary_diagnostics,
                       resolved_pch);
  bool failed = tool_result != 0 || primary_diagnostics.saw_error();

  // `active_builder` names whichever attempt's facts are used below; it
  // never refers to a builder whose diagnostics were discarded.
  codekb::FactBuilder *active_builder = &primary_builder;
  std::optional<codekb::FactBuilder> fallback_builder;

  if (resolved_pch.has_value()) {
    if (failed) {
      // See this function's doc comment: discard the PCH attempt
      // wholesale (its buffered diagnostics are simply never flushed) and
      // re-run the same translation unit from scratch, without the PCH,
      // through a fresh streaming consumer and a fresh `FactBuilder`.
      ProtocolDiagnosticConsumer fallback_diagnostics(writer);
      fallback_builder.emplace(cli.build_context, std::string(codekb::kExtractorVersion),
                                matched->matched_directory, repo_root);
      tool_result = run_one_attempt(fixed_database, requested_file, *fallback_builder,
                                     fallback_diagnostics, std::nullopt);
      failed = tool_result != 0 || fallback_diagnostics.saw_error();
      active_builder = &*fallback_builder;
    } else {
      // The PCH attempt succeeded: its buffered diagnostics are exactly
      // what a no-PCH run would have streamed, so flush them now, before
      // the `Facts` frame below -- matching a normal run's frame order.
      primary_diagnostics.flush();
    }
  }

  // A nonzero tool result or any error-level diagnostic means the
  // translation unit did not fully parse. That failure is *data* about
  // the translation unit, recorded on `Done`, not a process-level error:
  // this driver still exits 0, having completed a well-formed protocol
  // session (plan/codekb.md Phase 3: "Preserve diagnostics from failed
  // translation units").
  std::optional<std::string> failure_reason;
  if (failed) {
    failure_reason = "translation unit failed to parse or compile";
  }

  // The whole batch is partitioned into per-anchor-file groups
  // (per-header-dedup plan Stage 2, `grouping.hpp`'s `group_facts`) and sent
  // as one `facts_group` frame per group: the main group first, then every
  // other group sorted ascending by anchor path, matching
  // `codekb_schema::protocol::ExtractorMessage::FactsGroup`'s registration
  // order (codekb-store's Stage 1 ordered-shard-list machinery). Only sent
  // at all when the session carries any facts; within that, an empty BLOCK
  // group (in practice never produced -- a group is only ever created when
  // some symbol needs one) is skipped, but an empty MAIN group is still
  // sent whenever some other group is not, so the context still gets an
  // explicit (if empty) first shard rather than a block group silently
  // becoming its first registration.
  uint64_t batches_sent = 0;
  uint64_t facts_sent = 0;
  if (!active_builder->empty()) {
    codekb::FactBatch batch = active_builder->take_batch();
    const std::vector<codekb::FactGroup> groups =
        codekb::group_facts(std::move(batch), active_builder->main_file_id());
    for (const codekb::FactGroup &group : groups) {
      if (group.batch.empty() && group.anchor_path.has_value()) {
        continue;
      }
      facts_sent += group.batch.total_facts();
      writer.emit_facts_group(group);
      ++batches_sent;
    }
  }

  writer.emit_done(batches_sent, facts_sent, failed, failure_reason);

  return 0;
}

// Emits a PCH (`--emit-pch`; see this file's top doc comment): builds it
// from `--prefix-header`, borrowing `--file`'s own compile flags exactly
// like `run` does, and writes the result to `--pch-out`. No protocol
// frames are ever emitted here -- this mode is not a translation-unit
// extraction, so a failure is a process-level error, not a `Done.failed`.
int run_emit_pch(const Cli &cli) {
  const std::string cwd = current_working_directory();
  const std::string requested_file = resolve_path(cwd, cli.file);
  // Both `--prefix-header` and `--pch-out` are validated present by
  // `parse_cli` before this function is ever called.
  const std::string prefix_header = resolve_path(cwd, cli.prefix_header.value_or(std::string()));
  const std::string pch_out = resolve_path(cwd, cli.pch_out.value_or(std::string()));

  std::string match_error;
  const std::optional<MatchedCommand> matched =
      load_matched_command(cli.compile_commands, requested_file, cli.extra_args, match_error);
  if (!matched.has_value()) {
    std::cerr << "error: " << match_error << "\n";
    return 2;
  }

  const clang::tooling::FixedCompilationDatabase fixed_database(
      matched->matched_directory, strip_output_flags(matched->args));

  // `ClangTool` resolves `prefix_header` to an absolute path using this
  // process's own current working directory before it `chdir`s into the
  // matched command's own `Directory`; it is already absolute here for
  // the same reason `run`'s `requested_file` is (see `run`'s own comment).
  clang::tooling::ClangTool tool(fixed_database, {prefix_header});
  // `ClangTool`'s constructor installs three default adjusters of its own
  // -- `getClangStripOutputAdjuster` (strips any `-o <path>`),
  // `getClangSyntaxOnlyAdjuster` (forces `-fsyntax-only`), and
  // `getClangStripDependencyFileAdjuster` -- tailored to its usual
  // syntax-checking tools, which never want an actual output file. A PCH
  // job is exactly the opposite: without clearing that chain first, `-o`
  // is stripped and `-fsyntax-only` steers the driver away from a
  // PCH-producing job entirely, so the bytes `GeneratePCHAction` writes
  // end up on stdout instead of at `-o`'s path (`getInsertArgumentAdjuster
  // ("-o", ...)` below would otherwise be silently undone by the very
  // adjuster it was appended after).
  tool.clearArgumentsAdjusters();
  // `-x c++-header` must precede the input file so Clang parses it as a
  // header for PCH generation rather than as an ordinary translation
  // unit; `ArgumentInsertPosition::BEGIN` inserts right after argv0,
  // always before the trailing input file `FixedCompilationDatabase`
  // appends. `-o <pch-out>` is not position-sensitive; `BEGIN` is used for
  // it too, to keep both insertions uniform.
  tool.appendArgumentsAdjuster(clang::tooling::getInsertArgumentAdjuster(
      {"-x", "c++-header"}, clang::tooling::ArgumentInsertPosition::BEGIN));
  tool.appendArgumentsAdjuster(clang::tooling::getInsertArgumentAdjuster(
      {"-o", pch_out}, clang::tooling::ArgumentInsertPosition::BEGIN));
  // Same index-vs-build policy as `run` (see this file's top doc comment):
  // the prefix header inherits its compile flags from a real translation
  // unit's own compile command, which may itself carry `-Werror`.
  append_wno_adjusters(tool);

  const std::unique_ptr<clang::tooling::FrontendActionFactory> factory =
      clang::tooling::newFrontendActionFactory<clang::GeneratePCHAction>();
  const int tool_result = tool.run(factory.get());
  if (tool_result != 0) {
    std::cerr << "error: failed to generate a PCH from prefix header " << prefix_header << "\n";
    // A failed PCH-generation run may still have left a partial or empty
    // file at `pch_out`; remove it so a later `--pch` consumer can never
    // mistake a partial file for a usable PCH -- `--pch`'s fallback
    // contract (see `run`'s doc comment) is soundness-critical, and a
    // corrupt-but-present file on disk would otherwise let a later run
    // silently attempt to load it.
    const std::error_code remove_error =
        llvm::sys::fs::remove(pch_out, /*IgnoreNonExisting=*/true);
    if (remove_error) {
      std::cerr << "warning: failed to remove partial PCH output " << pch_out << ": "
                << remove_error.message() << "\n";
    }
    return 2;
  }
  return 0;
}

} // namespace

int main(int argc, char **argv) {
  // `--print-extractor-version` (plan/codekb.md's live extractor-version
  // staleness fix): a version probe `codekb-extract-cxx` runs once per
  // `codekb update` to detect an upgraded driver, handled before any other
  // argument parsing or compilation-database work -- it needs neither. Just
  // `kExtractorVersion` itself, no decoration, so the caller can compare it
  // byte-for-byte against a previously recorded extractor run's version.
  for (int i = 1; i < argc; ++i) {
    if (llvm::StringRef(argv[i]) == "--print-extractor-version") {
      std::cout << codekb::kExtractorVersion << "\n";
      return 0;
    }
  }

  // Nothing above this point can throw (no Clang/LLVM API has run yet),
  // and everything below is one call into `run`/`run_emit_pch`, so a
  // single try/catch here is sufficient to guarantee no exception escapes
  // `main` -- LLVM itself is built with exceptions disabled and
  // communicates failure through return values and `llvm::Error`/
  // `Expected`, not exceptions, but the C++ standard library calls this
  // driver makes (`std::stoul`, `std::string` allocation, `std::vector`
  // allocation, ...) can still throw.
  try {
    std::string cli_error;
    const std::optional<Cli> cli = parse_cli(argc, argv, cli_error);
    if (!cli.has_value()) {
      std::cerr << "error: " << cli_error << "\n";
      return 2;
    }
    if (cli->emit_pch) {
      return run_emit_pch(*cli);
    }
    return run(*cli);
  } catch (const std::exception &ex) {
    std::cerr << "error: unhandled exception: " << ex.what() << "\n";
    return 2;
  } catch (...) {
    std::cerr << "error: unhandled unknown exception\n";
    return 2;
  }
}
