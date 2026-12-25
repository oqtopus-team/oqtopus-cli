# Rust CLI error handling

> **Status:** stage 1 implemented: every failure is a typed error, and output
> is unchanged. Stage 2, the final report text described under
> [Rendering](#rendering) and [Message text](#message-text), is pending. The
> stages are planned in [Rust migration](rust_migration.md#typed-error-handling).

This document defines how the CLI represents, words, and reports errors. It
fills the error-handling item that
[Runtime architecture](runtime_architecture.md#deferred-work) defers: keep the
underlying cause of a failure, add context to it, and format every error in one
place, without breaking the exit and stream contract the Manager relies on.

## Motivation

During the port, a failure was a `String` formatted where it happened, or `()`
when the caller wrote the message. That kept the port simple, but:

- **Causes were lost.** An unusable `https_proxy` was reported as
  `failed to query GitHub tags API: <url>`, with no hint that the proxy was at
  fault. A failed branch download and an unsafe archive entry produced the same
  message. A `uv` that could not be executed was reported as `The process
  exited immediately.`
- **Code compared text.** Tests checked `message.contains("already in
  progress")`, and two modules had to emit the same `INVALID_UTF8` string.
- **Formatting was repeated** in every route, and shared code chose each
  domain's wording through flags such as `StopStyle` and `manager_style`.

## Constraints

- **Exit status 1, report on stderr.** Status 1 is the contract for every
  failure of a command whose arguments were accepted, and the Manager
  additionally reads 127 as "oqtopus is not installed". A failed command
  writes one report to stderr; stdout holds only progress already flushed.
- **Users read error text through the Manager.** The Manager does not parse it,
  but shows it: captured commands return the whole stderr as an error detail,
  and streamed commands merge stderr into the progress lines in its UI. The
  [troubleshooting page](../docs/usage/troubleshooting.md) also quotes
  messages. Changing existing text is therefore a coordinated change: check the
  Manager's code, tests, and docs for the message, update the quoted docs, and
  say so in the pull request.
- **One line per report.** Reports are interleaved with progress, so a report
  is one line. The only exceptions are the multi-line hints for `.metadata`,
  `environment_root`, and environment names.
- **Order is kept.** Progress is flushed before an error is reported, and the
  report flushes stderr.
- **Errors are data.** The words for one failure live with its type; the
  layout of a report lives in `text`. A future `--json` renderer must be able
  to use the same values without parsing text.
- **Clippy stays clean.** `clippy::result_large_err` rejects an `Err` larger
  than 128 bytes.

## Design

| Topic | Decision |
| --- | --- |
| Types | Error types per operation, defined in the module that fails, `Error + Send + Sync + 'static`, derived with `thiserror` 2; no `String` or `()` errors |
| Aggregate | `error::Error` at the command boundary: one transparent variant per module error type, plus `WriteResult` |
| Context | Fields of the variant, set with `map_err` at the call site; no blanket `From<io::Error>` |
| Causes | Always exposed through `source()`, as a `#[source] cause` field |
| Report | `text::write_error`: `Error: ` + message + each cause after `": "` + hint lines + newline + flush, with LF, CR, and ESC escaped |
| Exit status | 1 for every command failure |
| Not adopted | `anyhow`, `snafu`, `miette`, `color-eyre`, backtraces, error codes |

### Error types

Each module that can fail defines types for its own failures, named after the
operation (`FetchError`, `StartError`, `StopError`), with one variant per
distinct failure. A variant says what failed (`CreateInstallRoot`, `Spawn`),
not which library reported it (`Io`).

The `error` module aggregates them. Command entry points return `Error`, and
`cli` renders it. `transparent` forwards both the message and the cause, so
wrapping adds no text.

```rust
#[derive(Debug, thiserror::Error)]
pub(crate) enum Error {
    #[error(transparent)]
    Operation(#[from] OperationError),
    #[error(transparent)]
    Start(StartError), // no #[from]: a caller must choose to reword or pass through
    // ... one variant per module error type.
    #[error("failed to write {what}")]
    WriteResult { what: &'static str, #[source] cause: io::Error },
}
```

A shared module returns its own types, never `Error` or a domain type.

`ChildError`, in a small `process` module, describes a one-shot external
program that did not succeed: `NotFound { program }` (from `ensure_command`),
`Spawn { name, program, cause }`, or `Status { name, program, status }`.
`operations` and the domains use it for `uv sync`, `docker build`, and
`oqtopus-cloud-infra`. `program` is the executable actually run and `name` is
the caller's name for the run, because they differ when `oqtopus-cloud-infra`
runs through `uv run`: a start failure names the executable that could not run
(`failed to run uv`), an unsuccessful exit names what the user asked for
(`oqtopus-cloud-infra start failed with exit status: 1`).

### Shared mechanisms return data

A shared mechanism does not word anything for a domain. Where domains describe
the same event differently, on success or on failure, the mechanism returns
what happened and each domain words it.

Stopping returns an outcome, and each domain writes its own line, such as
`core: Stopped` for backend and `Stopped user (PID 123)` for cloud-local:

```rust
pub(crate) enum StopOutcome { NotRunning, Stopped { pid: u32 } }

pub(crate) fn stop_process(root: &Path, service: &'static str) -> Result<StopOutcome, StopError>;
```

A failure that any domain words differently, such as `StopError::Signal`,
`StopError::Timeout`, or `StartError::ExitedImmediately`, is wrapped by every
domain in its own variant, which keeps the shared error as its cause. Because
the report prints that cause after the domain's message, the shared variant's
message reads as a cause: a phrase without the service name or the verb, such
as `the process exited immediately` or `PID 123 did not exit within 5 seconds`.
Failures every domain words the same, such as failing to remove a PID file,
pass through unchanged into the aggregate. The aggregate has no `#[from]` for
`StartError` and `StopError`, so `?` cannot pass one through by accident: each
caller either wraps it or writes `Error::Start(error)`.

Starting is split in two, so that the domain builds its command while the start
lock is held, and sees a concrete `StartError` it can reword.

`prepare_start` takes the start lock, then returns `AlreadyRunning` with the PID
it found, or removes a stale PID file, checks that `uv` is on `PATH`, and
returns `Ready`. The domain builds its command only after that, so the order of
checks, and with it the first error reported, is fixed by the shared mechanism.
The domain writes the PID it was given, not one it reads again, so the line
always matches the decision made under the lock. The skip line reads the same
for every domain, so one helper in `lifecycle` writes it. The service name is the one
from the domain's inventory, so a target from argv is first resolved to it.

```rust
// service
pub(crate) enum StartPreparation {
    AlreadyRunning { pid: u32 },
    Ready(PendingStart), // holds the start lock
}

pub(crate) fn prepare_start(root: &Path, service: &'static str)
    -> Result<StartPreparation, StartError>;
impl PendingStart {
    /// Flushes `out` before the child can inherit the standard streams.
    pub(crate) fn spawn(self, command: ServiceCommand, mode: StartMode, out: &mut impl Write)
        -> Result<StartOutcome, StartError>;
}

// manager
let pending = match service::prepare_start(root, "manager").map_err(Error::Start)? {
    StartPreparation::AlreadyRunning { pid } => {
        // The shared line helper in `lifecycle` writes the skip line with `pid`; return success.
    }
    StartPreparation::Ready(pending) => pending,
};
let command = manager_command(&environment)?;
pending.spawn(command, mode, out).map_err(|error| match error {
    StartError::ExitedImmediately { .. } => ManagerError::ExitedImmediately { cause: error }.into(),
    error => Error::Start(error),
})?;
```

### Context and causes

Build the variant in `map_err` where the failing operation is known, and keep
the object (path, URL, service, version) in a field even if the message does
not print it. Fields keep raw values; escaping happens when the report is
written.

A variant built from a lower-level error stores it in a field named `cause`,
marked `#[source]`, so any caller can walk the chain through `source()`.

```rust
#[derive(Debug, thiserror::Error)]
pub(crate) enum OperationError {
    #[error("failed to download {component} {version} from {url}")]
    Download {
        component: &'static str,
        version: String,
        url: String,
        #[source]
        cause: FetchError,
    },
    // ...
}

let archive = fetch_url(&url).map_err(|cause| OperationError::Download {
    component: component.name,
    version: version.to_owned(),
    url: url.clone(),
    cause,
})?;
```

Do not implement `From<io::Error>` or `From<ureq::Error>` for a module error:
`?` through such a conversion forgets which operation failed. `#[from]` is used
only in the aggregate.

A lookup that can legitimately find nothing returns `Option` or an empty
collection; the caller decides whether that is an error.

### Message text

- **The message never repeats its cause.** The report appends causes.
- **New text** is a short lowercase phrase without a trailing period,
  following the std convention, and quotes user-supplied names
  (`unknown service 'core'`).
- **No secrets.** Name the variable or file (`https_proxy`, `config/.env`),
  never its value.
- **Hints are data, not part of the message.** The few errors that explain
  themselves on further lines return those lines from `Error::hint()`, an
  exhaustive `match` in the `error` module. A module error with a hint reaches
  the aggregate as its own variant, not as the cause of another error.
- **Existing text changes only as a coordinated change** (see
  [Constraints](#constraints)).

### Rendering

`text::write_error` is the only code that formats a report. `stop all` and
`restart all`, which report a failure and continue, call it too.

```rust
/// The message, every cause, and the hint lines of an error, without the `Error: ` prefix or
/// the trailing newline.
pub(crate) struct Report<'a>(pub(crate) &'a Error);

impl fmt::Display for Report<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", Escaped(self.0))?;
        let mut cause = self.0.source();
        while let Some(source) = cause {
            write!(f, ": {}", Escaped(source))?;
            cause = source.source();
        }
        for line in self.0.hint() {
            write!(f, "\n{}", Escaped(&line))?;
        }
        Ok(())
    }
}

/// Writes one `Error:` report and flushes.
pub(crate) fn write_error(out: &mut impl Write, error: &Error) -> io::Result<()> {
    writeln!(out, "Error: {}", Report(error))?;
    out.flush()
}
```

`Escaped` is a `Display` adapter that writes directly to the formatter
without building an intermediate `String`. `Report` has the shape of
`std::error::Report`, and `Report(&error).to_string()` gives the same text
without the prefix and newline.

The chain is the one-line form of `std::error::Report` and anyhow's `{:#}`.
Every cause is printed, even if its parent's text happens to contain it.

Every piece is escaped because any of them can contain text from outside the
program: a service name from argv, a version or URL, a path from `.metadata`,
or an archive entry name quoted by `tar`. Escaping happens only here, so no
variant escapes its own fields and nothing is escaped twice. In Stage 2,
`Escaped` uses the following literal output for three input characters:

| Input | Output | Reason |
| --- | --- | --- |
| LF (U+000A) | `\n` | Keep the message on one Manager progress line. |
| CR (U+000D) | `\r` | Keep the terminal cursor from returning to the start of the line. |
| ESC (U+001B) | `\u{1b}` | Keep embedded ESC sequences from changing the terminal display. |

All other characters pass through verbatim, including TAB, the remaining C0
controls, DEL, C1 controls, backslashes, and quotes. An input backslash followed
by `n` therefore displays exactly like an input LF. This ambiguity is
intentional because the Manager displays the report as text for the user.
`Report` writes its own LF before each hint line, and `write_error` writes
the final LF.

If writing the report itself fails, the error is dropped: there is nowhere left
to report it.

### Exit status

| Situation | stdout | stderr | Status |
| --- | --- | --- | --- |
| Success | result | nothing | 0 |
| A command fails | progress so far | one report | 1 |
| Some services fail in `stop all` / `restart all` | progress | one report per failure | 1 |
| Foreground service | progress | the child's output | the child's status |

No error carries its own status. Argument errors, including arguments that are
not UTF-8, and usage output are outside this table: their stream and status
are decided with `clap`.

### Size

Each cause held by value adds its whole size to the error that wraps it, and
context fields add up along the chain. When a variant would exceed the
128-byte limit, box the largest cause where it is wrapped, whether it is a
third-party error (`ureq::Error` was 64 bytes in ureq 3) or one of this crate's
own types. Use `&'static str` for fixed names, and fix the size rather than
`#[allow]` the lint.

### Panics and ignored errors

Code outside tests never calls `unwrap` or `expect` on a failure that can
happen at run time; `expect` is only for internal invariants. An error is
ignored on purpose only in these cases, each with a comment:

- **Absence by contract.** `running_pid`, `load_env_exports`,
  `migrate_metadata_keys`, `installed_versions`, `database_status` (an infra
  failure reads as `db: Stopped`), and `require_cloud_entry` (an unreadable
  `pyproject.toml` reads as "not provided").
- **Best-effort cleanup**, such as removing a PID file after a failure.
  Cleanup never replaces the original error.

### Dependency

`thiserror = "2"` is a direct dependency. It never appears in a signature, so
it could be replaced by hand-written impls without touching callers.

## Testing

- **Unit tests match variants**, such as
  `matches!(result, Err(StartError::Busy { owner: None, .. }))`, not message
  text, and check that a cause is reachable through `source()`. This is
  independent of what the report prints.
- **`write_error`** is tested for a single error, a chain, a transparent
  wrapper, a hint, and the flush. Stage 2 tests pin the three escape spellings
  and check that escaping applies to the message, each cause, and each hint
  line. They also cover literal `\n`, TAB, DEL, and a C1 character.
- **Hints survive.** Nothing stops an error with a hint from being wrapped as a
  cause, which would drop the hint, so every hint is pinned through a command
  that reports it.
- **Snapshots** pin rendered text; each snapshot change is reviewed and listed
  in the pull request.
- **Order and streams**, which snapshots cannot show, are pinned with the
  characterization helper `assert_written`. It runs a command twice: once with
  stdout and stderr on one pipe, to check the order of everything written, and
  once with separate pipes, to check which stream each piece went to. It checks
  finished output, not when it was flushed.

## Alternatives considered

- **Keep `String`, improve messages.** Code would still compare text, and a
  JSON renderer would have to parse it.
- **`anyhow`.** Least code, but messages become strings built in command logic
  again, with nothing stable for tests or `--json` to match.
- **One crate-wide enum.** Every module depends on it, and generic `Io`
  variants stop saying which operation failed.
- **Writing the shared failure in each domain's full wording and wrapping it
  anyway.** The report would repeat the subject, as in
  `failed to start manager: failed to start 'manager': ...`.
- **`snafu`, `miette`, `color-eyre`.** More macro surface, or rich multi-line
  output that conflicts with the plain text the Manager forwards.
- **Multi-line `Caused by:` reports.** Would change every existing message and
  split one failure across lines of the Manager's stream.
- **A generic `start_process` with a domain callback**
  (`E: From<StartError> + From<ProgressError>`). Keeps the shared module free of
  domain types too, but the domain never sees a concrete `StartError` to reword.
- **Escaping in each variant's `Display`.** Every `#[error]` that interpolates
  outside text would have to remember it, and only review could check that.

## References

- [`std::error::Error`](https://doc.rust-lang.org/std/error/trait.Error.html),
  [`std::error::Report`](https://doc.rust-lang.org/std/error/struct.Report.html)
- [Rust API Guidelines, C-GOOD-ERR](https://rust-lang.github.io/api-guidelines/interoperability.html#c-good-err)
- [thiserror](https://github.com/dtolnay/thiserror)
- Sabrina Jewson, [Modular Errors in Rust](https://sabrinajewson.org/blog/errors)
- Luca Palmieri, [Error Handling In Rust - A Deep Dive](https://www.lpalmieri.com/posts/error-handling-rust/)
- `oqtopus-manager`:
  [`util/cli.py`](https://github.com/oqtopus-team/oqtopus-manager/blob/main/src/oqtopus_manager/util/cli.py),
  [`services/environment.py`](https://github.com/oqtopus-team/oqtopus-manager/blob/main/src/oqtopus_manager/services/environment.py)
