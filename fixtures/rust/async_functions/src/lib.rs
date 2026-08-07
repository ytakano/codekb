//! Fixture: an async fn calling another async fn with `.await`. No executor
//! is needed for semantics, so this fixture does not depend on tokio.

use std::future::Future;

pub async fn fetch_value() -> i32 {
    42
}

pub async fn process() -> i32 {
    let v = fetch_value().await;
    v + 1
}

/// Returns the future directly, without awaiting it here.
pub fn make_future() -> impl Future<Output = i32> {
    fetch_value()
}
