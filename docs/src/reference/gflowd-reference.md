# gflowd Reference

`gflowd` manages the local gflow daemon.

## Usage

```bash
gflowd [options] [command]
gflowd completion <shell>
```

## Common Examples

```bash
# Initialize config interactively
gflowd init

# Initialize config non-interactively with defaults
gflowd init --yes

# Start the daemon
gflowd start

# Start with restricted GPUs and random allocation
gflowd start --gpus 0,2 --gpu-allocation-strategy random

# Start with faster GPU occupancy polling
gflowd start --gpu-poll-interval-secs 3

# Install the optional systemd user service (auto-start + crash recovery)
gflowd service install

# Reload without downtime
gflowd reload

# Restart the daemon with a new GPU restriction
gflowd restart --gpus 0-3

# Check status or stop the daemon
gflowd status
gflowd stop
```

## Global Options

- `-c, --config <path>`: use a custom config file
- `--cleanup`: clean up the configuration file
- `-v/-vv/-vvv/-vvvv`: increase daemon logging verbosity
- `-q`: reduce daemon logging verbosity

## Commands

### `gflowd init`

Create or update the configuration file via a guided wizard.

```bash
gflowd init [--yes] [--force] [--advanced] [--gpus <indices>] [--host <host>] [--port <port>] [--timezone <tz>] [--gpu-allocation-strategy <strategy>] [--gpu-poll-interval-secs <seconds>]
```

Options:

- `--yes`: accept all defaults without prompts
- `--force`: overwrite an existing config file
- `--advanced`: configure advanced options such as notifications
- `--gpus <indices>`: restrict scheduler-visible GPUs, for example `0,2` or `0-2`
- `--host <host>`: daemon host (default: `localhost`)
- `--port <port>`: daemon port (default: `59000`)
- `--timezone <tz>`: store a timezone like `Asia/Shanghai` or `UTC`; use `local` to leave it unset
- `--gpu-allocation-strategy <strategy>`: `topology` (default), `sequential` or `random`
- `--gpu-poll-interval-secs <seconds>`: poll NVML for GPU occupancy changes every N seconds (default: `10`, minimum: `1`)

### `gflowd start`

Both personal and shared modes use the installed systemd user service if present,
otherwise automatically start a transient `systemd-run --user` service (`gflowd-transient.service`, `Restart=on-failure`, no files written to `~/.config/systemd/user/`),
otherwise fall back to a direct detached process holding an exclusive `flock` on `gflowd.lock`. Legacy `gflow_server` tmux sessions are still recognized by
`gflowd status` and `gflowd down`.

```bash
gflowd start [--share] [--gpus <indices>] [--gpu-allocation-strategy <strategy>] [--gpu-poll-interval-secs <seconds>]
```

`up` is an alias of `start` and is shown as such in `gflowd --help` (`start [aliases: up]`).

### `gflowd reload`

Reload the daemon (personal or shared) via `SIGUSR2` handoff so durable job runners survive. Installed systemd services restart via `systemctl --user start`; transient systemd units are relaunched via `systemd-run --user` with the latest CLI overrides. Legacy tmux-hosted personal daemons are migrated automatically via `SIGUSR2` without interrupting running jobs.

```bash
gflowd reload [--gpus <indices>] [--gpu-allocation-strategy <strategy>] [--gpu-poll-interval-secs <seconds>]
```

### `gflowd restart`

Stop the daemon and start it again.

```bash
gflowd restart [--gpus <indices>] [--gpu-allocation-strategy <strategy>] [--gpu-poll-interval-secs <seconds>]
```

Use this when a full restart is acceptable or needed.

### `gflowd status`

Show whether the daemon is running, how it is hosted (systemd user service,
direct process, or legacy tmux session), the local runner state in shared mode,
and a daemon summary (version, PID, uptime, executor,
GPU availability) fetched from the running daemon.

```bash
gflowd status
```

In shared mode, `gflowd status` queries the owner’s daemon over a local Unix socket.

Example when hosted as a systemd user service:

```text
Status: Running
Hosting: systemd user service (gflowd.service).
Version:   0.4.18
PID:       3628801
Uptime:    25h57m21s
Executor:  tmux
GPUs:      8 total, 8 available
```

### `gflowd stop`

Stop the daemon.

```bash
gflowd stop
```

`down` is an alias of `stop` and is shown as such in `gflowd --help` (`stop [aliases: down]`).

### `gflowd up --share`, `gflowd join <owner>`, `gflowd leave`

Start a [shared queue](../user-guide/multi-user) as a regular Linux user. Each member installs the CLI and joins using the owner's username. Choose an owner you trust with your submission environment and permission to supply commands that run as you. The owner or an admin approves access.

```bash
gflowd up --share    # Bob
gflowd join bob      # Alice
gctl approve alice   # Bob
```

The CLI remembers your choice per machine. The owner can use `gflowd up` to resume scheduling. Members can run `gflowd leave` to return to personal mode while keeping existing jobs and membership. The owner must run `gflowd down` first.

### `gflowd service`

Manage the systemd user service (personal or shared mode).

```bash
gflowd service install [--share] [--gpus <indices>] [--gpu-allocation-strategy <strategy>] [--gpu-poll-interval-secs <seconds>]
gflowd service uninstall
```

`install` writes `~/.config/systemd/user/gflowd.service` (including `--direct-internal`, and `--share-internal` when `--share` is passed), reloads systemd and runs `enable --now`. It requires a systemd user manager. On systems without one, run `gflowd start` to host the daemon as a direct process.

### `gflowd completion <shell>`

Generate shell completion scripts.

```bash
gflowd completion bash
gflowd completion zsh
gflowd completion fish
```

## Notes

- `--gpus` affects which GPUs the scheduler may allocate for new work.
- `--gpu-allocation-strategy` accepts `topology` (default), `sequential` or `random`.
- `--gpu-poll-interval-secs` controls how quickly unmanaged GPU occupancy changes are detected.
- `gflowd start`, `reload`, and `restart` all accept the same GPU-related overrides.
- The daemon always holds an exclusive
  `flock` on `gflowd.lock` in the runtime directory. The lock is both mutual
  exclusion (a duplicate `up` is refused) and a crash-safe liveness signal: it
  is released automatically when the daemon exits, so `status` never reports a
  stale instance. The lock file also records the daemon's identity (`pid` +
  `pgid` + process start time); `down`/`restart` verify it before signalling so
  a recycled PID is never SIGTERM/SIGKILLed. This replaces the older plain-PID
  `gflowd.pid`, which is no longer written or read.

## See Also

- [Configuration](../user-guide/configuration)
- [GPU Management](../user-guide/gpu-management)
- [Quick Reference](./quick-reference)
