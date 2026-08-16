#pragma once

// Per-header-dedup plan Stage 2 (plan/codekb.md item 43's architectural-limit
// follow-up): partitions one translation unit's facts (as accumulated by a
// single `FactBuilder` session) into per-anchor-file groups with
// group-local, dense ids and in-group declaration stubs for any reference
// that crosses a group boundary.
//
// This is a POST-HOC pass over the already-built, flat `FactBatch`
// (`FactBuilder::take_batch()`'s result) rather than a change to
// `FactBuilder`/`extractor.cpp`'s own live accumulation: every fact
// `extractor.cpp` builds already carries enough information (a definition
// span, an evidence span, a call site's own span) to compute its anchor file
// after the fact, so partitioning can be a separate, independently testable
// step that leaves the existing (already extensively fixture-tested)
// traversal code untouched. See `grouping.cpp`'s module doc comment for the
// full algorithm and the design decisions it documents.

#include "facts.hpp"

#include <optional>
#include <string>
#include <vector>

namespace codekb {

// One anchor-file-partitioned share of a translation unit's facts, mirroring
// `codekb_schema::protocol::FactsGroup`.
struct FactGroup {
  // `std::nullopt` for the translation unit's own main-file group; the
  // group's own repository-relative (or, for a file outside the repository,
  // absolute) path otherwise.
  std::optional<std::string> anchor_path;
  FactBatch batch;
};

// Partitions `batch` into per-anchor-file groups. `main_file_id` is the
// file id `FactBuilder::main_file_id()` recorded for the session that built
// `batch` (see that method's doc comment); when `std::nullopt` (no
// production caller does this -- only a test bypassing the real frontend
// action), no file is treated as "the main file", so every in-repo file
// referenced becomes its own group and none is forced first.
//
// Returns groups in a fixed, deterministic order matching
// `codekb_schema::protocol::ExtractorMessage::FactsGroup`'s wire contract:
// the main group first (always present, even with an empty share, as long
// as `batch` carries any fact at all -- see `main.cpp`'s caller for the
// "nothing at all" short-circuit), then every other group sorted ascending
// by `anchor_path`.
std::vector<FactGroup> group_facts(FactBatch batch, std::optional<uint32_t> main_file_id);

} // namespace codekb
