#pragma once

#include <cstddef>
#include <cstdint>
#include <string_view>
#include <vector>

namespace codekb {

// A minimal hand-rolled MessagePack encoder.
//
// codekb-clang-driver has no MessagePack library available in its build
// environment (Ubuntu's libclang-18-dev/llvm-18-dev packages do not ship
// one), so this is a deliberate zero-dependency choice: encoding only, no
// decoding, and only the subset of the format this driver's wire protocol
// actually needs (maps, arrays, strings, unsigned integers, booleans, and
// nil).
//
// Wire contract
// --------------
// This must match `codekb_schema::protocol`'s "Wire encoding for foreign
// emitters" module doc section on the Rust side (crates/codekb-schema/
// src/protocol.rs) exactly. That Rust doc is authoritative if the two ever
// disagree, because it is verified against the actual `rmp_serde` decoder
// `codekb-extract-cxx` uses (see crates/codekb-extract-cxx/tests/
// wire_conformance.rs, which hand-assembles bytes in this same shape
// without going through this encoder and checks they decode). As of this
// writing, the contract is:
//
//   * Structs are MessagePack maps keyed by the Rust field name as a
//     string, via `write_map_header` + one `write_str` per key, in
//     declaration order (order does not matter to the decoder, but
//     matching it keeps the two sides easy to compare by eye).
//   * Externally tagged enum unit variants (no payload) are a bare
//     MessagePack string of the snake_case variant name, e.g. `"cxx"`.
//   * Enum variants carrying a payload are a single-entry map from the
//     snake_case variant name to the payload, e.g. `{"header": {...}}`.
//   * `Option<T>` is `write_nil()` for "none", or the encoded `T` directly
//     for "some" -- never wrapped in a variant tag.
//   * `Vec<T>` is a MessagePack array of encoded `T`, via
//     `write_array_header` + one write per element.
//   * Transparent newtype IDs (`SymbolId`, `BuildContextId`, ...) encode
//     as their inner integer directly via `write_uint`, never as a
//     single-field map or a one-element array.
//   * Integers use `write_uint`, which selects the narrowest MessagePack
//     unsigned-integer format that fits the value; `rmp_serde` accepts any
//     width for a given integer field, so the narrowest encoding is
//     always safe to use.
//
// Format byte selection
// ----------------------
// Each `write_*` method picks the narrowest MessagePack format that fits
// the value (fixmap/map16/map32, fixstr/str8/str16/str32, positive
// fixint/uint8/uint16/uint32/uint64, fixarray/array16/array32), matching
// what a reference MessagePack implementation would produce.
class MsgpackWriter {
public:
  explicit MsgpackWriter(std::vector<uint8_t> &buf) : buf_(buf) {}

  void write_map_header(size_t len) {
    if (len <= 0x0f) {
      buf_.push_back(static_cast<uint8_t>(0x80 | len));
    } else if (len <= 0xffff) {
      buf_.push_back(0xde);
      write_be16(static_cast<uint16_t>(len));
    } else {
      buf_.push_back(0xdf);
      write_be32(static_cast<uint32_t>(len));
    }
  }

  void write_array_header(size_t len) {
    if (len <= 0x0f) {
      buf_.push_back(static_cast<uint8_t>(0x90 | len));
    } else if (len <= 0xffff) {
      buf_.push_back(0xdc);
      write_be16(static_cast<uint16_t>(len));
    } else {
      buf_.push_back(0xdd);
      write_be32(static_cast<uint32_t>(len));
    }
  }

  void write_str(std::string_view s) {
    const size_t len = s.size();
    if (len <= 0x1f) {
      buf_.push_back(static_cast<uint8_t>(0xa0 | len));
    } else if (len <= 0xff) {
      buf_.push_back(0xd9);
      buf_.push_back(static_cast<uint8_t>(len));
    } else if (len <= 0xffff) {
      buf_.push_back(0xda);
      write_be16(static_cast<uint16_t>(len));
    } else {
      buf_.push_back(0xdb);
      write_be32(static_cast<uint32_t>(len));
    }
    buf_.insert(buf_.end(), s.begin(), s.end());
  }

  void write_uint(uint64_t v) {
    if (v <= 0x7f) {
      buf_.push_back(static_cast<uint8_t>(v));
    } else if (v <= 0xff) {
      buf_.push_back(0xcc);
      buf_.push_back(static_cast<uint8_t>(v));
    } else if (v <= 0xffff) {
      buf_.push_back(0xcd);
      write_be16(static_cast<uint16_t>(v));
    } else if (v <= 0xffffffffULL) {
      buf_.push_back(0xce);
      write_be32(static_cast<uint32_t>(v));
    } else {
      buf_.push_back(0xcf);
      write_be64(v);
    }
  }

  void write_bool(bool v) { buf_.push_back(v ? 0xc3 : 0xc2); }

  void write_nil() { buf_.push_back(0xc0); }

private:
  void write_be16(uint16_t v) {
    buf_.push_back(static_cast<uint8_t>(v >> 8));
    buf_.push_back(static_cast<uint8_t>(v & 0xff));
  }

  void write_be32(uint32_t v) {
    buf_.push_back(static_cast<uint8_t>(v >> 24));
    buf_.push_back(static_cast<uint8_t>((v >> 16) & 0xff));
    buf_.push_back(static_cast<uint8_t>((v >> 8) & 0xff));
    buf_.push_back(static_cast<uint8_t>(v & 0xff));
  }

  void write_be64(uint64_t v) {
    for (int shift = 56; shift >= 0; shift -= 8) {
      buf_.push_back(
          static_cast<uint8_t>((v >> static_cast<unsigned>(shift)) & 0xff));
    }
  }

  std::vector<uint8_t> &buf_;
};

} // namespace codekb
