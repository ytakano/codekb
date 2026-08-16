// Per-header-dedup plan Stage 2 (plan/codekb.md item 43's architectural-limit
// follow-up): see `grouping.hpp`'s module doc comment for why this is a
// post-hoc pass over the flat `FactBatch` rather than a change to
// `FactBuilder`'s live accumulation.
//
// # Algorithm
//
// 1. **File classification** (`Grouper::anchor_group_for_file`, memoized):
//    every file in `batch.files` is, on first use as some fact's anchor,
//    classified as the main file (group 0, `FactGroup::anchor_path =
//    std::nullopt`), an unresolvable pseudo path (`"<unknown>"`, also group
//    0 -- "the MAIN group ... plus the unresolvable leftovers", per the
//    plan), an in-repo file other than the main one (its own group, keyed by
//    its `relative_path`, created lazily on first reference so a file that
//    happens to sit in the file table but never anchors anything never gets
//    a spurious empty group), or an EXTERNAL file (`FileFact::relative_path`
//    is absolute -- `FactBuilder::intern_file`'s own convention for a file
//    outside `--repo-root`, or outside the compile directory when no root
//    was given). An external file never gets a group of its own: like
//    today's single-TU external-stub mechanism (`ensure_symbol`'s external
//    branch), a declaration whose only location is external is never a
//    "home" for anything -- every group that references it gets its own
//    on-demand stub instead (see step 3).
//
// 2. **Symbol homes** (`Grouper::place_symbol_home`, one pass over
//    `batch.symbols` in original, deterministic order): a symbol's anchor
//    file is its `definition`'s file when it has one, else its own
//    `evidence`'s `source_span` file, else unresolvable (-> MAIN). An
//    in-repo anchor makes that file's group this symbol's HOME: a real,
//    full copy of the `SymbolFact` (id remapped, `definition`'s file and
//    `evidence` remapped into that group) is pushed there immediately, in
//    the same relative order as the input -- preserving "the same
//    visitation order as today" *within* each group, since each group's
//    sequence is exactly the subsequence of the global order restricted to
//    that group. An external anchor gets no home row at all: `homes_[s]`
//    just records that fact for step 3 below.
//
// 3. **Cross-group / external references** (`Grouper::get_symbol_in_group`,
//    the ONE code path every reference site funnels through, reused/extended
//    from the existing external-stub concept per the task): whenever a
//    relation's subject/object, a call site's caller/declared_target, or a
//    call target's target is requested from a group other than the
//    symbol's home (or the symbol has no home at all, i.e. external), that
//    group gets its own declaration-only stub -- same `stable_key`
//    (unifies with the home group's full symbol, or with another TU's own
//    full symbol/stub, at normalization time), `definition = std::nullopt`,
//    no relations of its own (a stub is never itself a Contains/Overrides/
//    etc. subject -- nothing calls `get_symbol_in_group` for that purpose),
//    same `visibility`/`language`/`display_name`/`qualified_name` as the
//    original. A stub's `evidence` is simply the SAME (already
//    group-local) evidence id as the fact that triggered it -- "the stub's
//    evidence span = the reference site" -- rather than a fresh copy of the
//    original symbol's own (out-of-group) evidence, which would violate the
//    endpoint rule that evidence stays intra-group. Memoized per (group,
//    global symbol id) so repeated references from the same group share one
//    stub.
//
// 4. **Call sites / call targets / relations** (`Grouper::run`'s three
//    remaining passes, each in original order for the same determinism
//    reason as step 2): a call site's own group is its own `span`'s file
//    (always resolvable -- `emit_call_site` never pushes one with an
//    invalid span); a call target's group is its call site's group (looked
//    up, not recomputed); a relation's group is its own `evidence`'s
//    `source_span` file, falling back to MAIN when unresolvable. Every
//    foreign key (caller, declared_target, receiver_type, target, subject,
//    object) is resolved into the fact's own group via
//    `get_symbol_in_group`/`get_type_in_group`, and every span's file via
//    `get_file_local` -- so a group's `fact_files`/`fact_types` slice ends
//    up containing only what that group's own facts actually reference,
//    per the design's endpoint rule (relations/call_sites/call_targets stay
//    strictly intra-shard).
//
// # Why `TypeFact`s are resolved per requesting group, not "the group of
//   the symbol they reference"
//
// The task's plain-language rule for `TypeFact`s ("the group of the symbol
// they reference, else main") cannot be the literal placement rule: a
// `CallSiteFact::receiver_type` is a foreign key from that call site, and
// the endpoint rule requires every call site's own references to stay
// strictly intra-shard. If the receiver's declaring symbol's home group
// differs from the call site's own group (an ordinary case -- a method
// called through a receiver whose static type is declared in a different
// header than the call site), a cross-group `TypeId` would violate that
// rule. This implementation instead resolves (creates, if not already
// present) a `TypeFact` copy in the REQUESTING group (the call site's own),
// with its own `symbol` field resolved via the same `get_symbol_in_group`
// used everywhere else -- which, when the type's declaring symbol's home
// IS the requesting group, reduces to exactly the plain reading of the
// task's rule (the type ends up sharing that group), and otherwise
// produces a group-local `TypeFact` pointing at a stub, preserving the
// endpoint rule uniformly. `TypeFact` carries no `evidence` field of its
// own (unlike every other fact family here), so the "reference site"
// evidence id threaded through `get_symbol_in_group` for a type's own
// `symbol` field is the requesting call site's already-resolved, group-local
// evidence id.

