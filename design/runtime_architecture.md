# Rust CLI runtime architecture

The `oqtopus` executable implements CLI routing, environment management, and
service lifecycle in Rust. The [release workflow](../.github/workflows/release.yml)
builds platform binaries, and the [installer](../scripts/install.sh) selects the
binary for a user's platform. See the [release procedure](../docs/developer_guidelines/development_flow.md#release-procedure)
for packaging and versioning.

## System context

The OQTOPUS Manager application invokes the CLI as a subprocess. The CLI's
`manager` module manages installations and service processes of that application.

```mermaid
flowchart LR
    user["User / shell"]
    consumer["OQTOPUS Manager application"]
    cli["oqtopus: Rust CLI"]
    processes["Managed service processes"]
    docker["oqtopus-cloud-infra / Docker Compose<br/>cloud-local database and storage"]
    files["Environment directory<br/>.metadata, config/, pids/, logs/"]
    installed["Component installation directories"]
    remote["GitHub repositories<br/>templates, tags, archives"]
    build["External installation / build tools"]

    user -->|"argv, environment, working directory"| cli
    consumer -->|"subprocess invocation"| cli
    cli -->|"stdout, stderr, exit status"| user
    cli -->|"text results and incremental progress"| consumer
    cli -->|"start, inspect, stop"| processes
    cli -->|"database lifecycle"| docker
    cli -->|"read / write"| files
    cli -->|"install / update / remove"| installed
    cli -->|"fetch"| remote
    cli -->|"execute"| build
```

## Responsibilities and dependencies

### Module map

Arrows show primary calls and dependencies on shared types.
The three domain modules are grouped to avoid repeating their common edges;
each owns its own `components`, `lifecycle`, `operations`, and `versions`
submodules.

```mermaid
flowchart TB
    main["main<br/>signals, argv, process exit"]
    cli["cli<br/>route selection, dispatch, output orchestration"]
    init["init<br/>environment template creation"]
    completion["completion<br/>shell completion scripts"]
    version["version<br/>compiled CLI version"]
    domains["backend / cloud_local / manager<br/>command policy, service inventory, sequencing<br/>components / lifecycle / operations / versions"]

    subgraph shared["Shared mechanisms and result types"]
        args["args<br/>argument checks"]
        environment["environment<br/>environment validation"]
        metadata["metadata<br/>UTF-8 metadata editing"]
        service["service<br/>PID inspection, start lock, spawn, stop"]
        lifecycle["lifecycle<br/>outcomes and shared skip message"]
        operations["operations<br/>install, update support, remove, build"]
        versions["versions<br/>component version discovery"]
        remote["remote<br/>HTTP and Git ref discovery"]
        archive["archive<br/>archive extraction"]
        progress["progress<br/>incremental notifications and flushing"]
        process["process<br/>one-shot external programs"]
    end
    text["text<br/>final result and error rendering"]
    error["error<br/>command-level error aggregate"]

    main --> cli
    cli --> domains
    cli --> init
    cli --> completion
    cli --> version
    cli --> text
    cli --> error
    domains --> error
    text --> error
    domains --> args
    domains --> environment
    domains --> metadata
    domains --> service
    domains --> lifecycle
    domains --> operations
    domains --> versions
    environment --> metadata
    operations --> metadata
    operations --> versions
    operations --> remote
    operations --> archive
    operations --> progress
    service --> progress
    domains --> progress
    operations --> process
    domains --> process
    service --> process
    lifecycle --> progress
    versions --> metadata
    versions --> remote
    init --> remote
    init --> archive
```

`main` restores the default SIGPIPE disposition so pipelines exit silently
when the reader closes its end early. It decodes arguments as UTF-8 before
dispatch. Invalid UTF-8 produces an error on stderr and exit status 1.
`cli` selects routes and streams, sends command-specific results to `text`,
and maps outcomes to exit codes.

