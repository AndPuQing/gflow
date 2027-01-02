# Share a Linux workstation

Use one shared queue for everyone scheduling the same GPUs. Each person installs the CLI under their own Linux account. The queue owner needs access to NVML to schedule GPUs. No system service, shared login or administrator privileges are required.

**Join only a queue whose owner you trust to run commands as you.** The Linux account running `gflowd` can read stored submissions and supply commands to your connected runner. Granting someone a queue admin role with `gctl approve --admin` gives them management permissions in the CLI. It does not give them access to the owner's files or other users’ commands.

## Set up the queue

Both Bob and Alice run `uv tool install runqd`. The default executor also needs tmux. If you already run a personal scheduler, let its jobs finish and run `gflowd down` before switching. If you want systemd auto-start for the shared queue, run `gflowd service install --share` (or disable personal auto-start with `gflowd service uninstall`). Personal and shared queues keep separate histories.

```bash
# Bob starts the scheduler
gflowd up --share

# Alice requests access
gflowd join bob

# Bob approves Alice
gctl approve alice
```

Alice can submit immediately after approval. Bob can also approve Alice before she joins. Both accounts remember the queue on this machine. Use `gflowd status` to check the selection.

## Submit a job

Activate your training environment, change to the project directory and run the usual commands.

```bash
gbatch -g 1 python train.py
gqueue
gjob log @
gjob attach @
```

`gbatch` submits directly to `gflowd`. After the scheduler saves the batch, `gbatch` wakes a local `_runner` under your UID. All your jobs in this queue share that process and one bidirectional connection. The scheduler pushes jobs as soon as resources are assigned. Cancellations and results travel over the same connection. The runner exits after 30 seconds of inactivity once all jobs have settled. Viewing the queue, reading logs and attaching to tmux do not start it.

Every 5 seconds the runner checks that active jobs are still supervised and sends a heartbeat. Routine heartbeats never scan the pending queue or trigger scheduling. The scheduler separately samples GPUs through NVML to detect resources freed by programs outside the queue.

Linux signals child exits with `SIGCHLD`. The runner and job supervisors use `inotify` to see cancellation and completion markers as they change. The markers also let a restarted runner recover results.

Only jobs granted resources start an independent `_exec` process to track their descendants. Each running job gets a private tmux server by default. For direct execution without attach, set `type = "process"` under `[executor]` in your own config. The separate `gbatch --shared` option allows multiple jobs to share GPU memory.

## What the scheduler stores

The owner's `gflowd` stores the command and arguments, working directory, parameters and scheduling settings in its private MessagePack state file (mode `0600`). A script submitted by path must still be accessible to the submitter when the job starts. A script piped to `gbatch -` is stored in the queue. While a job is queued or held, its submitter can use `gjob update` to change its command, parameters, Conda environment or retry limit.

Each batch shares one snapshot of the submitting shell's environment. Automatic retries reuse it. The scheduler drops it once the batch and retries have settled, and keeps job history. A manual `gjob redo` captures the current shell's environment. The CLI skips session variables such as `TMUX`, `SSH_AUTH_SOCK`, `GFLOW_*` settings and common credential names such as `HF_TOKEN` and `AWS_SECRET_ACCESS_KEY`. **Other variables and command arguments can still contain secrets.** Check your environment before submitting.

Logs and the files used to track active jobs stay under the submitter’s `~/.local/share/gflow/leases/` by default. Use `gjob show <job_id>` for the log path and execution phase. Keep `XDG_DATA_HOME` stable and preserve that directory while jobs are active. Pending jobs need no local queue files.

## Manage access and resources

```bash
gctl members
gctl approve --admin alice
gctl revoke carol
gqueue -u all
gctl show-gpus
```

Only the owner manages the daemon and delegates admin access. Admins and the owner can approve members, change resource limits and request cancellation with `gcancel <job_id>`. Finish or cancel a member's active jobs before revoking access. Other users see only queue summaries. The CLI lets only the submitter inspect job details, edit jobs, attach or read logs.

The owner can set project labels and quotas in their config.

```toml
[projects]
known_projects = ["ml-research", "cv-team"]
require_project = true

[quota]
default_user = { max_running_jobs = 4, max_running_gpus = 2, max_queued_jobs = 50 }

[quota.projects]
cv-team = { max_running_gpus = 8 }
```

Jobs over a running limit stay queued with reason `Quota`. Submissions over the queue depth limit are rejected. See [configuration](./configuration) and the [gctl reference](../reference/gctl-reference).

```bash
gbatch --project ml-research python train.py
gqueue --project ml-research
gctl quota list
gctl set-gpus 0-3
gctl reserve list --active
```

## Restarts and disconnects

- The owner uses `gflowd down` and `gflowd up` to stop and resume scheduling. Running jobs continue. Each local runner reconnects to the original owner and queue. The scheduler restores GPU leases by UUID before dispatching new jobs.
- If your local `_runner` exits unexpectedly, running jobs can continue. Jobs show `Detached` after 15 seconds without contact. Pending and held jobs stay in the queue and cannot start while offline. Assigned jobs keep their GPU leases. Your next submission to the same queue automatically recovers your jobs. When `systemd-run --user` is available, `_runner` runs as a transient user service with `Restart=on-failure` and reconnects automatically after crashes. Otherwise (or to trigger recovery explicitly), rerun `gflowd join <owner>` as a member or `gflowd up --share` as the owner. Write operations (`gbatch`, `gcancel`, `gjob release`, `gjob update`) also wake `_runner` automatically, while `gflowd status` reports `Local runner` state without starting it.
- If a job's `_exec` supervisor also disappeared, the job can remain `Detached` after recovery. Confirm that **all descendants** have stopped before an admin runs `gctl reclaim <job_id>`. Reclaim requires a fresh idle NVML reading for every GPU and marks the job `Unknown` without an automatic retry.
- `gflowd leave` switches the local CLI back to personal mode. It preserves membership and jobs. Your existing runner keeps working with the original scheduler until those jobs settle. The owner must stop the shared daemon first. Join again to use the same queue.
- Shared protocol v4 uses bidirectional connections and requires matching versions. Before upgrading from an earlier shared protocol, finish or cancel all jobs and stop the shared scheduler. Run `uv tool upgrade runqd` in each account, then restart the scheduler.
- A host with `KillUserProcesses=yes` can terminate runners, jobs and the owner's scheduler when their login session ends. Keep the relevant sessions open on such systems.

## Trust model

This mode is for cooperating users on one Linux host. It authenticates both ends of a local Unix socket using kernel credentials. Shared mode disables TCP and the Web UI. An unavailable queue produces a connection error. The owner controls scheduling. Cancellation depends on the submitter's runner, and users with GPU access can still run programs outside the queue. Independent schedulers cannot coordinate their leases.

Personal mode executes commands as the daemon account. Anyone who can reach that HTTP API can submit commands. Avoid running a personal listener on a machine shared with untrusted accounts.