#include "grouping.hpp"

#include <llvm/Support/Path.h>

#include <algorithm>
#include <unordered_map>

namespace codekb {

namespace {

// The pseudo file name `FactBuilder::intern_file` records for a scratch or
// built-in buffer (no backing `FileEntryRef`); see that method's own doc
// comment. Never a real repository or external path, so it is treated
// exactly like "no resolvable file at all" -- the MAIN group.
constexpr std::string_view kUnknownFile = "<unknown>";

class Grouper {
public:
  Grouper(FactBatch batch, std::optional<uint32_t> main_file_id)
      : batch_(std::move(batch)), main_file_id_(main_file_id) {
    groups_.resize(1); // groups_[0] is always the MAIN group.
  }

  std::vector<FactGroup> run() {
    homes_.resize(batch_.symbols.size());
    for (size_t s = 0; s < batch_.symbols.size(); ++s) {
      place_symbol_home(static_cast<uint32_t>(s));
    }

    std::vector<size_t> call_site_group(batch_.call_sites.size(), 0);
    std::vector<uint32_t> call_site_local(batch_.call_sites.size(), 0);
    for (size_t i = 0; i < batch_.call_sites.size(); ++i) {
      const CallSiteFact &site = batch_.call_sites.at(i);
      const size_t group = resolve_anchor_or_main(site.span.file);
      call_site_group.at(i) = group;
      const uint64_t local_evidence = get_evidence_local(group, site.evidence);
      const uint32_t local_caller = get_symbol_in_group(group, site.caller, local_evidence);
      std::optional<uint32_t> local_declared;
      if (site.declared_target.has_value()) {
        local_declared = get_symbol_in_group(group, *site.declared_target, local_evidence);
      }
      std::optional<uint32_t> local_receiver;
      if (site.receiver_type.has_value()) {
        local_receiver = get_type_in_group(group, *site.receiver_type, local_evidence);
      }
      SourceSpan local_span = site.span;
      local_span.file = get_file_local(group, site.span.file);

      GroupBuilder &g = groups_[group];
      const uint32_t local_id = static_cast<uint32_t>(g.batch.call_sites.size());
      g.batch.call_sites.push_back(CallSiteFact{local_id, local_caller, local_span, site.dispatch,
                                                 local_declared, local_receiver, site.resolution,
                                                 site.build_context, local_evidence});
      call_site_local.at(i) = local_id;
    }

    for (const CallTargetFact &target : batch_.call_targets) {
      const size_t site_index = target.call_site;
      if (site_index >= call_site_group.size()) {
        continue; // defensive: a call target with no known call site.
      }
      const size_t group = call_site_group.at(site_index);
      const uint32_t local_site = call_site_local.at(site_index);
      const uint64_t local_evidence = get_evidence_local(group, target.evidence);
      const uint32_t local_target = get_symbol_in_group(group, target.target, local_evidence);
      groups_[group].batch.call_targets.push_back(
          CallTargetFact{local_site, local_target, target.modality, local_evidence});
    }

    for (const RelationFact &relation : batch_.relations) {
      const size_t group = resolve_evidence_anchor(relation.evidence);
      const uint64_t local_evidence = get_evidence_local(group, relation.evidence);
      const uint32_t local_subject = get_symbol_in_group(group, relation.subject, local_evidence);
      const uint32_t local_object = get_symbol_in_group(group, relation.object, local_evidence);
      groups_[group].batch.relations.push_back(
          RelationFact{local_subject, relation.kind, local_object, relation.build_context,
                       local_evidence});
    }

    return finish();
  }

private:
  struct GroupBuilder {
    std::optional<std::string> anchor_path;
    FactBatch batch;
    std::unordered_map<uint32_t, uint32_t> file_local;
    std::unordered_map<uint32_t, uint32_t> symbol_stub_local;
    std::unordered_map<uint32_t, uint32_t> type_local;
    std::unordered_map<uint64_t, uint64_t> evidence_local;
  };

