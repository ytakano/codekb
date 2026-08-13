//! `codekb query <SUBCOMMAND>`: typed semantic queries against the
//! repository's active snapshot (`plan/codekb.md` Phase 10 "CLI").
//!
//! Every subcommand opens the same [`codekb_query::QueryService`] the MCP
//! server (`codekb-mcp`) also uses (Phase 10 acceptance criterion: "CLI and
//! MCP use the same query service"), and renders its typed
//! [`codekb_query::Response`] either as pretty JSON (`--json`) or as a
//! human-readable summary that always states the response's build-context
//! coverage, whether it was truncated, and every unresolved call site the
//! query touched -- so incomplete information is never silent (Phase 10
//! acceptance criterion: "timeouts, truncation, and incomplete coverage are
//! explicit"). Neither rendering exposes raw SQL or a raw Ascent program:
//! every method returns one of `codekb-query`'s typed result shapes.
//!
//! Symbol arguments (`<norm-id>`) accept either a numeric norm id or a
//! search pattern: a non-numeric argument is resolved through
//! [`codekb_query::QueryService::resolve_symbol`] (shared with the MCP
//! server), succeeding only when it matches exactly one symbol.
//!
//! `codekb query context` is the one exception to the `Response<T>`
//! rendering described above: it answers from `codekb-context`'s
//! [`codekb_context::plan_bundle`] (Phase 12), whose
//! [`codekb_context::ContextBundle`] is its own output shape, not a
//! `codekb-query` `Response<T>`. See [`render::emit_context_bundle`].

mod render;
mod resolve;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use clap::{Args, Subcommand};
use codekb_context::{BundleRequest, ContextPurpose, plan_bundle};
use codekb_core::RepoRoot;
use codekb_query::{QueryLimits, QueryService};
use codekb_store::Store;
use serde_json::{Map, Value};

use super::daemon;
use super::resolve_dir;
use crate::error::CliError;

/// Flags shared by every `codekb query` subcommand.
#[derive(Debug, Args)]
pub struct QueryArgs {
    /// Repository root to query. Defaults to the current directory.
    #[arg(long)]
    dir: Option<PathBuf>,
    /// Print the full response envelope as pretty JSON instead of a
    /// human-readable rendering.
    #[arg(long)]
    json: bool,
    /// Maximum number of items returned in any result list. Defaults to the
    /// query service's documented default (100).
    #[arg(long)]
    limit: Option<usize>,
    /// Wall-clock budget, in seconds, for `codekb query paths`'s search.
    /// Ignored by every other subcommand. Defaults to the query service's
    /// documented default (5).
    #[arg(long = "timeout-secs")]
    timeout_secs: Option<u64>,
}

