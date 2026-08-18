//! Fuzz target: decode raw bytes directly as one `MessagePack`-encoded
//! `ExtractorMessage` payload -- the same call
//! (`rmp_serde::from_slice::<ExtractorMessage>`) that
//! `codekb_schema::protocol::read_frame_with_payload` makes on a payload
//! buffer once the length prefix has passed the `MAX_FRAME_LEN` check. This
//! target skips the framing layer entirely so the fuzzer's mutations land
//! squarely on the payload decode: attacker-controlled collection counts,
//! string lengths, and nesting/recursion in `FactBatch`/`FactsGroup`/
//! `SymbolFact`/etc.
//!
//! plan/codekb.md item 43's DEFECT-D investigation names this payload
//! decode as the leading unfuzzed-surface hypothesis for a pathological
//! (very long finite) decode loop. The target's only contract is: never
//! panic, never hang, never OOM.
//!
//! When decode succeeds and the message is a `FactsGroup`, additionally
//! round-trip it through `canonical_group_content_hash` -- the
//! canonicalize-then-re-encode used by the per-header-dedup block content
//! hash (`codekb-extract-cxx/src/driver.rs`) -- so the re-encode path is
//! fuzzed too, on the same decoded, attacker-influenced data.
#![no_main]

use codekb_extract_cxx::canonical_group_content_hash;
use codekb_schema::ExtractorMessage;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    if let Ok(msg) = rmp_serde::from_slice::<ExtractorMessage>(data)
        && let ExtractorMessage::FactsGroup(group) = &msg
    {
        let _ = canonical_group_content_hash(group);
    }
});