  struct SymbolHome {
    bool has_home = false;
    bool is_external = false;
    size_t group = 0;
    uint32_t local_id = 0;
  };

  static constexpr size_t kNoHome = static_cast<size_t>(-1);

  // Classifies `file_id`'s group, memoized: MAIN (0) for the main file or an
  // unresolvable pseudo path, `kNoHome` for an external file, or a lazily
  // created block group for any other in-repo file. See this file's module
  // doc comment, step 1.
  size_t anchor_group_for_file(uint32_t file_id) {
    if (const auto it = file_group_cache_.find(file_id); it != file_group_cache_.end()) {
      return it->second;
    }
    size_t result = 0;
    if (main_file_id_.has_value() && file_id == *main_file_id_) {
      result = 0;
    } else if (file_id >= batch_.files.size()) {
      result = 0; // defensive: an out-of-range file id is treated as unresolvable.
    } else {
      const std::string &path = batch_.files.at(file_id).relative_path;
      if (path == kUnknownFile) {
        result = 0;
      } else if (llvm::sys::path::is_absolute(path)) {
        result = kNoHome;
      } else if (const auto block_it = block_group_index_.find(path);
                 block_it != block_group_index_.end()) {
        result = block_it->second;
      } else {
        result = groups_.size();
        groups_.emplace_back();
        groups_.back().anchor_path = path;
        block_group_index_.emplace(path, result);
      }
    }
    file_group_cache_.emplace(file_id, result);
    return result;
  }

  // As `anchor_group_for_file`, but never returns `kNoHome`: an external (or
  // out-of-range) anchor falls back to MAIN. Used by call sites and
  // relations, whose own anchor is always supposed to be in-repo (a call
  // site's caller is always in-repo by construction; see `grouping.hpp`),
  // so this is a defensive fallback rather than an expected path.
  size_t resolve_anchor_or_main(uint32_t file_id) {
    const size_t group = anchor_group_for_file(file_id);
    return group == kNoHome ? 0 : group;
  }

  // A relation's anchor: its own evidence's source span file, or MAIN if
  // the evidence id is out of range or carries no source span at all.
  size_t resolve_evidence_anchor(uint64_t evidence_id) {
    if (evidence_id >= batch_.evidence.size()) {
      return 0;
    }
    const Evidence &evidence = batch_.evidence.at(static_cast<size_t>(evidence_id));
    if (!evidence.source_span.has_value()) {
      return 0;
    }
    return resolve_anchor_or_main(evidence.source_span->file);
  }

  // Step 2 of the module doc comment: places `s`'s home (a full row) or
  // records it as external (no home at all).
  void place_symbol_home(uint32_t s) {
    const SymbolFact &symbol = batch_.symbols.at(s);
    std::optional<uint32_t> anchor_file;
    if (symbol.definition.has_value()) {
      anchor_file = symbol.definition->file;
    } else if (symbol.evidence < batch_.evidence.size()) {
      const Evidence &evidence = batch_.evidence.at(symbol.evidence);
      if (evidence.source_span.has_value()) {
        anchor_file = evidence.source_span->file;
      }
    }
    if (!anchor_file.has_value()) {
      place_symbol_in(s, 0); // unresolvable: the MAIN group.
      return;
    }
    const size_t group = anchor_group_for_file(*anchor_file);
    if (group == kNoHome) {
      SymbolHome home;
      home.is_external = true;
      homes_.at(s) = home;
      return;
    }
    place_symbol_in(s, group);
  }

  void place_symbol_in(uint32_t s, size_t group) {
    const SymbolFact &symbol = batch_.symbols.at(s);
    GroupBuilder &g = groups_[group];
    const uint32_t local = static_cast<uint32_t>(g.batch.symbols.size());
    SymbolFact copy = symbol;
    copy.id = local;
    if (copy.definition.has_value()) {
      copy.definition->file = get_file_local(group, copy.definition->file);
    }
    copy.evidence = get_evidence_local(group, copy.evidence);
    g.batch.symbols.push_back(std::move(copy));

    SymbolHome home;
    home.has_home = true;
    home.group = group;
    home.local_id = local;
    homes_.at(s) = home;
  }

