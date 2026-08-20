//! [`QueryService::resolve_symbol`]: the name-or-id convenience shared by
//! every caller that accepts a symbol argument as either a numeric norm id
//! or a search pattern (`plan/codekb.md` Phase 10 CLI convenience, reused
//! as-is by the MCP server so both surfaces resolve symbol arguments
//! identically).
//!
//! Originally lived in `codekb-cli` as a pure function parameterized over an
//! injected search closure; moved here so `codekb-mcp` does not need to
//! depend on `codekb-cli` (or duplicate the resolution logic) to offer the
//! same convenience over its own string-typed tool parameters.

use codekb_store::NormSymbol;

use crate::error::QueryError;
use crate::limits::QueryLimits;
use crate::service::QueryService;
use crate::symbol::SymbolRef;

/// Errors from [`QueryService::resolve_symbol`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum ResolveError {
    /// The fallback search itself failed.
    #[error(transparent)]
    Query(#[from] QueryError),

    /// `arg` did not parse as a norm id, and the fallback search matched no
    /// symbol.
    #[error("no symbol matches '{pattern}'")]
    NotFound {
        /// The search pattern that matched nothing.
        pattern: String,
    },

    /// `arg` did not parse as a norm id, and the fallback search matched
    /// more than one symbol.
    #[error("'{pattern}' matches multiple symbols: {matches:?}")]
    Ambiguous {
        /// The search pattern that matched more than one symbol.
        pattern: String,
        /// Every match, rendered as `"<qualified_name> (norm <id>) at
        /// <file>:<line>"` -- the definition site is what keeps two
        /// same-named matches (C++ overloads) distinguishable, so a user
        /// can pick one by its numeric norm id (dogfooding finding
        /// 2026-08-13 on Autoware: the two `DefaultPlanner::initialize`
        /// overloads rendered identically apart from the norm id). Falls
        /// back to `"<qualified_name> (norm <id>)"` for a match with no
        /// recorded definition.
        matches: Vec<String>,
    },
}