/// `codekb query` subcommands (`plan/codekb.md` Phase 10 "CLI").
#[derive(Debug, Subcommand)]
pub enum QueryCommand {
    /// Search for symbols by a substring of their qualified name or
    /// semantic path.
    SearchSymbols {
        /// Substring to search for.
        pattern: String,
        #[command(flatten)]
        args: QueryArgs,
    },
    /// Show full detail for one symbol: its reference, stable key, and
    /// every per-build-context session.
    Symbol {
        /// A numeric norm id, or a search pattern naming exactly one
        /// symbol.
        symbol: String,
        #[command(flatten)]
        args: QueryArgs,
    },
    /// List every symbol with a direct `references` relation to a symbol.
    References {
        /// A numeric norm id, or a search pattern naming exactly one
        /// symbol.
        symbol: String,
        #[command(flatten)]
        args: QueryArgs,
    },
    /// List every direct caller of a symbol.
    Callers {
        /// A numeric norm id, or a search pattern naming exactly one
        /// symbol.
        symbol: String,
        /// Include `May` (candidate-set) edges, not just `Must` (exact)
        /// ones.
        #[arg(long)]
        include_candidates: bool,
        #[command(flatten)]
        args: QueryArgs,
    },
    /// List every direct callee of a symbol.
    Callees {
        /// A numeric norm id, or a search pattern naming exactly one
        /// symbol.
        symbol: String,
        /// Include `May` (candidate-set) edges, not just `Must` (exact)
        /// ones.
        #[arg(long)]
        include_candidates: bool,
        #[command(flatten)]
        args: QueryArgs,
    },
    /// List every symbol implementing a trait/interface symbol.
    Implementations {
        /// A numeric norm id, or a search pattern naming exactly one
        /// symbol.
        symbol: String,
        #[command(flatten)]
        args: QueryArgs,
    },
    /// List `overrides` relations in both directions for a symbol.
    Overrides {
        /// A numeric norm id, or a search pattern naming exactly one
        /// symbol.
        symbol: String,
        #[command(flatten)]
        args: QueryArgs,
    },
    /// Enumerate call paths between two symbols.
    Paths {
        /// Source symbol: a numeric norm id, or a search pattern naming
        /// exactly one symbol.
        #[arg(long)]
        from: String,
        /// Destination symbol: a numeric norm id, or a search pattern
        /// naming exactly one symbol.
        #[arg(long)]
        to: String,
        /// Allow the search to cross `May` (candidate-set) edges.
        #[arg(long)]
        include_candidates: bool,
        /// Minimum candidate-set completeness a crossed `May` edge must
        /// have (`snake_case`, e.g. `repository_local`).
        #[arg(long = "min-completeness")]
        min_completeness: Option<String>,
        /// Maximum number of edges on any returned path. Defaults to the
        /// query service's documented default (12).
        #[arg(long)]
        max_depth: Option<u32>,
        /// Maximum number of paths returned. Defaults to the query
        /// service's documented default (10).
        #[arg(long)]
        max_paths: Option<usize>,
        #[command(flatten)]
        args: QueryArgs,
    },
    /// Compute change impact for one or more changed symbols.
    Impact {
        /// Comma-separated list of changed symbols, each a numeric norm id
        /// or a search pattern naming exactly one symbol.
        #[arg(long)]
        changed: String,
        #[command(flatten)]
        args: QueryArgs,
    },
    /// Explain why a symbol is (definitely or possibly) affected by a
    /// change to another.
    Explain {
        /// Changed root symbol: a numeric norm id, or a search pattern
        /// naming exactly one symbol.
        #[arg(long)]
        root: String,
        /// Affected symbol to explain: a numeric norm id, or a search
        /// pattern naming exactly one symbol.
        #[arg(long)]
        affected: String,
        #[command(flatten)]
        args: QueryArgs,
    },
    /// List every symbol that definitely/possibly has a derived transitive
    /// effect (`plan/codekb.md` Phase 13b).
    Effects {
        /// The effect name, `snake_case` (e.g. `panics`, `allocates`,
        /// `contains_unsafe_operation`).
        effect: String,
        #[command(flatten)]
        args: QueryArgs,
    },
    /// Explain why a symbol (definitely or possibly) has a derived
    /// transitive effect.
    ExplainEffect {
        /// The effect name, `snake_case` (e.g. `panics`, `allocates`,
        /// `contains_unsafe_operation`).
        #[arg(long)]
        effect: String,
        /// Symbol to explain: a numeric norm id, or a search pattern naming
        /// exactly one symbol.
        #[arg(long)]
        symbol: String,
        #[command(flatten)]
        args: QueryArgs,
    },
    /// Plan a ranked, token-bounded context bundle for a symbol
    /// (`plan/codekb.md` Phase 12: "Context Bundle Planner").
    Context {
        /// A numeric norm id, or a search pattern naming exactly one
        /// symbol.
        symbol: String,
        /// Why context is wanted: `understand`, `modify`, `debug`,
        /// `review`, `test`, or `refactor`.
        #[arg(long)]
        purpose: ContextPurpose,
        /// Maximum total estimated tokens across every included snippet.
        /// Defaults to `codekb-context`'s documented default (12000).
        #[arg(long)]
        budget: Option<usize>,
        #[command(flatten)]
        args: QueryArgs,
    },
}

