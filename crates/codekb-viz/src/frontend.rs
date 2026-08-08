//! The embedded frontend page (`plan/codekb.md` Phase 14: "Embedded
//! frontend: ONE static HTML file... vanilla JS + inline SVG, no external
//! assets or CDNs").
//!
//! `include_str!` bakes `static/index.html` into the binary at compile
//! time, so `codekb serve --viz` needs nothing on disk beyond the
//! repository's snapshot database: no separate asset directory to ship or
//! go stale relative to the binary.

/// The frontend page served at `GET /`.
pub(crate) const INDEX_HTML: &str = include_str!("../static/index.html");
