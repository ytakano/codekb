#pragma once

#include <cstdint>
#include <optional>
#include <ostream>
#include <string>
#include <string_view>
#include <vector>

#include "facts.hpp"
#include "grouping.hpp"

namespace codekb {

// The extractor wire protocol version this driver speaks. Must match
// `codekb_schema::protocol::PROTOCOL_VERSION` on the Rust side
// (crates/codekb-schema/src/protocol.rs).
//
// Bumped to 2 for the per-header-dedup plan's Stage 2: the new
// `facts_group` message (`FrameWriter::emit_facts_group`, mirroring
// `codekb_schema::protocol::ExtractorMessage::FactsGroup`).
constexpr uint32_t kProtocolVersion = 2;

// The semantic fact schema version this driver was built against. Must
// match `codekb_schema::SCHEMA_VERSION` on the Rust side
// (crates/codekb-schema/src/lib.rs).
constexpr uint32_t kSchemaVersion = 1;

// This driver's own version string, reported both on the session `Header`
// (`extractor_version`) and on every `Evidence` record this driver emits
// (`Evidence::extractor_version`) -- one constant so the two can never
// drift apart.
//
// BUMP THIS whenever the driver's EMISSION SEMANTICS change (new fact
// kinds, changed classification, new fields populated): `codekb update`'s
// incremental decide loop reuses a context's shards unless its inputs OR
// this version changed, so a semantics change without a bump silently
// leaves stale facts in every already-indexed repository. Found live:
// the function-pointer-binding emission (plan item 42 follow-up, FP-1)
// shipped without a bump and a kernel-tree update said "no changes
// detected", reusing pre-FP facts wholesale.
//
// 0.2.0: BindsFunctionPointer relations from initializers/assignments and
//        declared field targets on unresolved function-pointer call sites.
constexpr std::string_view kExtractorVersion = "0.2.0";

// The severity of one diagnostic (`codekb_schema::protocol::
// DiagnosticSeverity`).
enum class Severity { Error, Warning, Note };

// Writes the extractor wire protocol (plan/codekb.md Phase 3;
// `codekb_schema::protocol`) as length-prefixed MessagePack frames to an
// output stream.
//
// Every `emit_*` method writes exactly one complete frame (a 4-byte
// big-endian payload length followed by that many bytes of MessagePack,
// per `codekb_schema::protocol::{read_frame, write_frame}`) immediately
// and flushes the stream, so a reader on the other end of a pipe sees
// frames in the order they are emitted. There is no buffering of message
// *sequencing* here: callers are responsible for emitting exactly one
// `Header` first and exactly one `Done` last, per the protocol's
// message-ordering contract.
class FrameWriter {
public:
  explicit FrameWriter(std::ostream &out) : out_(out) {}

  // Emits the session's `Header` message. Must be the first frame
  // written.
  void emit_header(uint32_t build_context,
                    const std::vector<std::string> &capabilities);

  // Emits one `Diagnostic` message.
  void emit_diagnostic(Severity severity, const std::string &message,
                        const std::optional<std::string> &file,
                        const std::optional<uint32_t> &line);

  // Emits one `Facts` message carrying `batch`. Callers should not emit an
  // empty batch (`main.cpp` only calls this when `FactBuilder::empty()` is
  // false); nothing here prevents it, but the protocol has no requirement
  // either way (`codekb_schema::protocol::FactBatch`'s doc comment: "a
  // batch may be empty").
  void emit_facts(const FactBatch &batch);

  // Emits one `facts_group` message carrying `group` (per-header-dedup plan
  // Stage 2): the anchored, group-local-id counterpart of `emit_facts`,
  // mirroring `codekb_schema::protocol::ExtractorMessage::FactsGroup`.
  // `main.cpp` sends one of these per `FactGroup` `grouping.hpp`'s
  // `group_facts` returns, main group first, then the rest sorted ascending
  // by `anchor_path`.
  void emit_facts_group(const FactGroup &group);

  // Emits the session's terminal `Done` message. Must be the last frame
  // written.
  void emit_done(uint64_t batches_sent, uint64_t facts_sent, bool failed,
                 const std::optional<std::string> &failure_reason);

private:
  // Wraps `body` (an already-encoded MessagePack map, the message
  // payload) as the single-entry map `{tag: body}` that this protocol's
  // externally tagged `ExtractorMessage` enum uses for a variant carrying
  // data, and writes the result as one frame.
  void write_tagged_frame(std::string_view tag,
                           const std::vector<uint8_t> &body);

  void write_frame(const std::vector<uint8_t> &payload);

  std::ostream &out_;
};

} // namespace codekb