/// Runs `codekb query <SUBCOMMAND>`.
///
/// # Errors
///
/// Returns [`CliError::NoActiveSnapshot`] if the repository has no active
/// snapshot, [`CliError::Query`] if the underlying query fails (including
/// `NotDerivable` from `codekb query explain`),
/// [`CliError::SymbolNotFound`] / [`CliError::AmbiguousSymbol`] if a
/// name-based symbol argument does not resolve to exactly one symbol, and
/// [`CliError::Context`] if `codekb query context`'s
/// [`codekb_context::plan_bundle`] fails.
pub fn run(command: QueryCommand) -> Result<(), CliError> {
    match command {
        QueryCommand::SearchSymbols { pattern, args } => run_search_symbols(&pattern, &args),
        QueryCommand::Symbol { symbol, args } => run_symbol(&symbol, &args),
        QueryCommand::References { symbol, args } => run_references(&symbol, &args),
        QueryCommand::Callers {
            symbol,
            include_candidates,
            args,
        } => run_callers(&symbol, include_candidates, &args),
        QueryCommand::Callees {
            symbol,
            include_candidates,
            args,
        } => run_callees(&symbol, include_candidates, &args),
        QueryCommand::Implementations { symbol, args } => run_implementations(&symbol, &args),
        QueryCommand::Overrides { symbol, args } => run_overrides(&symbol, &args),
        QueryCommand::Paths {
            from,
            to,
            include_candidates,
            min_completeness,
            max_depth,
            max_paths,
            args,
        } => run_paths(
            &from,
            &to,
            include_candidates,
            min_completeness.as_deref(),
            max_depth,
            max_paths,
            &args,
        ),
        QueryCommand::Impact { changed, args } => run_impact(&changed, &args),
        QueryCommand::Explain {
            root,
            affected,
            args,
        } => run_explain(&root, &affected, &args),
        QueryCommand::Effects { effect, args } => run_effects(&effect, &args),
        QueryCommand::ExplainEffect {
            effect,
            symbol,
            args,
        } => run_explain_effect(&effect, &symbol, &args),
        QueryCommand::Context {
            symbol,
            purpose,
            budget,
            args,
        } => run_context(&symbol, purpose, budget, &args),
    }
}

/// Opens `args.dir`'s repository store, resolves its active snapshot, opens
/// a [`QueryService`] over it, and hands both it and this invocation's
/// [`QueryLimits`] (from `args`' `--limit`/`--timeout-secs` overrides) to
/// `body`.
///
/// # Errors
///
/// Returns [`CliError::NoActiveSnapshot`] if the repository has no active
/// snapshot, or whatever error `body` returns.
fn with_service<F>(args: &QueryArgs, body: F) -> Result<(), CliError>
where
    F: FnOnce(&QueryService, QueryLimits) -> Result<(), CliError>,
{
    with_service_and_repo(args, |service, _repo, limits| body(service, limits))
}

/// Like [`with_service`], but also hands `body` the [`RepoRoot`] the
/// service was opened against -- needed only by `codekb query context`,
/// whose [`codekb_context::plan_bundle`] reads definition spans directly
/// from the repository's store (see that function's docs).
///
/// # Errors
///
/// Returns [`CliError::NoActiveSnapshot`] if the repository has no active
/// snapshot, or whatever error `body` returns.
fn with_service_and_repo<F>(args: &QueryArgs, body: F) -> Result<(), CliError>
where
    F: FnOnce(&QueryService, &RepoRoot, QueryLimits) -> Result<(), CliError>,
{
    let target = resolve_dir(args.dir.as_deref())?;
    let repo = RepoRoot::discover(&target)?;
    let store = Arc::new(Store::open(&repo.db_path())?);
    let snapshot = store.active_snapshot()?.ok_or(CliError::NoActiveSnapshot)?;
    let service = QueryService::open(store, snapshot)?.with_graph_cache_dir(repo.graph_cache_dir());
    let limits = limits_from(args);
    body(&service, &repo, limits)
}

/// Builds this invocation's [`QueryLimits`] from `args`' `--limit` and
/// `--timeout-secs` overrides, defaulting anything unset to
/// [`QueryLimits::default`].
fn limits_from(args: &QueryArgs) -> QueryLimits {
    let mut limits = QueryLimits::default();
    if let Some(limit) = args.limit {
        limits.max_results = limit;
    }
    if let Some(secs) = args.timeout_secs {
        limits.timeout = Duration::from_secs(secs);
    }
    limits
}