Streamed commands write progress through `progress::Reporter`. Every update
flushes immediately, including updates without a trailing newline. Callers
flush before passing the stream to a child to preserve the order of CLI and
child output. Background services redirect their standard streams so the CLI
caller can finish reading as soon as the CLI exits.

`backend`, `cloud_local`, and `manager` own their command argument handling,
environment requirements, component definitions, service command construction,
and sequencing of start/stop/restart or installation steps. These domains may
use submodules to keep related operations readable. A command is found under
its domain rather than in a catch-all module for every lifecycle operation.

Final result data stays separate from its rendering. Keeping command-specific
outcomes lets a future renderer consume the same data without parsing the text
format. See [Error handling](error.md) for failure outcomes and diagnostics.

Service membership has one authoritative inventory per domain. Status order,
startup order, and shutdown order are separate policies, named explicitly
where they differ. Sharing an inventory must not silently reorder commands or
output consumed by the Manager. Component-specific policy stays with the
domain; reusable execution steps belong in shared helpers.

## Text and compatibility

Metadata and other text files use `String`/`&str` and are decoded as UTF-8 at
the read boundary. Required reads, such as `.metadata` and the device-status
file, report a decoding failure. Optional inputs, such as service PID files and
`config/.env` exports, fall back to absence on a read failure. Archives and
other binary payloads use byte buffers.

Environment validation may migrate legacy `.metadata` keys even on a read-only
command. Successful `info` output preserves the resulting text, including
unknown fields, ordering, and CRLF. Metadata edits preserve untouched text and
replace the file atomically so readers see a complete version.

### Manager subprocess contract

The Manager resolves `oqtopus` on `PATH` and invokes it directly. These
invocations must work without a controlling terminal. The Manager runs
`oqtopus init <name> --template <template>` in the parent of the new environment.
It runs the following subcommands from the environment root.

| Command family | Subcommands used by the Manager |
| --- | --- |
| `backend` and `cloud-local` | `status`, `info`, `versions`, `install`, `update`, `uninstall`, `start`, `stop`, `restart` |
| `backend` only | `device-status` and `build sse-runtime` |

The Manager can pass `--foreground` to `start` and `--skip-sse-build` to
`backend install`.

The Manager relies on exit codes, stdout/stderr selection, progress timing,
and environment layout (`.metadata`, `config/.env`, `pids/`, and
`logs/<service>/service.log`). It parses `status` rows including
their order, PIDs, and database container annotations, `info` rows in
`key=value` form, and the order, current-version marker, and annotations of
`versions`. Review changes to these contracts with the Manager and describe
the impact in the pull request.

### Structured output

A future `--json` mode should reserve stdout for the structured result and
route progress and child-process output separately. When to add JSON and
whether to freeze human-readable output at that point remain open. Changes to
the text contract require coordination with the Manager.

## Source archives

`init` and component installs use the shared [archive extractor](../src/archive.rs).
It validates every entry before writing to the destination. Before copying a
template, `init` revalidates symbolic links relative to the template subtree
because that subtree becomes the new environment root.

## Process startup and termination

### Process-backed service startup

This sequence follows [`service::prepare_start` and `PendingStart::spawn`](../src/service.rs)
for a single process-backed service. The domain determines multi-service
ordering. The diagram shows the normal path, a busy lock, and spawn failures.

