//! Fuzz target: read an arbitrary byte stream through the public
//! session-reading path (`ExtractorSession::next_event_with_payload`, which
//! itself is built on `read_frame_with_payload`) exactly the way a real
//! extractor's stdout is consumed.
//!
//! plan/codekb.md item 43's DEFECT-D investigation: an update process once
//! spun at 100% user CPU for hours against a truncated/corrupt frame from a
//! killed driver. `MAX_FRAME_LEN` already bounds allocation before the
//! payload buffer is read (`codekb-schema/src/protocol.rs`); everything
//! *after* that cap -- the MessagePack payload decode into
//! `ExtractorMessage`/`FactBatch`/`FactsGroup`, attacker-controlled
//! collection counts, string lengths, recursion/nesting, truncated buffers
//! -- was unfuzzed. This target's only contract is: never panic, never
//! hang, never OOM, for any input `data` treated as a raw byte stream (no
//! valid-frame precondition).
#![no_main]

use std::io::Cursor;

use codekb_schema::ExtractorSession;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut session = ExtractorSession::new(Cursor::new(data));
    loop {
        match session.next_event_with_payload() {
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
});
