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
use std::time::Duration;

use clap::{Args, Subcommand};
use codekb_context::{BundleRequest, ContextPurpose, plan_bundle};
use codekb_core::RepoRoot;
use codekb_query::{QueryLimits, QueryService};
use codekb_store::Store;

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
    F: FnOnce(&QueryService<'_>, QueryLimits) -> Result<(), CliError>,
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
    F: FnOnce(&QueryService<'_>, &RepoRoot, QueryLimits) -> Result<(), CliError>,
{
    let target = resolve_dir(args.dir.as_deref())?;
    let repo = RepoRoot::discover(&target)?;
    let store = Store::open(&repo.db_path())?;
    let snapshot = store.active_snapshot()?.ok_or(CliError::NoActiveSnapshot)?;
    let service = QueryService::open(&store, snapshot)?;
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
fn resolve_arg(
    service: &QueryService<'_>,
    limits: &QueryLimits,
    arg: &str,
) -> Result<u32, CliError> {
    Ok(service.resolve_symbol(arg, limits)?)
}

fn run_search_symbols(pattern: &str, args: &QueryArgs) -> Result<(), CliError> {
    with_service(args, |service, limits| {
        let response = service.search_symbols(pattern, &limits)?;
        render::emit(&response, args.json, |results: &Vec<_>| {
            render::print_symbol_table(results);
        })
    })
}

fn run_symbol(symbol: &str, args: &QueryArgs) -> Result<(), CliError> {
    with_service(args, |service, limits| {
        let norm_id = resolve_arg(service, &limits, symbol)?;
        let response = service.get_symbol(norm_id)?;
        render::emit(&response, args.json, render::print_symbol_details)
    })
}

fn run_references(symbol: &str, args: &QueryArgs) -> Result<(), CliError> {
    with_service(args, |service, limits| {
        let norm_id = resolve_arg(service, &limits, symbol)?;
        let response = service.find_references(norm_id, &limits)?;
        render::emit(&response, args.json, |results: &Vec<_>| {
            render::print_symbol_table(results);
        })
    })
}

fn run_callers(symbol: &str, include_candidates: bool, args: &QueryArgs) -> Result<(), CliError> {
    with_service(args, |service, limits| {
        let norm_id = resolve_arg(service, &limits, symbol)?;
        let response = service.find_callers(norm_id, include_candidates, &limits)?;
        render::emit(&response, args.json, |results: &Vec<_>| {
            render::print_call_refs(results);
        })
    })
}

fn run_callees(symbol: &str, include_candidates: bool, args: &QueryArgs) -> Result<(), CliError> {
    with_service(args, |service, limits| {
        let norm_id = resolve_arg(service, &limits, symbol)?;
        let response = service.find_callees(norm_id, include_candidates, &limits)?;
        render::emit(&response, args.json, |results: &Vec<_>| {
            render::print_call_refs(results);
        })
    })
}

fn run_implementations(symbol: &str, args: &QueryArgs) -> Result<(), CliError> {
    with_service(args, |service, limits| {
        let norm_id = resolve_arg(service, &limits, symbol)?;
        let response = service.find_implementations(norm_id, &limits)?;
        render::emit(&response, args.json, |results: &Vec<_>| {
            render::print_symbol_table(results);
        })
    })
}

fn run_overrides(symbol: &str, args: &QueryArgs) -> Result<(), CliError> {
    with_service(args, |service, limits| {
        let norm_id = resolve_arg(service, &limits, symbol)?;
        let response = service.find_overrides(norm_id, &limits)?;
        render::emit(&response, args.json, render::print_overrides)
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
    let min_completeness = min_completeness
        .map(resolve::parse_candidate_completeness)
        .transpose()?;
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
}

fn run_impact(changed: &str, args: &QueryArgs) -> Result<(), CliError> {
    with_service(args, |service, limits| {
        let mut changed_ids = Vec::new();
        for part in changed.split(',') {
            let trimmed = part.trim();
            if trimmed.is_empty() {
                continue;
            }
            changed_ids.push(resolve_arg(service, &limits, trimmed)?);
        }
        let response = service.change_impact(&changed_ids, &limits)?;
        render::emit(&response, args.json, render::print_impact)
    })
}

fn run_explain(root: &str, affected: &str, args: &QueryArgs) -> Result<(), CliError> {
    with_service(args, |service, limits| {
        let root_id = resolve_arg(service, &limits, root)?;
        let affected_id = resolve_arg(service, &limits, affected)?;
        let response = service.explain_impact(root_id, affected_id)?;
        render::emit(&response, args.json, render::print_derivation)
    })
}

fn run_context(
    symbol: &str,
    purpose: ContextPurpose,
    budget: Option<usize>,
    args: &QueryArgs,
) -> Result<(), CliError> {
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
