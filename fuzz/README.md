# Fuzzing the extractor wire protocol

Excluded from the main workspace (see root `Cargo.toml`'s `workspace.exclude`); it never
affects `cargo build`/`test`/`clippy` at the repo root.

```
cargo fuzz run frame_stream -- -max_total_time=600 -timeout=5 -rss_limit_mb=4096
cargo fuzz run message_decode -- -max_total_time=600 -timeout=5 -rss_limit_mb=4096
```

Seed corpora live in `corpus/<target>/`; regenerate with `cd fuzz && cargo run -p gen-corpus`.