/// Resolves `arg` against `service` (see
/// [`codekb_query::QueryService::resolve_symbol`], shared with the MCP
/// server), bounding the fallback search by `limits`.
fn resolve_arg(service: &QueryService, limits: &QueryLimits, arg: &str) -> Result<u32, CliError> {
    Ok(service.resolve_symbol(arg, limits)?)
}

/// Tries the resident daemon first (Phase B'-2, plan/codekb.md item 17):
/// calls MCP tool `tool` with `arguments` through `commands::daemon`'s thin
/// client, and renders its answer exactly like the direct path would
/// (`render::emit_remote`) if that succeeds. Falls back to `local` --
/// running the same query directly against the store, exactly as if the
/// daemon did not exist -- for any daemon-path failure at all (disabled,
/// unreachable, spawn failed, handshake failed; see
/// `commands::daemon::try_remote_read`'s doc comment).
///
/// Every `run_*` function below builds `arguments` to mirror the
/// corresponding `codekb_mcp::params` struct's JSON shape exactly, so the
/// remote tool resolves name-or-id symbol arguments itself (server-side)
/// the same way `resolve_arg` does locally.
///
/// # Errors
///
/// Returns [`CliError`] if repository discovery fails, if rendering the
/// daemon's answer fails, or whatever `local` itself returns.
fn dispatch<F>(
    args: &QueryArgs,
    tool: &'static str,
    arguments: Option<Map<String, Value>>,
    local: F,
) -> Result<(), CliError>
where
    F: FnOnce() -> Result<(), CliError>,
{
    let target = resolve_dir(args.dir.as_deref())?;
    let repo = RepoRoot::discover(&target)?;
    match daemon::try_remote_read(&repo, tool, arguments) {
        daemon::RemoteRead::Answered(value) => render::emit_remote(&value, args.json),
        daemon::RemoteRead::ToolError(message) => Err(CliError::DaemonTool { message }),
        daemon::RemoteRead::Unavailable => local(),
    }
}

/// Inserts `key: value` into `map` only when `value` is `Some` -- an
/// absent key deserializes back to `None` for every `Option<T>` params
/// field in `codekb_mcp`'s params types (serde's derive treats a missing key on
/// an `Option<T>` field as `None` even without `#[serde(default)]`), so
/// there is no need to emit an explicit `null`.
fn insert_opt(map: &mut Map<String, Value>, key: &str, value: Option<impl Into<Value>>) {
    if let Some(value) = value {
        map.insert(key.to_owned(), value.into());
    }
}

fn run_search_symbols(pattern: &str, args: &QueryArgs) -> Result<(), CliError> {
    let mut params = Map::new();
    params.insert("pattern".to_owned(), Value::String(pattern.to_owned()));
    insert_opt(&mut params, "limit", args.limit);
    dispatch(args, "search_symbols", Some(params), || {
        with_service(args, |service, limits| {
            let response = service.search_symbols(pattern, &limits)?;
            render::emit(&response, args.json, |results: &Vec<_>| {
                render::print_symbol_table(results);
            })
        })
    })
}

fn run_symbol(symbol: &str, args: &QueryArgs) -> Result<(), CliError> {
    let mut params = Map::new();
    params.insert("symbol".to_owned(), Value::String(symbol.to_owned()));
    dispatch(args, "get_symbol", Some(params), || {
        with_service(args, |service, limits| {
            let norm_id = resolve_arg(service, &limits, symbol)?;
            let response = service.get_symbol(norm_id)?;
            render::emit(&response, args.json, render::print_symbol_details)
        })
    })
}

