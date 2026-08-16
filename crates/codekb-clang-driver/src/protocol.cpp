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

void write_span(MsgpackWriter &w, const SourceSpan &span) {
  w.write_map_header(5);
  w.write_str("file");
  w.write_uint(span.file);
  w.write_str("start_line");
  w.write_uint(span.start_line);
  w.write_str("start_col");
  w.write_uint(span.start_col);
  w.write_str("end_line");
  w.write_uint(span.end_line);
  w.write_str("end_col");
  w.write_uint(span.end_col);
}

void write_optional_span(MsgpackWriter &w, const std::optional<SourceSpan> &span) {
  if (!span.has_value()) {
    w.write_nil();
    return;
  }
  write_span(w, *span);
}

void write_stable_key(MsgpackWriter &w, const StableSymbolKey &key) {
  w.write_map_header(6);
  w.write_str("schema_version");
  w.write_uint(key.schema_version);
  // DELIBERATELY always "cxx", never per-instance -- unlike
  // `write_symbol_fact`'s own `language` field just below, which DOES vary
  // (`language_name(fact.language)`, `C` or `Cxx`). A stable key's
  // `language` names the C/C++ unification family, not the precise
  // language of the fact that produced it, so a C and a C++ translation
  // unit's facts about the same declaration (e.g. a shared header) get
  // byte-identical stable keys and unify into one cross-snapshot identity.
  // See `codekb_schema::enums::Language`'s doc comment and
  // `docs/semantic-model.md` section 4.3.
  w.write_str("language");
  w.write_str("cxx");
  w.write_str("package_or_crate");
  w.write_str(".");
  w.write_str("semantic_path");
  w.write_str(key.semantic_path);
  w.write_str("kind");
  w.write_str(symbol_kind_name(key.kind));
  w.write_str("signature_fingerprint");
  w.write_str(key.signature_fingerprint);
}

void write_symbol_fact(MsgpackWriter &w, const SymbolFact &fact) {
  w.write_map_header(10);
  w.write_str("id");
  w.write_uint(fact.id);
  w.write_str("stable_key");
  write_stable_key(w, fact.stable_key);
  w.write_str("language");
  w.write_str(language_name(fact.language));
  w.write_str("kind");
  w.write_str(symbol_kind_name(fact.kind));
  w.write_str("display_name");
  w.write_str(fact.display_name);
  w.write_str("qualified_name");
  w.write_str(fact.qualified_name);
  w.write_str("definition");
  write_optional_span(w, fact.definition);
  w.write_str("build_context");
  w.write_uint(fact.build_context);
  w.write_str("visibility");
  w.write_str(visibility_name(fact.visibility));
  w.write_str("evidence");
  w.write_uint(fact.evidence);
}

void write_relation_fact(MsgpackWriter &w, const RelationFact &fact) {
  w.write_map_header(5);
  w.write_str("subject");
  w.write_uint(fact.subject);
  w.write_str("kind");
  w.write_str(relation_kind_name(fact.kind));
  w.write_str("object");
  w.write_uint(fact.object);
  w.write_str("build_context");
  w.write_uint(fact.build_context);
  w.write_str("evidence");
  w.write_uint(fact.evidence);
}

void write_optional_uint(MsgpackWriter &w, const std::optional<uint32_t> &value) {
  if (value.has_value()) {
    w.write_uint(*value);
  } else {
    w.write_nil();
  }
}

// `Resolution` is an externally tagged enum on the wire (see this module's
// "Wire encoding for foreign emitters" doc comment): a bare string for
// `Exact`, or a single-entry map from the variant name to its payload for
// `CandidateSet`/`Unresolved`.
void write_resolution(MsgpackWriter &w, const Resolution &resolution) {
  switch (resolution.kind) {
  case ResolutionKind::Exact:
    w.write_str("exact");
    return;
  case ResolutionKind::CandidateSet:
    w.write_map_header(1);
    w.write_str("candidate_set");
    w.write_str(candidate_completeness_name(resolution.completeness));
    return;
  case ResolutionKind::Unresolved:
    w.write_map_header(1);
    w.write_str("unresolved");
    w.write_str(resolution_failure_name(resolution.failure));
    return;
  }
}

void write_call_site_fact(MsgpackWriter &w, const CallSiteFact &fact) {
  w.write_map_header(9);
  w.write_str("id");
  w.write_uint(fact.id);
  w.write_str("caller");
  w.write_uint(fact.caller);
  w.write_str("span");
  write_span(w, fact.span);
  w.write_str("dispatch");
  w.write_str(dispatch_kind_name(fact.dispatch));
  w.write_str("declared_target");
  write_optional_uint(w, fact.declared_target);
  w.write_str("receiver_type");
  write_optional_uint(w, fact.receiver_type);
  w.write_str("resolution");
  write_resolution(w, fact.resolution);
  w.write_str("build_context");
  w.write_uint(fact.build_context);
  w.write_str("evidence");
  w.write_uint(fact.evidence);
}

void write_call_target_fact(MsgpackWriter &w, const CallTargetFact &fact) {
  w.write_map_header(4);
  w.write_str("call_site");
  w.write_uint(fact.call_site);
  w.write_str("target");
  w.write_uint(fact.target);
  w.write_str("modality");
  w.write_str(edge_modality_name(fact.modality));
  w.write_str("evidence");
  w.write_uint(fact.evidence);
}