```mermaid
sequenceDiagram
    participant CLI as cli
    participant Domain as Domain lifecycle
    participant Env as environment
    participant Service as service
    participant OS as OS / environment files
    participant Child as Child process

    CLI->>Domain: start(args, output)
    Domain->>Env: Validate environment
    Env-->>Domain: Environment or error
    Note over Domain,Service: Continue only after successful validation and argument checks
    Domain->>Service: prepare_start(root, inventory service name)
    Service->>OS: Acquire nonblocking flock on persistent start.guard
    alt Lock held by another start
        Service-->>Domain: StartError::Busy
    else Lock acquired
        Service->>OS: Inspect recorded service PID
        alt Service already running
            Service->>OS: Release startup lock
            Service-->>Domain: AlreadyRunning { pid }
            Domain->>Domain: Write skip line with that PID
        else No running service
            Service->>OS: Remove stale PID file, if present
            Service->>OS: Check that uv is on PATH
            Service-->>Domain: Ready(PendingStart), holding the lock
            Domain->>Domain: Construct service command
            Domain->>Service: PendingStart::spawn(command, mode, output)
            Service->>OS: Load config/.env when requested and configure streams
            Service->>Service: Flush pending progress
            Service->>OS: Open service PID file
            Service->>Child: Spawn with inherited guard and PID descriptors
            Child->>OS: Publish own PID before exec
            Child->>Child: Attempt exec of service command
            Note over OS,Child: The child's guard descriptor closes on exec
            alt Spawn / pre-exec / exec fails
                Service->>OS: Attempt PID file removal and release lock
                Service-->>Domain: StartError::Spawn
            else Foreground service
                Service->>OS: Release startup lock
                Service->>Service: Write and flush foreground start line
                Service->>Child: Wait for completion
                Child-->>Service: Exit status
                Service->>OS: Attempt removal of matching PID file
                Service-->>Domain: StartOutcome::Exited with the child's exit code
            else Background service
                Service->>Child: Check for immediate exit after 200 ms
                alt Child already exited
                    Service->>OS: Attempt PID file removal and release lock
                    Service-->>Domain: StartError::ExitedImmediately, worded by the domain
                else Child still running
                    Service->>Service: Write and flush background start line
                    Service->>OS: Release startup lock
                    Service-->>Domain: StartOutcome::Running
                end
            end
        end
    end
    Domain-->>CLI: Lifecycle result or error
```

The background check verifies only that the service process survives its
first 200 ms.

Foreground services inherit the CLI's standard streams. Background cloud-local
process services write stdout and stderr to their service logs. Background
backend and manager services send both streams to `/dev/null` and use their own
application logging configuration.

Startup exclusion uses a nonblocking OS file lock on the persistent
`pids/.<service>.start.guard` file. Keep the file in place so simultaneous
callers always lock the same inode. Because
it outlives every start, an existing guard is opened read-only, which needs no
write access to lock. The OS releases the lock when its last owning descriptor
closes, including after SIGKILL. The `.<service>.start.lock` directory and its
PID are diagnostic. A refused contender can report a live owner if available.
Once the guard is locked, a leftover directory is reused without inspecting its
PID, which may have been reused by an unrelated process.

The child writes its PID before executing the service, using only
async-signal-safe operations between fork and exec. Until exec it inherits the
startup guard. This closes the interval where killing a parent after spawn but
before parent-side PID writing would leave an untracked service. If the caller
dies after publication, a retry observes that service and does not start a
second instance. A PID left by a dead service is removed on retry.

### Process-backed service stop

The shared stop operation checks the recorded PID, treats PID 0 as invalid,
and sends TERM only to a live process. It waits up to five seconds and keeps the
PID file on timeout. If the process exits, the PID file is removed. With no
live process, any stale PID file is removed. Domains render the returned
`StopOutcome` and choose wording for signal failures and timeouts.

Backend and cloud-local own the order and partial-failure behavior of
`stop all` and `restart all`. They report each stop failure as it occurs and
continue attempting the remaining stops. If the stop phase fails during a
restart, they exit with status 1 before starting services again.

### Cloud-local database and storage

The `db` target delegates to `oqtopus-cloud-infra start|stop|status` through
`uv run --no-sync`. The CLI supplies the environment name as
`COMPOSE_PROJECT_NAME`. The infra command owns container lifecycle, readiness,
and initialization.

For status, the CLI captures output and accepts exit 0 or 3. It reads the
reported service states in order and renders one `db` row. If it cannot obtain
status, it renders `db: Stopped` so the Manager still sees the complete set of
rows. Start and stop stream the infra command's output and report a failed
invocation as a command failure.