fn run_references(symbol: &str, args: &QueryArgs) -> Result<(), CliError> {
    let mut params = Map::new();
    params.insert("symbol".to_owned(), Value::String(symbol.to_owned()));
    insert_opt(&mut params, "limit", args.limit);
    dispatch(args, "find_references", Some(params), || {
        with_service(args, |service, limits| {
            let norm_id = resolve_arg(service, &limits, symbol)?;
            let response = service.find_references(norm_id, &limits)?;
            render::emit(&response, args.json, |results: &Vec<_>| {
                render::print_symbol_table(results);
            })
        })
    })
}

fn run_callers(symbol: &str, include_candidates: bool, args: &QueryArgs) -> Result<(), CliError> {
    let mut params = Map::new();
    params.insert("symbol".to_owned(), Value::String(symbol.to_owned()));
    params.insert(
        "include_candidates".to_owned(),
        Value::Bool(include_candidates),
    );
    insert_opt(&mut params, "limit", args.limit);
    dispatch(args, "find_callers", Some(params), || {
        with_service(args, |service, limits| {
            let norm_id = resolve_arg(service, &limits, symbol)?;
            let response = service.find_callers(norm_id, include_candidates, &limits)?;
            render::emit(&response, args.json, |results: &Vec<_>| {
                render::print_call_refs(results);
            })
        })
    })
}

fn run_callees(symbol: &str, include_candidates: bool, args: &QueryArgs) -> Result<(), CliError> {
    let mut params = Map::new();
    params.insert("symbol".to_owned(), Value::String(symbol.to_owned()));
    params.insert(
        "include_candidates".to_owned(),
        Value::Bool(include_candidates),
    );
    insert_opt(&mut params, "limit", args.limit);
    dispatch(args, "find_callees", Some(params), || {
        with_service(args, |service, limits| {
            let norm_id = resolve_arg(service, &limits, symbol)?;
            let response = service.find_callees(norm_id, include_candidates, &limits)?;
            render::emit(&response, args.json, |results: &Vec<_>| {
                render::print_call_refs(results);
            })
        })
    })
}

fn run_implementations(symbol: &str, args: &QueryArgs) -> Result<(), CliError> {
    let mut params = Map::new();
    params.insert("symbol".to_owned(), Value::String(symbol.to_owned()));
    dispatch(args, "find_implementations", Some(params), || {
        with_service(args, |service, limits| {
            let norm_id = resolve_arg(service, &limits, symbol)?;
            let response = service.find_implementations(norm_id, &limits)?;
            render::emit(&response, args.json, |results: &Vec<_>| {
                render::print_symbol_table(results);
            })
        })
    })
}

fn run_overrides(symbol: &str, args: &QueryArgs) -> Result<(), CliError> {
    let mut params = Map::new();
    params.insert("symbol".to_owned(), Value::String(symbol.to_owned()));
    dispatch(args, "find_overrides", Some(params), || {
        with_service(args, |service, limits| {
            let norm_id = resolve_arg(service, &limits, symbol)?;
            let response = service.find_overrides(norm_id, &limits)?;
            render::emit(&response, args.json, render::print_overrides)
        })
    })
}

fn run_paths(
    from: &str,
    to: &str,
    include_candidates: bool,
    min_completeness: Option<&str>,
    max_depth: Option<u32>,
    max_paths: Option<usize>,
    args: &QueryArgs,
) -> Result<(), CliError> {
    // Built from the raw `--min-completeness` string, not the parsed
    // `CandidateCompleteness` below: `find_paths`'s tool param is the same
    // `snake_case` string the CLI flag takes, and the remote tool parses it
    // itself server-side, so there is no need to parse-then-reformat it.
    let mut params = Map::new();
    params.insert("from".to_owned(), Value::String(from.to_owned()));
    params.insert("to".to_owned(), Value::String(to.to_owned()));
    params.insert(
        "include_candidates".to_owned(),
        Value::Bool(include_candidates),
    );
    if let Some(text) = min_completeness {
        params.insert(
            "min_completeness".to_owned(),
            Value::String(text.to_owned()),
        );
    }
    insert_opt(&mut params, "max_depth", max_depth);
    insert_opt(&mut params, "max_paths", max_paths);

    let min_completeness = min_completeness
        .map(resolve::parse_candidate_completeness)
        .transpose()?;

    dispatch(args, "find_paths", Some(params), || {
        with_service(args, |service, mut limits| {
            if let Some(depth) = max_depth {
                limits.max_depth = depth;
            }
            if let Some(paths) = max_paths {
                limits.max_paths = paths;
            }
            let from_id = resolve_arg(service, &limits, from)?;
            let to_id = resolve_arg(service, &limits, to)?;
            let response = service.find_paths(
                from_id,
                to_id,
                include_candidates,
                min_completeness,
                &limits,
            )?;
            render::emit(&response, args.json, |results: &Vec<_>| {
                render::print_paths(results);
            })
        })
    })
}

