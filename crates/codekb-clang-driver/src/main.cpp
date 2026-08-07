// codekb-clang-driver: an isolated Clang LibTooling executable that speaks
// codekb's versioned extractor wire protocol (plan/codekb.md section 5,
// Phase 3: "Compiler-Backed C++ Semantic Extractor").
//
// Usage:
//   codekb-clang-driver --compile-commands <path> --file <main file>
//                        --build-context <u32> [--extra-arg <arg>]...
//
// Loads the exact compile command for `--file` out of the JSON compilation
// database at `--compile-commands`, builds the Clang AST for it under a
// `SyntaxOnlyAction`, and streams the extractor protocol (a `Header`, any
// diagnostics produced while parsing, then a terminal `Done`) to stdout.
// stdout carries only protocol frames; every human-readable message goes
// to stderr.
//
// Exit codes:
//   0 - a complete protocol session was streamed to stdout. This is the
//       exit code even when the translation unit itself failed to parse:
//       `Done.failed` records that as data, not a process error (see the
//       comment on `main`'s try block below).
//   2 - the driver could not even begin a session: bad CLI arguments, the
//       compilation database could not be loaded, or no entry in it
//       matches `--file`. Nothing is written to stdout in this case.

#include <clang/Basic/Diagnostic.h>
#include <clang/Basic/SourceManager.h>
#include <clang/Frontend/FrontendActions.h>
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
#include "protocol.hpp"

namespace {

// Forwards each Clang diagnostic produced while building the AST as one
// `Diagnostic` protocol message (plan/codekb.md Phase 3: "Preserve
// diagnostics from failed translation units").
class ProtocolDiagnosticConsumer : public clang::DiagnosticConsumer {
public:
  explicit ProtocolDiagnosticConsumer(codekb::FrameWriter &writer)
      : writer_(writer) {}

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

    writer_.emit_diagnostic(*severity, std::string(text), file, line);
  }

  bool saw_error() const { return saw_error_; }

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
  std::vector<std::string> extra_args;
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
    } else if (arg == "--extra-arg") {
      const std::optional<std::string> value = next_value(i);
      if (!value.has_value()) {
        error = "--extra-arg requires a value";
        return std::nullopt;
      }
      cli.extra_args.push_back(*value);
    } else {
      error = "unrecognized argument: " + arg.str();
      return std::nullopt;
    }
  }

  if (!has_compile_commands || !has_file || !has_build_context) {
    error = "usage: codekb-clang-driver --compile-commands <path> --file "
            "<main file> --build-context <u32> [--extra-arg <arg>]...";
    return std::nullopt;
  }
  return cli;
}

