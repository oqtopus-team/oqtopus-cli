# Rust CLI error handling

Command failures carry typed context and causes. The CLI renders those errors
using the established text and stream conventions, which OQTOPUS Manager
displays in its UI.

## Error types and propagation

Each module defines errors for its own operations using `thiserror`. Variants
identify the failed operation and keep relevant context such as the path,
service, or version. Attach a lower-level cause at the call site with
`map_err` and retain it as a `#[source]` field. Context-free conversions from
`io::Error` or HTTP library errors would lose the operation that failed.

Shared mechanisms return their own error types. The command-level aggregate's
`Start` and `Stop` variants require explicit conversion so each domain
chooses whether to pass the shared error through or wrap it with its own
wording. The wrapper retains the shared error as a cause.

## Rendering

The report preserves current diagnostics by printing the top-level
`Display` message and its hints. Keep hinted errors directly in the
aggregate so the renderer can access their hints. Causes remain available
through `source()` for the planned rendering change.

| Situation | stdout | stderr | Exit status |
| --- | --- | --- | --- |
| Successful command | Result or progress as applicable | Any inherited child output | 0 |
| Command returns an error | Output already written | Error report, plus any earlier inherited child output | 1 |
| A stop fails in `stop all` or `restart all` | Progress so far and for remaining stops | One report per stop failure, plus any inherited child output | 1 |
| Argument decoding or unknown command fails | Empty | Error report | 1 |
| Help or usage | Help or usage text | Empty | 0 for help, 1 for command usage on invalid input |
| Foreground process service exits | Progress and child stdout | Child stderr | Child's exit code or 128 plus the terminating signal |

## Compatibility checks

OQTOPUS Manager displays captured stderr as error detail and combines stdout
and stderr for streamed commands. Review changes to diagnostics as displayed
by the Manager and update any quoted messages in
[Troubleshooting](../docs/usage/troubleshooting.md).

Use unit tests to check error variants, retained context, and the cause
chain. Use snapshots to review complete reports, including hints. Use
characterization tests with `assert_written` to check stream selection and
order across stdout and stderr. Flush tests must observe writes as they happen
because finished output alone cannot verify timing.

The planned changes to diagnostic wording, cause rendering, and escaping are
tracked in [Rust migration](rust_migration.md#diagnostic-rendering).

## Alternatives considered

Module-specific enums give callers, tests, and future structured renderers
stable variants to match. String errors and a convention based on attaching
messages with `anyhow` would leave those consumers relying on message text.
A single crate-wide enum would couple shared modules and obscure operation
context behind generic variants. `thiserror` keeps the derive and rendering
surface small. `snafu` adds more macro machinery, and rich multiline report
formats from tools such as `miette` or `color-eyre` would split a failure
across the Manager's progress lines.