/// Splits `changed` on `,`, trimming and dropping empty segments -- shared
/// by [`run_impact`]'s local and remote paths so both see the exact same
/// list of changed symbols.
fn split_changed(changed: &str) -> Vec<&str> {
    changed
        .split(',')
        .map(str::trim)
        .filter(|part| !part.is_empty())
        .collect()
}

fn run_impact(changed: &str, args: &QueryArgs) -> Result<(), CliError> {
    let mut params = Map::new();
    params.insert(
        "changed".to_owned(),
        Value::Array(
            split_changed(changed)
                .into_iter()
                .map(|part| Value::String(part.to_owned()))
                .collect(),
        ),
    );
    insert_opt(&mut params, "limit", args.limit);
    dispatch(args, "change_impact", Some(params), || {
        with_service(args, |service, limits| {
            let mut changed_ids = Vec::new();
            for trimmed in split_changed(changed) {
                changed_ids.push(resolve_arg(service, &limits, trimmed)?);
            }
            let response = service.change_impact(&changed_ids, &limits)?;
            render::emit(&response, args.json, render::print_impact)
        })
    })
}

fn run_explain(root: &str, affected: &str, args: &QueryArgs) -> Result<(), CliError> {
    let mut params = Map::new();
    params.insert("root".to_owned(), Value::String(root.to_owned()));
    params.insert("affected".to_owned(), Value::String(affected.to_owned()));
    dispatch(args, "explain_relation", Some(params), || {
        with_service(args, |service, limits| {
            let root_id = resolve_arg(service, &limits, root)?;
            let affected_id = resolve_arg(service, &limits, affected)?;
            let response = service.explain_impact(root_id, affected_id)?;
            render::emit(&response, args.json, render::print_derivation)
        })
    })
}

fn run_effects(effect: &str, args: &QueryArgs) -> Result<(), CliError> {
    let mut params = Map::new();
    params.insert("effect".to_owned(), Value::String(effect.to_owned()));
    insert_opt(&mut params, "limit", args.limit);
    dispatch(args, "find_effects", Some(params), || {
        with_service(args, |service, limits| {
            let response = service.effects(effect, &limits)?;
            render::emit(&response, args.json, render::print_effects)
        })
    })
}

fn run_explain_effect(effect: &str, symbol: &str, args: &QueryArgs) -> Result<(), CliError> {
    let mut params = Map::new();
    params.insert("effect".to_owned(), Value::String(effect.to_owned()));
    params.insert("symbol".to_owned(), Value::String(symbol.to_owned()));
    dispatch(args, "explain_effect", Some(params), || {
        with_service(args, |service, limits| {
            let symbol_id = resolve_arg(service, &limits, symbol)?;
            let response = service.explain_effect(effect, symbol_id)?;
            render::emit(&response, args.json, render::print_derivation)
        })
    })
}

