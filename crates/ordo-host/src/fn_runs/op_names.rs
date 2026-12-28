//! The function-run ops' names. A leaf: the op families read these without
//! reaching the runs.

/// `std.deployment.functionRuns($function?, $tenant?, $limit?)`.
pub const RUNS: &str = "std.deployment.functionRuns";
/// `std.deployment.functionRun($seq)`: one run and its log.
pub const RUN: &str = "std.deployment.functionRun";
