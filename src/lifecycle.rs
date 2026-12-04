//! Result data and progress lines shared by lifecycle commands.

use std::io::Write;

use crate::progress::{ProgressError, Reporter};

#[derive(Clone, Copy)]
pub(crate) enum LifecycleKind {
    BackendStart,
    BackendStop,
    BackendRestart,
    CloudLocalStart,
    CloudLocalStop,
    CloudLocalRestart,
    ManagerStart,
    ManagerStop,
    ManagerRestart,
}

pub(crate) enum LifecycleOutput {
    None,
    Usage(LifecycleKind),
}

pub(crate) struct LifecycleOutcome {
    pub(crate) output: LifecycleOutput,
    exit_code: i32,
}

impl LifecycleOutcome {
    pub(crate) fn exit_code(&self) -> i32 {
        self.exit_code
    }
}

pub(crate) fn success() -> LifecycleOutcome {
    result_code(0)
}
pub(crate) fn result_code(exit_code: i32) -> LifecycleOutcome {
    LifecycleOutcome {
        output: LifecycleOutput::None,
        exit_code,
    }
}
pub(crate) fn usage(kind: LifecycleKind, exit_code: i32) -> LifecycleOutcome {
    LifecycleOutcome {
        output: LifecycleOutput::Usage(kind),
        exit_code,
    }
}

/// Writes the line every domain prints when a start is skipped because `service` already runs.
///
/// `pid` is the one [`crate::service::prepare_start`] found under the start lock, so the line
/// always matches the decision to skip.
pub(crate) fn write_already_running<W: Write>(
    out: &mut W,
    service: &str,
    pid: u32,
) -> Result<(), ProgressError> {
    Reporter::new(out).line(format_args!(
        "{service} is already running (PID {pid}); skipping."
    ))
}

#[cfg(test)]
mod tests {
    use super::write_already_running;

    #[test]
    fn the_already_running_line_names_the_service_and_pid() {
        let mut out = Vec::new();

        write_already_running(&mut out, "sse_engine", 4242).unwrap();

        assert_eq!(
            out,
            b"sse_engine is already running (PID 4242); skipping.\n"
        );
    }
}