impl QueryService {
    /// Resolves `arg` to a norm id, trying, in order:
    ///
    /// 1. **Numeric**: if `arg` parses as a `u32`, it is used directly (its
    ///    existence in this snapshot is left for the caller's subsequent
    ///    query to check, via [`QueryError::UnknownNormId`]).
    /// 2. **Exact qualified-name match**: `arg` equals some symbol's
    ///    qualified name exactly (checked against
    ///    [`QueryService::search_symbols`]'s substring results, which is a
    ///    superset). Wins over substring ambiguity -- `path::to::f` must
    ///    resolve to that function even though the substring search also
    ///    matches `path::to::f::{closure#0}` or `path::to::f_helper`
    ///    (dogfooding finding 2026-08-09). More than one *exact* match
    ///    (C++ overloads share a qualified name) is reported as
    ///    [`ResolveError::Ambiguous`] right here rather than falling
    ///    through: the later steps can only re-match the same set, and
    ///    the exact set is the sharpest one to show.
    /// 3. **Segment-subsequence match** (plan/codekb.md item 26): `arg`'s
    ///    `::`-split segments appear, in order, as a subsequence of some
    ///    symbol's segments, anchored at both ends -- `arg`'s first segment
    ///    equals the symbol's first segment (typically the crate), `arg`'s
    ///    last segment equals the symbol's last segment (the leaf item),
    ///    and any of the symbol's *interior* segments may be skipped. This
    ///    resolves the `pub use`-style re-export path this crate's own
    ///    "Dogfooding codekb" guidance documents as valid
    ///    (`codekb_store::Store::ingest_batch`) to the fully
    ///    module-qualified symbol it names
    ///    (`codekb_store::store::Store::ingest_batch`) without indexing any
    ///    alias fact -- see `segment_subsequence_match`. Tried against
    ///    *every* norm symbol in the snapshot, not just
    ///    `search_symbols`'s substring results: a re-export path is, by
    ///    construction, usually not a substring of the module-qualified
    ///    name at all.
    /// 4. **Leaf-boundary suffix match** (plan/codekb.md item 47): `arg`
    ///    equals some symbol's qualified name or a `::`-aligned suffix of it
    ///    (`handle_sse` names `codekb_viz::stream::handle_sse`; so does
    ///    `stream::handle_sse`). This is what makes a function reachable by
    ///    its leaf name even though the substring step below also matches
    ///    its own closures (`handle_sse::{closure#0}` -- every closure
    ///    contains its parent's name) and mere name-prefix siblings
    ///    (`broadcast_event` vs `broadcast_event_only_...`; dogfooding
    ///    finding 2026-08-20). Deliberately placed *after* step 3: a
    ///    hypothetical `x::a::c` boundary-suffix-matches the argument
    ///    `a::c` and would otherwise steal a resolution step 3 gives
    ///    uniquely to `a::b::c` -- below step 3, this step only ever fires
    ///    on inputs that previously errored as ambiguous (its candidates
    ///    are a subset of step 5's, which needed to hold more than one).
    /// 5. **Substring search**: falls back to `search_symbols`'s own
    ///    results (step 2's superset), succeeding if exactly one remains --
    ///    or, when several remain but every other candidate is a
    ///    `::`-descendant of a single one (a function plus its own closures
    ///    or nested items, matched by a partial pattern like `handle_ss`),
    ///    resolving to that sole ancestor (plan/codekb.md item 47; same
    ///    only-previously-ambiguous property as step 4).
    ///
    /// Each step only runs if the previous one did not produce a unique
    /// match; a step that matches more than one symbol resolves the whole
    /// call as [`ResolveError::Ambiguous`] rather than falling through to
    /// the next step (step 5's sole-ancestor collapse being the one
    /// documented exception).
    ///
    /// # Errors
    ///
    /// Returns [`ResolveError::Query`] if the fallback search itself fails,
    /// [`ResolveError::NotFound`] if no step matches any symbol, and
    /// [`ResolveError::Ambiguous`] (listing every match) if a step matches
    /// more than one.
    pub fn resolve_symbol(&self, arg: &str, limits: &QueryLimits) -> Result<u32, ResolveError> {
        if let Ok(norm_id) = arg.parse::<u32>() {
            return Ok(norm_id);
        }
        let response = self.search_symbols(arg, limits)?;
        let exact: Vec<_> = response
            .results
            .iter()
            .filter(|symbol| symbol.qualified_name == arg)
            .collect();
        match exact.as_slice() {
            [] => {}
            [symbol] => return Ok(symbol.norm_id),
            symbols => {
                return Err(ResolveError::Ambiguous {
                    pattern: arg.to_owned(),
                    matches: symbols
                        .iter()
                        .map(|symbol| render_ambiguity_match(symbol))
                        .collect(),
                });
            }
        }

        let arg_segments: Vec<&str> = arg.split("::").collect();
        let subsequence_matches: Vec<&NormSymbol> = self
            .norm_symbols
            .iter()
            .filter(|norm| {
                let symbol_segments: Vec<&str> = norm.qualified_name.split("::").collect();
                segment_subsequence_match(&arg_segments, &symbol_segments)
            })
            .collect();
        match subsequence_matches.as_slice() {
            [] => {}
            [norm] => return Ok(norm.id),
            _ => {
                return Err(ResolveError::Ambiguous {
                    pattern: arg.to_owned(),
                    matches: subsequence_matches
                        .iter()
                        .map(|norm| {
                            self.symbol_ref(norm.id)
                                .map(|symbol| render_ambiguity_match(&symbol))
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                });
            }
        }

        let leaf_matches: Vec<&SymbolRef> = response
            .results
            .iter()
            .filter(|symbol| boundary_suffix_match(arg, &symbol.qualified_name))
            .collect();
        match leaf_matches.as_slice() {
            [] => {}
            [symbol] => return Ok(symbol.norm_id),
            symbols => {
                return Err(ResolveError::Ambiguous {
                    pattern: arg.to_owned(),
                    matches: symbols
                        .iter()
                        .map(|symbol| render_ambiguity_match(symbol))
                        .collect(),
                });
            }
        }

        match response.results.as_slice() {
            [] => Err(ResolveError::NotFound {
                pattern: arg.to_owned(),
            }),
            [symbol] => Ok(symbol.norm_id),
            symbols => {
                if let Some(ancestor) = sole_ancestor(symbols) {
                    return Ok(ancestor.norm_id);
                }
                Err(ResolveError::Ambiguous {
                    pattern: arg.to_owned(),
                    matches: response
                        .results
                        .iter()
                        .map(render_ambiguity_match)
                        .collect(),
                })
            }
        }
    }
}

/// Renders one [`ResolveError::Ambiguous`] candidate. The definition site
/// is appended whenever the snapshot records one because it is what keeps
/// two same-named matches apart -- C++ overloads share their qualified
/// name, so `"<name> (norm <id>)"` alone gave the user nothing to choose
/// by except the (opaque) norm id.
fn render_ambiguity_match(symbol: &SymbolRef) -> String {
    match &symbol.definition {
        Some(location) => format!(
            "{} (norm {}) at {}:{}",
            symbol.qualified_name, symbol.norm_id, location.file, location.line
        ),
        None => format!("{} (norm {})", symbol.qualified_name, symbol.norm_id),
    }
}

/// Whether `qualified_name` ends with `arg` at a `::` segment boundary:
/// either the two are equal, or `qualified_name` ends with `"::" + arg`
/// (so `handle_sse` and `stream::handle_sse` both match
/// `codekb_viz::stream::handle_sse`, while `_sse` and `handle_sse`'s own
/// closure child `handle_sse::{closure#0}` do not) -- step 4 of
/// [`QueryService::resolve_symbol`]'s ladder.
fn boundary_suffix_match(arg: &str, qualified_name: &str) -> bool {
    qualified_name == arg
        || qualified_name
            .strip_suffix(arg)
            .is_some_and(|prefix| prefix.ends_with("::"))
}

/// The single candidate every *other* candidate is a `::`-descendant of
/// (its qualified name extended by `::` and more segments), if one exists --
/// step 5's ancestor collapse in [`QueryService::resolve_symbol`]'s ladder.
/// Two same-named candidates (C++ overloads) are never each other's
/// descendants, so a set containing both has no sole ancestor and stays
/// ambiguous.
fn sole_ancestor(candidates: &[SymbolRef]) -> Option<&SymbolRef> {
    let mut ancestor: Option<&SymbolRef> = None;
    for candidate in candidates {
        let is_ancestor_of_all = candidates.iter().all(|other| {
            other.norm_id == candidate.norm_id
                || other
                    .qualified_name
                    .strip_prefix(&candidate.qualified_name)
                    .is_some_and(|rest| rest.starts_with("::"))
        });
        if is_ancestor_of_all {
            if ancestor.is_some() {
                // Unreachable with real data (two mutual ancestors would
                // have to share a qualified name, and equal names are not
                // descendants of each other), but never silently pick one.
                return None;
            }
            ancestor = Some(candidate);
        }
    }
    ancestor
}

/// Whether `arg_segments` matches `symbol_segments` under the
/// segment-subsequence rule [`QueryService::resolve_symbol`] documents:
/// `arg_segments` must appear, in order, as a subsequence of
/// `symbol_segments`, anchored at both ends -- the first segment of each
/// must be equal (typically the crate), and the last segment of each must
/// be equal (the leaf item); any of `symbol_segments`' *interior* entries
/// (excluding the first and last) may be skipped, and more than one gap is
/// allowed.
///
/// Both empty and single-element inputs are handled without panicking:
/// an empty side never matches, and when either side has exactly one
/// segment there is no interior to skip through, so the two end anchors
/// (which then coincide) are the whole check.
fn segment_subsequence_match(arg_segments: &[&str], symbol_segments: &[&str]) -> bool {
    let (Some(&arg_first), Some(&arg_last)) = (arg_segments.first(), arg_segments.last()) else {
        return false;
    };
    let (Some(&symbol_first), Some(&symbol_last)) =
        (symbol_segments.first(), symbol_segments.last())
    else {
        return false;
    };
    if arg_first != symbol_first || arg_last != symbol_last {
        return false;
    }

    let arg_interior = interior(arg_segments);
    let symbol_interior = interior(symbol_segments);
    let mut symbol_iter = symbol_interior.iter();
    arg_interior
        .iter()
        .all(|segment| symbol_iter.any(|candidate| candidate == segment))
}

/// `segments` with its first and last elements dropped (an empty slice if
/// `segments` has fewer than two elements) -- the span
/// [`segment_subsequence_match`]'s interior subsequence check runs over.
fn interior<'a>(segments: &'a [&'a str]) -> &'a [&'a str] {
    let without_first = segments.get(1..).unwrap_or(&[]);
    let interior_len = without_first.len().saturating_sub(1);
    without_first.get(..interior_len).unwrap_or(&[])
}

#[cfg(test)]
#[allow(clippy::indexing_slicing, reason = "test code")]
mod tests {
    use codekb_schema::{Language, SymbolKind};

    use super::{boundary_suffix_match, segment_subsequence_match, sole_ancestor};
    use crate::symbol::SymbolRef;

    fn segs(path: &str) -> Vec<&str> {
        path.split("::").collect()
    }

    fn sym(norm_id: u32, qualified_name: &str) -> SymbolRef {
        SymbolRef {
            norm_id,
            qualified_name: qualified_name.to_owned(),
            kind: SymbolKind::Function,
            language: Language::Rust,
            definition: None,
        }
    }

    #[test]
    fn boundary_suffix_matches_leaf_and_aligned_suffixes() {
        let name = "codekb_viz::stream::handle_sse";
        assert!(boundary_suffix_match("handle_sse", name));
        assert!(boundary_suffix_match("stream::handle_sse", name));
        assert!(boundary_suffix_match(name, name));
    }

    #[test]
    fn boundary_suffix_rejects_unaligned_and_descendant_names() {
        assert!(!boundary_suffix_match(
            "_sse",
            "codekb_viz::stream::handle_sse"
        ));
        assert!(!boundary_suffix_match(
            "ream::handle_sse",
            "codekb_viz::stream::handle_sse"
        ));
        assert!(!boundary_suffix_match(
            "handle_sse",
            "codekb_viz::stream::handle_sse::{closure#0}"
        ));
        assert!(!boundary_suffix_match(
            "broadcast_event",
            "tests::broadcast_event_only_reaches_clients"
        ));
    }

    #[test]
    fn sole_ancestor_collapses_a_function_and_its_closures() {
        let candidates = [
            sym(1, "a::b::f"),
            sym(2, "a::b::f::{closure#0}"),
            sym(3, "a::b::f::{closure#1}::{closure#0}"),
        ];
        assert_eq!(
            sole_ancestor(&candidates).map(|symbol| symbol.norm_id),
            Some(1)
        );
    }

    #[test]
    fn sole_ancestor_rejects_unrelated_candidates_and_overload_pairs() {
        let unrelated = [sym(1, "a::f"), sym(2, "b::f")];
        assert!(sole_ancestor(&unrelated).is_none());
        // Two overloads sharing a qualified name are not each other's
        // descendants, so even with a closure child present the set has no
        // sole ancestor.
        let overloads = [sym(1, "a::f"), sym(2, "a::f"), sym(3, "a::f::{closure#0}")];
        assert!(sole_ancestor(&overloads).is_none());
        assert!(sole_ancestor(&[]).is_none());
    }

    #[test]
    fn elided_middle_module_matches() {
        let arg = segs("codekb_store::Store::ingest_batch");
        let symbol = segs("codekb_store::store::Store::ingest_batch");
        assert!(segment_subsequence_match(&arg, &symbol));
    }

    #[test]
    fn multiple_elisions_match() {
        let arg = segs("a::x::y::z");
        let symbol = segs("a::p::x::q::y::r::z");
        assert!(segment_subsequence_match(&arg, &symbol));
    }

    #[test]
    fn out_of_order_segments_do_not_match() {
        let arg = segs("a::y::x::z");
        let symbol = segs("a::x::y::z");
        assert!(!segment_subsequence_match(&arg, &symbol));
    }

    #[test]
    fn a_different_tail_does_not_match() {
        let arg = segs("codekb_store::Store::ingest_batch");
        let symbol = segs("codekb_store::store::Store::ingest_session");
        assert!(!segment_subsequence_match(&arg, &symbol));
    }

    #[test]
    fn a_different_crate_does_not_match() {
        let arg = segs("codekb_store::Store::ingest_batch");
        let symbol = segs("codekb_query::store::Store::ingest_batch");
        assert!(!segment_subsequence_match(&arg, &symbol));
    }

    #[test]
    fn exact_path_matches_trivially() {
        let arg = segs("codekb_store::store::Store::ingest_batch");
        let symbol = segs("codekb_store::store::Store::ingest_batch");
        assert!(segment_subsequence_match(&arg, &symbol));
    }

    #[test]
    fn a_longer_argument_than_the_symbol_does_not_match() {
        let arg = segs("a::b::c::d");
        let symbol = segs("a::d");
        assert!(!segment_subsequence_match(&arg, &symbol));
    }

    #[test]
    fn single_segment_inputs_never_panic() {
        assert!(segment_subsequence_match(&["a"], &["a"]));
        assert!(!segment_subsequence_match(&["a"], &["b"]));
        assert!(!segment_subsequence_match(&[], &["a"]));
        assert!(!segment_subsequence_match(&["a"], &[]));
    }
}