  // Step 3: the one code path every cross-group (or external) symbol
  // reference funnels through.
  uint32_t get_symbol_in_group(size_t requesting_group, uint32_t global_symbol_id,
                                uint64_t reference_evidence_local) {
    const SymbolHome &home = homes_.at(global_symbol_id);
    if (home.has_home && home.group == requesting_group) {
      return home.local_id;
    }
    GroupBuilder &g = groups_[requesting_group];
    if (const auto it = g.symbol_stub_local.find(global_symbol_id);
        it != g.symbol_stub_local.end()) {
      return it->second;
    }
    const SymbolFact &src = batch_.symbols.at(global_symbol_id);
    const uint32_t local = static_cast<uint32_t>(g.batch.symbols.size());
    SymbolFact stub = src;
    stub.id = local;
    stub.definition = std::nullopt;
    stub.evidence = reference_evidence_local;
    g.batch.symbols.push_back(std::move(stub));
    g.symbol_stub_local.emplace(global_symbol_id, local);
    return local;
  }

  uint32_t get_type_in_group(size_t requesting_group, uint32_t global_type_id,
                              uint64_t reference_evidence_local) {
    GroupBuilder &g = groups_[requesting_group];
    if (const auto it = g.type_local.find(global_type_id); it != g.type_local.end()) {
      return it->second;
    }
    const TypeFact &src = batch_.types.at(global_type_id);
    const uint32_t local = static_cast<uint32_t>(g.batch.types.size());
    TypeFact copy;
    copy.id = local;
    copy.name = src.name;
    if (src.symbol.has_value()) {
      copy.symbol = get_symbol_in_group(requesting_group, *src.symbol, reference_evidence_local);
    }
    g.batch.types.push_back(std::move(copy));
    g.type_local.emplace(global_type_id, local);
    return local;
  }

  uint32_t get_file_local(size_t group, uint32_t global_file_id) {
    GroupBuilder &g = groups_[group];
    if (const auto it = g.file_local.find(global_file_id); it != g.file_local.end()) {
      return it->second;
    }
    const uint32_t local = static_cast<uint32_t>(g.batch.files.size());
    g.batch.files.push_back(FileFact{local, batch_.files.at(global_file_id).relative_path});
    g.file_local.emplace(global_file_id, local);
    return local;
  }

  uint64_t get_evidence_local(size_t group, uint64_t global_evidence_id) {
    GroupBuilder &g = groups_[group];
    if (const auto it = g.evidence_local.find(global_evidence_id); it != g.evidence_local.end()) {
      return it->second;
    }
    const Evidence &src = batch_.evidence.at(static_cast<size_t>(global_evidence_id));
    const uint64_t local = g.batch.evidence.size();
    Evidence copy = src;
    copy.id = local;
    if (copy.source_span.has_value()) {
      copy.source_span->file = get_file_local(group, copy.source_span->file);
    }
    if (copy.expansion_span.has_value()) {
      copy.expansion_span->file = get_file_local(group, copy.expansion_span->file);
    }
    g.batch.evidence.push_back(std::move(copy));
    g.evidence_local.emplace(global_evidence_id, local);
    return local;
  }

  // Assembles the final, ordered result: the MAIN group first (whatever its
  // own content ended up being -- `main.cpp`'s caller decides whether an
  // entirely content-free result is worth sending at all), then every block
  // group sorted ascending by `anchor_path`.
  std::vector<FactGroup> finish() {
    std::vector<FactGroup> result;
    result.reserve(groups_.size());

    FactGroup main_group;
    main_group.anchor_path = std::nullopt;
    main_group.batch = std::move(groups_[0].batch);
    result.push_back(std::move(main_group));

    std::vector<size_t> order;
    order.reserve(groups_.size() > 0 ? groups_.size() - 1 : 0);
    for (size_t i = 1; i < groups_.size(); ++i) {
      order.push_back(i);
    }
    std::sort(order.begin(), order.end(), [this](size_t a, size_t b) {
      return groups_.at(a).anchor_path.value_or(std::string()) <
             groups_.at(b).anchor_path.value_or(std::string());
    });
    for (const size_t index : order) {
      FactGroup group;
      group.anchor_path = groups_.at(index).anchor_path;
      group.batch = std::move(groups_.at(index).batch);
      result.push_back(std::move(group));
    }
    return result;
  }

  FactBatch batch_;
  std::optional<uint32_t> main_file_id_;
  std::vector<GroupBuilder> groups_;
  std::unordered_map<std::string, size_t> block_group_index_;
  std::unordered_map<uint32_t, size_t> file_group_cache_;
  std::vector<SymbolHome> homes_;
};

} // namespace

std::vector<FactGroup> group_facts(FactBatch batch, std::optional<uint32_t> main_file_id) {
  Grouper grouper(std::move(batch), main_file_id);
  return grouper.run();
}

} // namespace codekb
