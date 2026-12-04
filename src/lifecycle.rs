//! Result data shared by lifecycle commands.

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
