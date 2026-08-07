#include "protocol.hpp"

#include <array>

#include "msgpack.hpp"

namespace codekb {

namespace {

std::string_view severity_name(Severity severity) {
  switch (severity) {
  case Severity::Error:
    return "error";
  case Severity::Warning:
    return "warning";
  case Severity::Note:
    return "note";
  }
  return "note";
}

} // namespace

void FrameWriter::write_frame(const std::vector<uint8_t> &payload) {
  const size_t len = payload.size();
  const std::array<uint8_t, 4> len_be{
      static_cast<uint8_t>((len >> 24) & 0xff),
      static_cast<uint8_t>((len >> 16) & 0xff),
      static_cast<uint8_t>((len >> 8) & 0xff),
      static_cast<uint8_t>(len & 0xff),
  };
  out_.write(reinterpret_cast<const char *>(len_be.data()),
             static_cast<std::streamsize>(len_be.size()));
  out_.write(reinterpret_cast<const char *>(payload.data()),
             static_cast<std::streamsize>(payload.size()));
  out_.flush();
}

void FrameWriter::write_tagged_frame(std::string_view tag,
                                      const std::vector<uint8_t> &body) {
  std::vector<uint8_t> payload;
  MsgpackWriter message(payload);
  message.write_map_header(1);
  message.write_str(tag);
  payload.insert(payload.end(), body.begin(), body.end());
  write_frame(payload);
}

void FrameWriter::emit_header(uint32_t build_context,
                               const std::vector<std::string> &capabilities) {
  std::vector<uint8_t> body;
  MsgpackWriter w(body);
  w.write_map_header(7);
  w.write_str("protocol_version");
  w.write_uint(kProtocolVersion);
  w.write_str("schema_version");
  w.write_uint(kSchemaVersion);
  w.write_str("extractor_name");
  w.write_str("codekb-clang-driver");
  w.write_str("extractor_version");
  w.write_str("0.1.0");
  w.write_str("language");
  w.write_str("cxx");
  w.write_str("build_context");
  w.write_uint(build_context);
  w.write_str("capabilities");
  w.write_array_header(capabilities.size());
  for (const std::string &capability : capabilities) {
    w.write_str(capability);
  }
  write_tagged_frame("header", body);
}

void FrameWriter::emit_diagnostic(Severity severity, const std::string &message,
                                   const std::optional<std::string> &file,
                                   const std::optional<uint32_t> &line) {
  std::vector<uint8_t> body;
  MsgpackWriter w(body);
  w.write_map_header(4);
  w.write_str("severity");
  w.write_str(severity_name(severity));
  w.write_str("message");
  w.write_str(message);
  w.write_str("file");
  if (file.has_value()) {
    w.write_str(*file);
  } else {
    w.write_nil();
  }
  w.write_str("line");
  if (line.has_value()) {
    w.write_uint(*line);
  } else {
    w.write_nil();
  }
  write_tagged_frame("diagnostic", body);
}

void FrameWriter::emit_empty_facts_batch() {
  std::vector<uint8_t> body;
  MsgpackWriter w(body);
  w.write_map_header(5);
  w.write_str("symbols");
  w.write_array_header(0);
  w.write_str("relations");
  w.write_array_header(0);
  w.write_str("call_sites");
  w.write_array_header(0);
  w.write_str("call_targets");
  w.write_array_header(0);
  w.write_str("evidence");
  w.write_array_header(0);
  write_tagged_frame("facts", body);
}

void FrameWriter::emit_done(uint64_t batches_sent, uint64_t facts_sent,
                             bool failed,
                             const std::optional<std::string> &failure_reason) {
  std::vector<uint8_t> body;
  MsgpackWriter w(body);
  w.write_map_header(4);
  w.write_str("batches_sent");
  w.write_uint(batches_sent);
  w.write_str("facts_sent");
  w.write_uint(facts_sent);
  w.write_str("failed");
  w.write_bool(failed);
  w.write_str("failure_reason");
  if (failure_reason.has_value()) {
    w.write_str(*failure_reason);
  } else {
    w.write_nil();
  }
  write_tagged_frame("done", body);
}

} // namespace codekb
