#pragma once

#include <cstdint>
#include <optional>
#include <ostream>
#include <string>
#include <string_view>
#include <vector>

namespace codekb {

// The extractor wire protocol version this driver speaks. Must match
// `codekb_schema::protocol::PROTOCOL_VERSION` on the Rust side
// (crates/codekb-schema/src/protocol.rs).
constexpr uint32_t kProtocolVersion = 1;

// The semantic fact schema version this driver was built against. Must
// match `codekb_schema::SCHEMA_VERSION` on the Rust side
// (crates/codekb-schema/src/lib.rs).
constexpr uint32_t kSchemaVersion = 1;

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

  // Emits one `Facts` message carrying an empty `FactBatch` (every list
  // empty). Fact extraction itself is not implemented yet (plan/codekb.md
  // Phase 3's later bullets: resolving calls, emitting types, and so on);
  // this method exists so the wire slot for real fact batches is already
  // in place, compiled and ready for a following change to call. Unused
  // by `main.cpp` today.
  void emit_empty_facts_batch();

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
