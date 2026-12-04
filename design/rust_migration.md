# Rust CLI Migration Design

## Purpose

The OQTOPUS CLI was ported from Bash to Rust. The port is complete: every
route is native, and the Bash CLI (`bin/oqtopus`) and its fallback are gone.

This document records the compatibility rules and decisions that came out of
the port, and the steps that remain: adopting `clap` and typed error handling.

The maintained module responsibilities, UTF-8 policy, and startup recovery design
are recorded in [Runtime architecture](runtime_architecture.md).

## Downstream consumer boundary

The OQTOPUS Manager (`oqtopus-team/oqtopus-manager`) drives this CLI as a
subprocess. It is the primary non-human consumer, and its expectations form a
compatibility boundary that holds even where a behavior looks like an
incidental Bash detail.

The Manager executes `oqtopus` found on `PATH`, without a shell, with the
working directory set to an environment root and with no controlling terminal.
The boundary therefore covers:

- The invoked argv surface: `init`, and for `backend` and `cloud-local` the
  `status`, `info`, `versions`, `device-status`, `install`, `update`,
  `uninstall`, `build`, `start`, `stop`, and `restart` subcommands.
- The human-readable stdout of the read-only commands, which the Manager parses
  line by line: the `name: state` rows of `status` including their `(PID N)`
  and container annotations, the `key=value` rows of `info`, and the order,
  current-version marker, and annotations of `versions`.
- Exit status, and the separation of stdout from stderr for captured commands.
- Incremental output: streamed commands must flush progress as it happens
  rather than at process exit, and must not keep the standard streams open
  through a spawned daemon. This is a real porting hazard that snapshots of
  finished output cannot detect. Flush progress at notification boundaries,
  including updates without a trailing newline; do not rely on implicit line
  buffering. Additional buffering must not delay those notifications. Flush
  pending output before handing the same stream to a child process so that
  parent and child output retains its intended order. Progress goes to
  stdout.
- The environment-root layout the Manager reads directly, such as
  `logs/<service>/service.log` and `config/.env`.

Structured (`--json`) output is an additive future direction, not a substitute
for this boundary: text output stays stable until a coordinated change is
agreed with the Manager.

Changes touching this boundary must state, in the pull request, whether the
Manager's parsing still holds.

## Result data and rendering

Result data stays separate from text rendering.
Commands such as `status` should return a command-specific struct containing
the observed state, including fields such as service names, states, and PIDs.
A separate text-rendering function accepts that result and a `Write` sink,
preserving the existing text format. A future JSON renderer can serialize the
same result without reconstructing data from display strings.

A wrapper around `println!` or an API accepting only formatted strings does
not establish this boundary. Commands use concrete result types (such as
`VersionInfo` and `BackendInfo`) and text-rendering functions in `src/text.rs`.
Defer a shared output trait, JSON schemas, and `--json` implementation until
there is a concrete need for them.

Outputs whose compatibility contract requires original text remain verbatim.
For example, `BackendInfo` retains the UTF-8 metadata text, preserving unknown
fields and formatting. Text uses `String`/`&str`; metadata that is not valid
UTF-8 is rejected. Future structured output can add a parsed view without
regenerating the existing text output from that view.

Progress notifications are separate from a command's final result and are
flushed explicitly. Preserve text-mode stdout/stderr behavior. In a
future JSON mode, reserve stdout for the structured result and route progress
and child-process logs separately so that they cannot corrupt it. Decide any
streaming JSON protocol when an actual consumer requires one.

## Snapshot policy

Snapshots are compatibility evidence, not an automatic declaration that every
observed Bash behavior is permanent.

Use snapshots when reviewing a complete observable artifact is useful, such as
human-readable command output or generated files. Prefer focused assertions or
unit tests when they express parsing, ordering, validation, or other individual
semantics more clearly.

Help text is byte-stable and pinned by snapshots; changing it is a deliberate,
reviewed change.

Output the Manager parses is pinned twice: by a snapshot of the whole
artifact, and by focused assertions for the individual details its parsers
depend on, such as row order, the `(PID N)` form, and the current-version
marker. A snapshot alone records those details without stating that they are
load-bearing.

External calls that are part of product behavior, such as `uv` or Docker
invocations, may be tested when their arguments or effects matter.

Snapshot changes are reviewed; they are never accepted mechanically.
Characterization tests run the Rust executable and compare its output with the
saved snapshots.

