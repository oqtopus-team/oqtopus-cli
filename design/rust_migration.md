# Rust CLI migration follow-ups

Remove this record when the parser and diagnostic follow-ups are complete.
The maintained behavior is described in [Runtime architecture](runtime_architecture.md)
and [Error handling](error.md).

## Argument parsing

[Issue #49](https://github.com/oqtopus-team/oqtopus-cli/issues/49) tracks
replacing hand-written parsing with `clap`. Preserve the
[Manager's CLI invocations](runtime_architecture.md#manager-subprocess-contract).
Decide the wording, stream, and exit status of help, usage,
and invalid-argument responses before approving snapshot changes. In
particular, existing usage responses are written to stdout and may exit 1,
while `clap` normally reports a parse error on stderr with status 2.

## Diagnostic rendering

[Issue #50](https://github.com/oqtopus-team/oqtopus-cli/issues/50) follows the
parser migration. Change the renderer and variant messages together so that
each cause appears once. Keep the existing error types and `source()` chains.
Use short lowercase phrases without trailing periods, quote user-supplied
names, and keep hint lines separate. Review the full chain for sensitive values
such as proxy credentials.

Render `Error: ` followed by the message and each cause joined with `: `,
then the hint lines. Escape LF as `\n`, CR as `\r`, and ESC as `\u{1b}`
in the message, in every cause, and in each hint. Leave other characters
verbatim and preserve the line breaks inserted by the renderer between hints
and at the end of the report.

Examples of current and proposed reports:

```text
Current:  Error: failed to synchronize manager v2.0.0 with uv.
Proposed: Error: failed to synchronize manager v2.0.0 with uv: uv sync failed with exit status: 1

Current:  Error: failed to start 'core'. The process exited immediately.
Proposed: Error: failed to start 'core': failed to run uv: Permission denied (os error 13)
```

Review changed snapshots and troubleshooting examples together. Check how the
Manager displays the new text and verify stream selection, order, flushing,
and exit status for streamed failures.

## Compatibility references

- [Runtime architecture](runtime_architecture.md#text-and-compatibility)
  records the Manager's output and layout contracts.
- [Migrating From v1](../docs/usage/migrating-from-v1.md) covers differences
  users need when upgrading or rolling back.