// `origin` is always `"clang"` and `semantic_authority` is always
// `"compiler_resolved"`: every fact this driver emits comes straight from
// the Clang AST.
void write_evidence(MsgpackWriter &w, const Evidence &evidence) {
  w.write_map_header(7);
  w.write_str("id");
  w.write_uint(evidence.id);
  w.write_str("source_span");
  write_optional_span(w, evidence.source_span);
  w.write_str("expansion_span");
  write_optional_span(w, evidence.expansion_span);
  w.write_str("origin");
  w.write_str("clang");
  w.write_str("extractor_version");
  w.write_str(evidence.extractor_version);
  w.write_str("build_context");
  w.write_uint(evidence.build_context);
  w.write_str("semantic_authority");
  w.write_str("compiler_resolved");
}

void write_file_fact(MsgpackWriter &w, const FileFact &file) {
  w.write_map_header(2);
  w.write_str("id");
  w.write_uint(file.id);
  w.write_str("relative_path");
  w.write_str(file.relative_path);
}

void write_type_fact(MsgpackWriter &w, const TypeFact &type) {
  w.write_map_header(3);
  w.write_str("id");
  w.write_uint(type.id);
  w.write_str("name");
  w.write_str(type.name);
  w.write_str("symbol");
  write_optional_uint(w, type.symbol);
}

// Writes `batch`'s wire shape (the 7-key map both `emit_facts`'s `facts`
// frame and `emit_facts_group`'s `batch` sub-map use), matching
// `codekb_schema::protocol::FactBatch`'s field order.
void write_fact_batch(MsgpackWriter &w, const FactBatch &batch) {
  w.write_map_header(7);
  w.write_str("files");
  w.write_array_header(batch.files.size());
  for (const FileFact &file : batch.files) {
    write_file_fact(w, file);
  }
  w.write_str("types");
  w.write_array_header(batch.types.size());
  for (const TypeFact &type : batch.types) {
    write_type_fact(w, type);
  }
  w.write_str("symbols");
  w.write_array_header(batch.symbols.size());
  for (const SymbolFact &symbol : batch.symbols) {
    write_symbol_fact(w, symbol);
  }
  w.write_str("relations");
  w.write_array_header(batch.relations.size());
  for (const RelationFact &relation : batch.relations) {
    write_relation_fact(w, relation);
  }
  w.write_str("call_sites");
  w.write_array_header(batch.call_sites.size());
  for (const CallSiteFact &call_site : batch.call_sites) {
    write_call_site_fact(w, call_site);
  }
  w.write_str("call_targets");
  w.write_array_header(batch.call_targets.size());
  for (const CallTargetFact &call_target : batch.call_targets) {
    write_call_target_fact(w, call_target);
  }
  w.write_str("evidence");
  w.write_array_header(batch.evidence.size());
  for (const Evidence &evidence : batch.evidence) {
    write_evidence(w, evidence);
  }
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
  w.write_map_header(8);
  w.write_str("protocol_version");
  w.write_uint(kProtocolVersion);
  w.write_str("schema_version");
  w.write_uint(kSchemaVersion);
  w.write_str("extractor_name");
  w.write_str("codekb-clang-driver");
  w.write_str("extractor_version");
  w.write_str(kExtractorVersion);
  // The extractor-family identity (this is the Clang C/C++ driver, as
  // opposed to codekb-ra-worker), not a per-translation-unit classification
  // -- and it could not be the latter anyway: the header is emitted here,
  // in `main.cpp::run`, before the compiler has parsed anything, so
  // whether THIS translation unit is C or C++ is not yet knowable from
  // `LangOptions`. Each translation unit's own `SymbolFact::language` (see
  // `protocol.cpp`'s `write_symbol_fact`) carries that precise,
  // per-instance answer once parsing has actually happened.
  w.write_str("language");
  w.write_str("cxx");
  w.write_str("build_context");
  w.write_uint(build_context);
  w.write_str("capabilities");
  w.write_array_header(capabilities.size());
  for (const std::string &capability : capabilities) {
    w.write_str(capability);
  }
  // C++ has no cfg concept, so this is always empty -- encoded explicitly
  // (rather than relying on the Rust side's `#[serde(default)]`) so there is
  // one canonical encoder shape for every field of this message.
  w.write_str("active_cfgs");
  w.write_array_header(0);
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

void FrameWriter::emit_facts(const FactBatch &batch) {
  std::vector<uint8_t> body;
  MsgpackWriter w(body);
  write_fact_batch(w, batch);
  write_tagged_frame("facts", body);
}

void FrameWriter::emit_facts_group(const FactGroup &group) {
  std::vector<uint8_t> body;
  MsgpackWriter w(body);
  w.write_map_header(2);
  w.write_str("anchor_path");
  if (group.anchor_path.has_value()) {
    w.write_str(*group.anchor_path);
  } else {
    w.write_nil();
  }
  w.write_str("batch");
  write_fact_batch(w, group.batch);
  write_tagged_frame("facts_group", body);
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
