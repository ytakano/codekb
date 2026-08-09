//! The three daemon-lifecycle tools added by Phase B'-2: `run_update`,
//! `update_job_status`, and `shutdown`. Unlike every other tool in this
//! crate, these do not answer from a [`codekb_query::QueryService`] at
//! all -- they drive [`crate::state::DaemonState`]'s update-job queue and
//! shutdown signal directly (see that module's docs).
//!
//! `run_update`/`update_job_status` answer [`McpError::JobsUnavailable`]
//! when called against a [`crate::state::DaemonState`] opened without an
//! [`crate::state::UpdateRunner`] (`crate::serve_stdio`'s stdio mode): there
//! is no daemon process, and hence no update-job worker thread, to run a
//! job on. `shutdown` still works in that mode (it only sets a signal
//! nothing is listening for in stdio mode, so it is a harmless no-op there).

use serde_json::{Value, json};

use crate::error::McpError;
use crate::params::{RunUpdateParams, UpdateJobStatusParams};
use crate::state::{DaemonState, JobId};

/// `run_update`: enqueues an update job and returns its id immediately.
pub(crate) fn tool_run_update(
    state: &DaemonState,
    params: &RunUpdateParams,
) -> Result<Value, McpError> {
    let job_id = state.submit_update_job(params.full)?;
    Ok(json!({ "job_id": job_id.0 }))
}

/// `update_job_status`: the job's current state, coarse progress markers,
/// and (once terminal) its rendered summary or error message.
pub(crate) fn tool_update_job_status(
    state: &DaemonState,
    params: &UpdateJobStatusParams,
) -> Result<Value, McpError> {
    let status = state.job_status(JobId(params.job_id))?;
    Ok(serde_json::to_value(status)?)
}

/// `shutdown`: requests a graceful daemon shutdown. See
/// [`crate::state::DaemonState::request_shutdown`]. Infallible (unlike
/// every other `tool_*` function in this crate), so it returns a plain
/// [`Value`] rather than a `Result` -- [`crate::server::CodekbServer::shutdown`]
/// wraps it directly instead of going through
/// [`crate::server::respond`].
pub(crate) fn tool_shutdown(state: &DaemonState) -> Value {
    state.request_shutdown();
    json!({ "shutdown_requested": true })
}