Environment-dependent characterization tests create `.metadata` and the
required directory structure in a fresh temporary directory. They do not use a
developer's local environment. Machine-specific temporary paths are normalized
to `<TEST_ROOT>` before snapshot comparison; other volatile values such as PIDs
are either avoided, normalized, or checked with focused assertions.

## Test requirement

Every change must include tests sufficient to validate its argument handling,
main behavior, error handling, and externally observable results.
Compatibility-sensitive output and artifacts should use snapshots; other
behavior should use whichever focused tests communicate the expectation most
clearly.

This document does not prescribe a test count, mocking strategy, or a fixed
ratio of snapshot, integration, and unit tests.

## Restored cloud-local database and storage parity

`cloud-local status` derives the `db` row from `oqtopus-cloud-infra status`
(exit 0 or 3, one `<service>: running|stopped` row per service), restoring parity
with the Bash behavior already merged in oqtopus-cli#36. The service-name
annotations, `Running` / `Partially running` / `Stopped` states, fallback to
`db: Stopped` on failure, and process-service row order preserve that existing
Manager output contract. They are not a new output-contract change.

Any other outcome, including invalid UTF-8 on the infra command's stdout,
prints `db: Stopped`, so every service row is still printed for the Manager's
line-by-line parsing. Its stderr is discarded, and Rust closes its stdin
rather than inheriting it. A missing `.venv` also reports stopped without
invoking uv, which would otherwise create an empty environment.

Cloud-local database start and stop also delegate to `oqtopus-cloud-infra`,
restoring the remaining lifecycle behavior from oqtopus-cli#36. The infra command owns
readiness checks, migrations, seeding, and storage initialization. Stop preserves
the containers, network, and volumes rather than running `docker compose down`.
API and worker startup uses the cloud entry points and scoped settings from
`config/.env`. Cloud v1.8.0 or later is required; older releases without these
commands are rejected with an update instruction.

## Decided compatibility changes

