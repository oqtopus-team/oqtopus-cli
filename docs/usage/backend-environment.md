# Backend Environment

This page describes environments created with `--template backend`. For
cloud-local environments, see [Cloud-Local Environment](./cloud-local-environment.md).

An OQTOPUS backend environment is a local directory created by:

```bash
oqtopus init <env_name> --template backend
```

The template is fetched from the `main` branch of `oqtopus-cli` by default.
Pass `--branch <branch>` to fetch it from another branch instead (mainly
useful when testing in-development templates):

```bash
oqtopus init <env_name> --template backend --branch <branch>
```

Run backend commands from the root of this environment. `backend versions`
also works outside an environment.

## Environment Name

`env_name` is used as the local environment directory name and is recorded in
`.metadata`.

It is also used to generate Docker-related configuration values such as
`SSE_CONTAINER_IMAGE` and `SSE_CONTAINER_NETWORK`. For that reason, `env_name`
must be Docker-safe.

Allowed pattern:

```text
^[a-z0-9][a-z0-9_.-]*$
```

Use lowercase letters, digits, `.`, `_`, or `-`, and start with a lowercase
letter or digit.

Examples:

- `my-demo`
- `oqtopus_dev`
- `demo1`

Invalid names include uppercase letters, spaces, path separators, and names
starting with `.`, `_`, or `-`.

## Directory Layout

```text
<env_name>/
  .metadata
  config/
    .env
    core/
    sse_engine/
    mitigator/
    estimator/
    combiner/
    tranqu/
    gateway/
  logs/
    core/
    sse_engine/
    mitigator/
    estimator/
    combiner/
    tranqu/
    gateway/
  pids/
  sse_work/
```

## `.metadata`

`.metadata` records environment-specific information such as:

- the environment template;
- the environment name;
- the absolute environment path;
- the shared backend installation root;
- the installed component versions bound to this environment.

Do not move an environment directory after creating it. Backend commands check
that the current directory matches the `environment_root` recorded in `.metadata`.

## `config/`

`config/` contains backend configuration files.

`config/.env` contains environment variables used when launching backend
processes. These variables are applied only to the launched process environment;
they are not written to your global shell environment.

`config/.env` is a configuration file and should not contain secrets.

During `oqtopus init`, OQTOPUS CLI replaces `{{ env_name }}` placeholders in
`config/.env` with the validated environment name. This is used for
Docker-related values such as `SSE_CONTAINER_IMAGE` and
`SSE_CONTAINER_NETWORK`, so separate environments do not use the same Docker
image or network names by default.

## `logs/`

`logs/` contains one directory for each managed service.

OQTOPUS CLI creates the directories, but it does not create application log
files. Log files are created by the backend applications according to their
`logging.yaml` configuration.

## `pids/`

`pids/` stores PID files for managed services.

The CLI uses these files to detect running services and to stop them safely.

## `sse_work/`

`sse_work/` is the host-side working directory for dynamically launched
`sse_runtime` Docker containers.

The default `SSE_HOST_WORK_PATH` in `config/.env` points to this directory
relative to the environment root.