fn run_context(
    symbol: &str,
    purpose: ContextPurpose,
    budget: Option<usize>,
    args: &QueryArgs,
) -> Result<(), CliError> {
    let mut params = Map::new();
    params.insert("symbol".to_owned(), Value::String(symbol.to_owned()));
    params.insert("purpose".to_owned(), Value::String(purpose.to_string()));
    insert_opt(&mut params, "budget", budget);

    let target = resolve_dir(args.dir.as_deref())?;
    let repo = RepoRoot::discover(&target)?;
    // `get_context_bundle`'s tool answer is a `Response<ContextBundle>`
    // envelope (`codekb-mcp`'s `tools::context` module docs); direct mode's
    // `--json` prints the unwrapped `ContextBundle` instead
    // (`render::emit_context_bundle`), so `results` is pulled back out here
    // to keep the two paths' `--json` output shapes equal.
    match daemon::try_remote_read(&repo, "get_context_bundle", Some(params)) {
        daemon::RemoteRead::Answered(envelope) => {
            let bundle = envelope.get("results").cloned().unwrap_or(Value::Null);
            return render::emit_remote(&bundle, args.json);
        }
        daemon::RemoteRead::ToolError(message) => return Err(CliError::DaemonTool { message }),
        daemon::RemoteRead::Unavailable => {}
    }

    with_service_and_repo(args, |service, repo, limits| {
        let norm_id = resolve_arg(service, &limits, symbol)?;
        let mut request = BundleRequest::new(norm_id, purpose);
        if let Some(budget) = budget {
            request = request.with_budget_tokens(budget);
        }
        let bundle = plan_bundle(service, repo, &request)?;
        render::emit_context_bundle(&bundle, args.json)
    })
}

/// Store-backed test for `codekb query effects`/`explain-effect`
/// (plan/codekb.md Phase 13b OBJECTIVE E): invokes the real `run_effects`/
/// `run_explain_effect` command functions against a repository whose store
/// was built directly (bypassing `codekb update`'s real extraction
/// toolchains, exactly like `codekb-query`'s own store-backed effect tests)
/// -- a minimal, self-contained fixture rather than the heavier
/// subprocess-driven `fixtures/cxx/virtual_override` pattern
/// `tests/cli.rs` uses for other `codekb query` subcommands, since that
/// fixture has no effect facts at all.
#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::items_after_statements,
    reason = "test code"
)]
mod tests {
    use std::path::PathBuf;

    use codekb_core::{Config, init_repository};
    use codekb_normalize::normalize_snapshot;
    use codekb_schema::{
        BuildContextId, CallSiteFact, CallSiteId, CallTargetFact, DispatchKind, EdgeModality,
        Evidence, EvidenceId, FactBatch, FactOrigin, FileFact, FileId, Language, RelationFact,
        RelationKind, Resolution, SemanticAuthority, SnapshotState, SourceSpan, StableSymbolKey,
        SymbolFact, SymbolId, SymbolKind, Visibility,
    };
    use codekb_store::Store;