- `version` prints only the version compiled into the executable and never
  contacts the network. The `OQTOPUS_CLI_VERSION` environment variable is no
  longer consulted. This is tested by direct comparison, not by snapshot, and
  Cargo embeds `[package].version` from `Cargo.toml` through `CARGO_PKG_VERSION`.
  Release packaging does not inject or rewrite it: `release.yml` verifies that
  the tag is exactly `v` followed by that version. Before each release, maintainers
  must bump `Cargo.toml` and update `Cargo.lock`, as described in the
  [release procedure](../docs/developer_guidelines/development_flow.md#release-procedure).
- Automatic migration of old `.metadata` keys, such as `env_root` to
  `environment_root`, is preserved for backward compatibility, including when
  it is triggered by read-only commands.
- Metadata parsing requires the `key=value` form. A bare `template` line is
  therefore reported as a missing template instead of reproducing Bash's
  accidental treatment of the whole line as its value.
- CRLF metadata is accepted. Validation ignores the carriage return through
  Rust's line parsing, while successful `info` output retains the original byte
  sequence. The legacy parser rejected these files because it included the
  carriage return in the field value.
- Metadata and device-status text must be valid UTF-8. Invalid text is rejected
  on read rather than interpreted lossily or retained through a parallel binary
  editing path. Every command reports it identically, including `versions`,
  which otherwise runs without an environment: an environment it cannot decode
  is reported rather than silently listed without its installed markers.
  Successful metadata output preserves the original UTF-8 text; binding edits
  preserve untouched lines, including their line endings and an unterminated
  final line. Updating a CRLF-terminated binding preserves CRLF, and an appended
  binding follows the file's last line ending. Bash concatenated an appended
  binding onto an unterminated final line; Rust separates them instead.
- Command-line arguments are required to be valid UTF-8. Bash forwards arbitrary
  bytes, but no supported invocation needs them, and carrying `OsString` through
  routing and every command signature costs more than the capability is worth.
  Arguments are collected with `args_os()` and validated once at the process
  boundary. Invalid UTF-8 produces `Error: command-line arguments must be valid
  UTF-8.` on stderr with exit status 1 and no stdout, before routing.
- `backend device-status` reports a failed write as
  `Error: failed to write device status file: <reason>` rather than the shell
  redirection error Bash emits. The exit status is unchanged, and no consumer
  parses this message.
- Native `versions` commands do not reproduce diagnostics emitted directly by
  a failing `curl` process. They preserve the CLI-owned error message and exit
  status; no downstream consumer parses the removed tool-specific diagnostic.
- Native `init` preserves the target environment directory when download or
  extraction fails, but cleans its private temporary extraction directory.
  Bash leaked that temporary directory by exiting before its cleanup command.
  Rust also reports CLI-owned extraction and copy errors without reproducing
  diagnostics emitted directly by `tar`, `find`, or `cp`.
- Native install and update commands use the shared Rust HTTP and archive
  implementations established by `versions` and `init`. They do not reproduce
  diagnostics or PATH requirements from `curl`, `jq`, or `tar`; CLI-owned
  errors and exit status remain unchanged. The `uv` and Docker processes remain
  external product behavior, including their argument order and inherited
  standard streams.
- Native `backend build sse-runtime` reads the real user and group IDs through
  the platform API instead of invoking `id`. This removes one shell-tool PATH
  dependency while preserving the Docker build arguments.
- Native service lifecycle commands execute `uv` and Docker directly instead
  of constructing shell-escaped command strings for `eval`. Background
  services inherit the legacy SIGHUP-ignore behavior, while PID files,
  per-service start locks, command arguments, environment loading, startup
  ordering, and text output remain compatible.
- Native service PID handling rejects PID 0. Bash accepted it, even though
  signaling PID 0 targets the CLI's entire process group rather than one
  managed service; treating a corrupt PID file as stopped avoids that unsafe
  side effect.
- Rust service startup uses an OS lock on a persistent
  `pids/.<service>.start.guard` file. The old start-lock directory is retained
  only for diagnostics: a leftover directory is reused without checking its
  PID, so Rust mutual exclusion does not rely on `Drop` running. The Bash CLI
  relied on the directory alone, so a Rust and a Bash caller no longer exclude
  each other. Children publish their PID before executing the service so
  killing the caller cannot leave an executing service without its PID record.
- Release uninstall continues to remove only the shared release directory and
  leaves the environment binding in metadata. Branch uninstall removes the
  environment-local checkout and its binding. Install and update write a
  binding only after download, extraction, synchronization, and any requested
  image build succeed; a multi-component install keeps work completed before a
  later component fails.

## Remote-data test policy

Commands that read remote refs use fixed git smart-HTTP advertisement fixtures
in the normal test suite, without network access, and failure cases use a
deterministic failed fetch. Live GitHub access is a manual integration check
rather than a CI requirement.

`init` tests likewise use fixed archive bytes and a fixed UTC creation time.
They verify the requested branch through the exact download URL, then compare
the generated directory tree, metadata, and selected rendered files with
snapshots.

Install and update tests map each expected URL to a fixed response, allowing a
single invocation to resolve refs and then download an archive without network
access. Fake `uv` and Docker executables preserve and expose child-process
arguments and output order while creating only the completion markers the CLI
inspects.

GitHub archive extraction validates every entry before writing. Absolute or
escaping symbolic-link targets, hard links, special entries, duplicate paths,
and entries nested beneath an archive-provided symbolic link are rejected.
Extraction also refuses to traverse a symbolic link already present below the
target directory. Link targets are resolved through the complete link graph before
applying parent components; cycles and chains exceeding 40 links are rejected.
Before `init` copies a template subtree, it revalidates links relative to that
subtree, since a link inside the archive could escape the relocated environment.
Regression tests cover pivot links, relocation, and external-file preservation.
A regression test verifies that a link followed by a nested
file cannot overwrite a file outside the target.

## Installation and rollback

`release.yml` publishes one archive per supported target and a `SHA256SUMS`
file. `scripts/install.sh` installs the archive for the user's platform after
verifying its digest, and keeps the executable named `oqtopus` in the chosen
directory, because the Manager resolves it from `PATH` by name.

The installer selects the installation method by the requested tag: v1 tags
are installed from their source archive as the shell-script CLI, and every
later tag from the release binaries. Without `--version` it installs the
latest stable `vX.Y.Z` tag, so the default stays on v1 until v2.0.0 is
released and switches without an installer change. Rollback is reinstalling
an earlier tag with `--version`. The v1 path is removed once v1 no longer
needs to be installable.

## Remaining steps

### `clap`

Replace the hand-written argument parsing with `clap`. Behavior is kept where it
matters; snapshot changes are reviewed one by one, and deviations in details
that nothing depends on, such as malformed-argument errors and generated usage
text, are accepted and recorded. This step also decides the stream and exit
status of argument errors and usage output: `clap` defaults to stderr and
status 2, while the CLI today prints usage on stdout and exits with 0 or 1.
The downstream consumer boundary is not relaxed by this step.

### Typed error handling

[Error handling](error.md) defines the target. It is reached in two stages,
with `clap` between them.

**Stage 1 prerequisite (done, #57).** Before changing any error types, land a separate PR
with characterization tests that run the current CLI. For each failure below,
assert exit status 1 and the complete stdout and stderr bytes, including any
progress, the `Error: ` prefix on stderr, and trailing newlines.

- **Spawn failure.** Make the manager command fail to execute. The error reads
  `failed to start 'manager'. The process exited immediately.`
- **Immediate background exit.** Let the command start and exit before the
  startup check. Cover both manager (`failed to start manager.`, no quotes)
  and a backend service (`failed to start 'core'.`). Both messages end with
  `The process exited immediately.`
- **Stop timeout.** Keep the service alive for five seconds after TERM. Cover
  the backend/manager wording (`failed to stop '{service}'. The process did not exit within 5 seconds after TERM was sent.`)
  and the cloud-local wording (`{service} (PID {pid}) did not stop within 5 seconds.`).
- **Concurrent start.** Hold the start guard while a second CLI tries to
  start the service. Cover a live owner PID and an unavailable owner PID.
  The message ends with `already in progress (PID {pid}).` and
  `already in progress.`, respectively.

**Stage 1, before `clap`: types only, identical output (done).** Replace every
`String` and `()` error with typed errors. Every cause is a `#[source]` from
the start, so tests can check that it is reachable. Meanwhile each variant's
`#[error(...)]` holds today's text byte for byte: where today's message
includes its cause, the format string includes `{cause}`, joined with `": "`
or `". "` as today, and trailing periods and fixed sentences such as
`The process exited immediately.` stay as they are. `Report` writes
only the top-level `Display` and its hint lines; it neither walks the chain nor
escapes. This breaks the rule that a message never repeats its cause, but only
tests walk the chain during stage 1. Every variant spells out its own text, so
none can silently fall back to a different rendering.

Stage 1 lands as small pull requests, each with zero snapshot diff:

1. Foundation: `thiserror`, `error::Error` with a temporary `Legacy(String)`
   variant for unconverted code, the stage-1 `Report` and
   `write_error`, one progress helper, and the `process` module with
   `ChildError` and a single `ensure_command`. The module map in
   [Runtime architecture](runtime_architecture.md) gains `error` and `process`.
2. Independent tracks, reviewable in parallel: `remote` and `archive`, then
   `versions`, `init`, and `operations`; `environment` and `metadata`;
   `service` start (`prepare_start` and `PendingStart`, removing
   `manager_style`), then stop (`StopOutcome`, removing `StopStyle`). The
   start lock is now released before the "already running" line is written,
   not after; this cannot start a service twice, and the pull request says so.
3. Domains: `backend`, `cloud_local`, `manager`.
4. Remove `Legacy`. `args` goes last, because `clap` replaces most of it.

While `Legacy` existed, a typed error passed to unconverted code was converted
to `String` with `Report`, so its hint lines were kept, and the outermost
`write_error` added the prefix, newline, and flush once. All four steps have
landed: no `String` or `()` error, `Legacy` variant, or temporary conversion
remains.

An unchanged snapshot suite is necessary but not sufficient: snapshots record
finished stdout and stderr separately, not the order between them or paths no
case reaches. Pull requests that rewrite such paths add behavior tests with
`assert_written`, as PR #47 does for `stop all`.

**Stage 2, after `clap`: text only, in one pull request.** Switch `Report` to
the final form (walk the chain, escape every piece), and in the same change
give every format string its final text: remove `{cause}`, the fixed sentences
that stand in for a cause (such as `The process exited immediately.` in a
domain's message), and the trailing period before a cause, and turn shared
variants that domains wrap into phrases that read as causes. Otherwise a cause
is printed twice. Hidden causes (network, proxy, archive, child process) now
appear, and `". "` joins become `": "`. Error types and their `source()` do not change. Doing this after
`clap` means one style decision and one Manager check for both. For example:

```text
before: Error: failed to synchronize manager v2.0.0 with uv.
after:  Error: failed to synchronize manager v2.0.0 with uv: uv failed with exit status: 1

before: Error: failed to start 'core'. The process exited immediately.
after:  Error: failed to start 'core': failed to run uv: Permission denied (os error 13)
```

## Open migration decisions

- When structured (`--json`) output is introduced, and whether the
  human-readable output is frozen, kept as-is, or allowed to change at that
  point.