// Runs one driver session (loads the compilation database, streams the
// extractor protocol for the matched entry) and returns the process exit
// code. Isolated from `main` so `main` only needs one `try`/`catch`.
int run(const Cli &cli) {
  std::string load_error;
  const std::unique_ptr<clang::tooling::JSONCompilationDatabase> database =
      clang::tooling::JSONCompilationDatabase::loadFromFile(
          cli.compile_commands, load_error,
          clang::tooling::JSONCommandLineSyntax::AutoDetect);
  if (!database) {
    std::cerr << "error: failed to load compilation database "
              << cli.compile_commands << ": " << load_error << "\n";
    return 2;
  }

  const std::string cwd = current_working_directory();

  // compile_commands.json entries whose "directory" is relative (as in
  // codekb's own fixtures) are meant relative to the database file's own
  // location, not to whatever directory this driver happens to be
  // invoked from -- and `JSONCompilationDatabase::getCompileCommands`
  // cannot look those up at all (its match trie rejects relative paths
  // outright), so this driver resolves and matches entries itself instead
  // of relying on it.
  const std::string abs_compile_commands =
      resolve_path(cwd, cli.compile_commands);
  const std::string compile_commands_dir =
      std::string(llvm::sys::path::parent_path(abs_compile_commands));

  // `--file`, by contrast, is resolved relative to this process's own
  // working directory, since it is a path the caller typed on the command
  // line, not a field inside the database.
  const std::string requested_file = resolve_path(cwd, cli.file);

  const std::vector<clang::tooling::CompileCommand> commands =
      database->getAllCompileCommands();

  const clang::tooling::CompileCommand *matched = nullptr;
  std::string matched_directory;
  for (const clang::tooling::CompileCommand &command : commands) {
    const std::string abs_dir =
        resolve_path(compile_commands_dir, command.Directory);
    const std::string abs_file = resolve_path(abs_dir, command.Filename);
    if (abs_file == requested_file) {
      matched = &command;
      matched_directory = abs_dir;
      break;
    }
  }

  if (matched == nullptr) {
    std::cerr << "error: no compile command found for " << cli.file
              << " (resolved to " << requested_file << ") in "
              << cli.compile_commands << "\n";
    return 2;
  }

  // `matched->CommandLine` is argv[0] (the compiler) followed by flags and
  // the source file, exactly as recorded in the database ("Load the exact
  // compile command", plan/codekb.md Phase 3). `FixedCompilationDatabase`
  // supplies its own argv[0] and appends the source file itself, so both
  // are stripped here to avoid passing the source file twice.
  std::vector<std::string> args(matched->CommandLine.begin() + 1,
                                 matched->CommandLine.end());
  if (!args.empty() && args.back() == matched->Filename) {
    args.pop_back();
  }
  for (const std::string &extra : cli.extra_args) {
    args.push_back(extra);
  }

  const clang::tooling::FixedCompilationDatabase fixed_database(
      matched_directory, args);

  codekb::FrameWriter writer(std::cout);
  ProtocolDiagnosticConsumer diagnostics(writer);

  // Symbols, references, direct calls, and inheritance are extracted (see
  // extractor.cpp); virtual dispatch, templates, and macros are not (task
  // 17), and are surfaced instead as `Diagnostic` notes below when
  // encountered.
  writer.emit_header(cli.build_context,
                      {"symbols", "references", "calls", "inheritance", "diagnostics"});

  codekb::FactBuilder builder(cli.build_context, std::string(codekb::kExtractorVersion),
                               matched_directory);
  codekb::ExtractionStats stats;
  codekb::SemanticActionFactory factory(builder, stats);

  // `ClangTool` resolves the source paths given to its constructor to
  // absolute paths immediately, using the process's *current* working
  // directory -- before it `chdir`s into any compile command's own
  // `Directory` -- so a relative path here (such as `matched->Filename`,
  // which is relative to `matched_directory`, not to this process's cwd)
  // would resolve against the wrong base. `requested_file` is already
  // absolute, which sidesteps that entirely.
  clang::tooling::ClangTool tool(fixed_database, {requested_file});
  tool.setDiagnosticConsumer(&diagnostics);

  const int tool_result = tool.run(&factory);

  // A nonzero tool result or any error-level diagnostic means the
  // translation unit did not fully parse. That failure is *data* about
  // the translation unit, recorded on `Done`, not a process-level error:
  // this driver still exits 0, having completed a well-formed protocol
  // session (plan/codekb.md Phase 3: "Preserve diagnostics from failed
  // translation units").
  const bool failed = tool_result != 0 || diagnostics.saw_error();
  std::optional<std::string> failure_reason;
  if (failed) {
    failure_reason = "translation unit failed to parse or compile";
  }

  // Skipped call sites are counted, not silently dropped, so the coverage
  // loss from not implementing virtual dispatch / function-pointer targets
  // yet (task 17) is visible on every run that hits one.
  if (stats.skipped_virtual_calls > 0) {
    writer.emit_diagnostic(
        codekb::Severity::Note,
        "skipped " + std::to_string(stats.skipped_virtual_calls) +
            " virtual call site(s): virtual dispatch is not yet implemented",
        std::nullopt, std::nullopt);
  }
  if (stats.skipped_function_pointer_calls > 0) {
    writer.emit_diagnostic(
        codekb::Severity::Note,
        "skipped " + std::to_string(stats.skipped_function_pointer_calls) +
            " call(s) with no statically resolvable callee (e.g. through a function "
            "pointer): unresolved call records are not yet implemented",
        std::nullopt, std::nullopt);
  }

  // One `Facts` frame carries the whole batch (chunking large translation
  // units into several frames can come later); only sent when non-empty,
  // per `FrameWriter::emit_facts`'s doc comment.
  uint64_t batches_sent = 0;
  uint64_t facts_sent = 0;
  if (!builder.empty()) {
    facts_sent = builder.total_facts();
    const codekb::FactBatch batch = builder.take_batch();
    writer.emit_facts(batch);
    batches_sent = 1;
  }

  writer.emit_done(batches_sent, facts_sent, failed, failure_reason);

  return 0;
}

} // namespace

int main(int argc, char **argv) {
  // Nothing above this point can throw (no Clang/LLVM API has run yet),
  // and everything below is one call into `run`, so a single try/catch
  // here is sufficient to guarantee no exception escapes `main` -- LLVM
  // itself is built with exceptions disabled and communicates failure
  // through return values and `llvm::Error`/`Expected`, not exceptions,
  // but the C++ standard library calls this driver makes (`std::stoul`,
  // `std::string` allocation, `std::vector` allocation, ...) can still
  // throw.
  try {
    std::string cli_error;
    const std::optional<Cli> cli = parse_cli(argc, argv, cli_error);
    if (!cli.has_value()) {
      std::cerr << "error: " << cli_error << "\n";
      return 2;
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