    use super::{QueryArgs, run_effects, run_explain_effect};
    use crate::error::CliError;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "codekb-cli-query-effects-test-{tag}-{}",
            std::process::id()
        ));
        if std::fs::remove_dir_all(&dir).is_err() {
            // first run: nothing to clean up
        }
        std::fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    fn span(file: FileId, line: u32) -> SourceSpan {
        SourceSpan {
            file,
            start_line: line,
            start_col: 1,
            end_line: line,
            end_col: 2,
        }
    }

    fn key(path: &str) -> StableSymbolKey {
        StableSymbolKey {
            schema_version: 1,
            language: Language::Rust,
            package_or_crate: "app".to_owned(),
            semantic_path: path.to_owned(),
            kind: SymbolKind::Function,
            signature_fingerprint: u128::try_from(path.len()).unwrap_or(0),
        }
    }

    fn symbol(
        id: u32,
        path: &str,
        visibility: Visibility,
        build_context: BuildContextId,
        evidence_id: u64,
    ) -> SymbolFact {
        let stable_key = key(path);
        SymbolFact {
            id: SymbolId(id),
            stable_key: stable_key.clone(),
            language: stable_key.language,
            kind: stable_key.kind,
            display_name: path.to_owned(),
            qualified_name: path.to_owned(),
            definition: None,
            build_context,
            visibility,
            evidence: EvidenceId(evidence_id),
        }
    }

    fn relation(
        subject: u32,
        kind: RelationKind,
        object: u32,
        build_context: BuildContextId,
        evidence_id: u64,
    ) -> RelationFact {
        RelationFact {
            subject: SymbolId(subject),
            kind,
            object: SymbolId(object),
            build_context,
            evidence: EvidenceId(evidence_id),
        }
    }

    fn evidence(id: u64, build_context: BuildContextId, file: FileId) -> Evidence {
        Evidence {
            id: EvidenceId(id),
            source_span: Some(span(file, 1)),
            expansion_span: None,
            origin: FactOrigin::RustAnalyzer,
            extractor_version: "1.0.0".to_owned(),
            build_context,
            semantic_authority: SemanticAuthority::CompilerResolved,
        }
    }

    /// Builds a fresh repository at a temp directory with an already-active
    /// snapshot: `app::helper` exactly calls `app::panicker`, a direct
    /// `panics` source -- just enough for `codekb query effects panics` and
    /// `codekb query explain-effect --effect panics --symbol app::helper`
    /// to both have a real, non-trivial answer.
    fn prepared_repo(tag: &str) -> PathBuf {
        let dir = temp_dir(tag);
        let config = Config::default_for(tag);
        let repo = init_repository(&dir, &config).expect("init repository");

        let store = Store::open(&repo.db_path()).expect("open store");
        let snapshot = store.create_snapshot(1, "test").expect("create snapshot");
        store
            .advance_snapshot(snapshot, SnapshotState::Extracting)
            .expect("creating -> extracting");
        let bc0 = store
            .intern_build_context(snapshot, Language::Rust, "hash-a", "{}")
            .expect("intern build context");
        let file0 = FileId(0);

        const HELPER: u32 = 0;
        const PANICKER: u32 = 1;

        let batch = FactBatch {
            files: vec![FileFact {
                id: file0,
                relative_path: "src/lib.rs".to_owned(),
            }],
            types: Vec::new(),
            symbols: vec![
                symbol(HELPER, "app::helper", Visibility::Public, bc0, 0),
                symbol(PANICKER, "app::panicker", Visibility::Private, bc0, 1),
            ],
            relations: vec![relation(PANICKER, RelationKind::Panics, PANICKER, bc0, 2)],
            call_sites: vec![CallSiteFact {
                id: CallSiteId(0),
                caller: SymbolId(HELPER),
                span: span(file0, 5),
                dispatch: DispatchKind::Direct,
                declared_target: None,
                receiver_type: None,
                resolution: Resolution::Exact,
                build_context: bc0,
                evidence: EvidenceId(3),
            }],
            call_targets: vec![CallTargetFact {
                call_site: CallSiteId(0),
                target: SymbolId(PANICKER),
                modality: EdgeModality::Must,
                evidence: EvidenceId(4),
            }],
            evidence: (0..=4).map(|id| evidence(id, bc0, file0)).collect(),
        };
        store
            .ingest_batch(snapshot, &batch, "1.0.0", Some(1))
            .expect("ingest batch");

        store
            .advance_snapshot(snapshot, SnapshotState::Normalizing)
            .expect("extracting -> normalizing");
        normalize_snapshot(&store, snapshot).expect("normalize snapshot");
        store
            .advance_snapshot(snapshot, SnapshotState::Validating)
            .expect("normalizing -> validating");
        store
            .advance_snapshot(snapshot, SnapshotState::Ready)
            .expect("validating -> ready");
        store.activate_snapshot(snapshot).expect("activate");

        dir
    }

    fn args(dir: &std::path::Path) -> QueryArgs {
        QueryArgs {
            dir: Some(dir.to_path_buf()),
            json: true,
            limit: None,
            timeout_secs: None,
        }
    }

    #[test]
    fn run_effects_answers_against_a_real_store() {
        let dir = prepared_repo("run-effects");
        run_effects("panics", &args(&dir)).expect("run_effects");
    }

    #[test]
    fn run_explain_effect_answers_against_a_real_store() {
        let dir = prepared_repo("run-explain-effect");
        run_explain_effect("panics", "app::helper", &args(&dir)).expect("run_explain_effect");
    }

    #[test]
    fn run_effects_unknown_effect_name_is_an_error() {
        let dir = prepared_repo("run-effects-unknown");
        let err = run_effects("not_a_real_effect", &args(&dir))
            .expect_err("unknown effect name must be rejected");
        assert!(matches!(err, CliError::Query(_)));
    }
}
