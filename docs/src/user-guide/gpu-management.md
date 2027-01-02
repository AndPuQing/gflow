# GPU Management

gflow detects NVIDIA GPUs (via NVML) and allocates them to jobs by setting `CUDA_VISIBLE_DEVICES`.

## Quick Start

```bash
# Start the daemon (if not already running)
gflowd up

# See availability + current allocations
ginfo

# Submit a GPU job
gbatch --gpus 1 python train.py

# Track jobs and allocations
gqueue -s Running,Queued -f JOBID,NAME,ST,NODES,NODELIST(REASON)
```

## Inspect GPUs

```bash
ginfo
```

Example output:
```
PARTITION  GPUS  NODES  STATE      JOB(REASON)
gpu        1     1      idle
gpu        1     0      allocated  5 (train-resnet)
```

- `NODES` shows the physical GPU indices.
- If a GPU is busy but not allocated by gflow, it may appear with a reason (when available).

Non-gflow GPU usage:
- If NVML reports running compute processes on a GPU, gflow treats it as unavailable (often shown as `Unmanaged`) and will not allocate it.
- gflow does not preempt/kill non-gflow processes; jobs wait until the GPU becomes idle.

If you need per-GPU restriction status (allowed vs restricted):

```bash
gctl show-gpus
```

### Requirements

- NVIDIA GPU(s) + driver
- NVML library available (`libnvidia-ml.so`)

Quick check:

```bash
nvidia-smi
gflowd up
ginfo
```

On systems without GPUs, gflow still works; only GPU allocation is unavailable.

## Request GPUs

```bash
gbatch --gpus 1 python train.py
gbatch --gpus 2 python multi_gpu_train.py
```

When a job starts, gflow assigns **physical GPU indices** and exports them via `CUDA_VISIBLE_DEVICES` (which frameworks typically renumber starting from `0`).

To see allocated GPU IDs:

```bash
gqueue -s Running -f JOBID,NAME,ST,NODES,NODELIST(REASON)
gjob show <job_id>
```

### Backfill

Suppose a four-GPU job is first in line, three GPUs are idle and the fourth
is running a job with 20 minutes left on its time limit. A lower-ranked job
with a ten-minute limit can use an idle GPU now.

```bash
gbatch -g 1 --time 00:10:00 python evaluate.py
```

A 30-minute job or one without a limit waits if it would delay the four-GPU
job. `gqueue` shows `May delay #42` when job 42 is being protected. Use a realistic
`--time` because gflow enforces the limit. When the scheduler needs a GPU
held by a job without a time limit, it starts saving free GPUs after a
[configurable grace period](configuration.md#multi-gpu-backfill).

Each scheduling pass protects at most one eligible multi-GPU job in the
existing queue order. The estimate uses running jobs' start times and limits.
A priority change, an early finish, a delayed exit or external GPU use can
change the actual start time. Jobs keep their GPUs until the normal release
and availability checks pass.

The scheduler checks each new GPU job and the protected job against other
users' `gctl reserve` bookings for the entire projected run. Jobs can finish
exactly when a booking starts, or use other GPUs if enough capacity remains.
Jobs without a time limit have no assumed end. Creating a booking does not
interrupt jobs that are already running.

### Shared GPU Mode

Use shared mode when you want multiple jobs to co-locate on one physical GPU.

```bash
gbatch --gpus 1 --shared --gpu-memory 20G python train.py
```

- `--shared` jobs only share with other `--shared` jobs.
- `--shared` requires a per-GPU VRAM limit via `--gpu-memory` (alias: `--max-gpu-mem`).
- `--memory` (`--max-mem`) is still host RAM, not GPU VRAM.

### Optional NVIDIA Launch Thresholds

```toml
[daemon.gpu_admission]
max_utilization_percent = 50
max_memory_used_percent = 60
```

Set both limits to integers between 1 and 100. The daemon checks device-wide
utilization and used VRAM before selecting GPUs and again before each launch.
Both readings must be strictly below their limits on every assigned GPU.
Unavailable measurements keep GPU jobs queued for a later poll. The thresholds
apply only to launches. Shared GPU jobs also need enough declared VRAM.

### GPU Visibility

```bash
#!/bin/bash
# GFLOW --gpus 2

echo "CUDA_VISIBLE_DEVICES=$CUDA_VISIBLE_DEVICES"
python train.py
```

## Restrict Which GPUs gflow Uses

Limit which physical GPUs the scheduler is allowed to allocate (affects new allocations only):

```bash
gctl set-gpus 0,2
gctl show-gpus

# Or via daemon CLI flag (overrides config)
gflowd restart --gpus 0-3
```

See also: [Configuration -> GPU Selection](./configuration#gpu-selection).

## Choose GPU Allocation Strategy

The default `topology` strategy picks a well-connected set of available GPUs. For example, suppose GPU 0 is busy, GPUs 1 and 2 span NUMA nodes, and GPUs 2 and 3 share a PCIe switch. Then `gbatch -g 2 python train.py` gets GPUs 2 and 3.

At startup, `gflowd` queries NVML for bidirectional NVLink support and, on Linux, PCIe and NUMA distances. After applying device restrictions, reservations, occupancy and memory limits, the scheduler compares all pairs in each group. It minimizes unknown paths first, then cross-NUMA paths, then progressively favors closer PCIe connections and NVLink. Jobs never wait for a better topology.

When placements are equally good for the current job, the scheduler tries to keep well-connected GPUs together for later jobs. For example, if GPUs 0 and 1 share a NUMA node and GPU 2's only local peer is busy, a single-GPU job takes GPU 2. A two-GPU job can then run on GPUs 0 and 1.

For a tie, including single-GPU requests, `--shared` jobs reuse compatible GPUs with enough free VRAM first. The scheduler then preserves as many links between eligible idle GPUs as possible, starting with NVLink and working down to slower connections. Lower indices break remaining ties. If topology data is unavailable, only the sharing and index preferences apply.

With up to 16 eligible GPUs, the scheduler searches for the best group across all combinations. On larger sets it starts with the closest pair and adds the GPU with the best connections to the group at each step. Topology estimates communication distance. Actual throughput also depends on bandwidth and the training framework.

Explicit `sequential` (lowest indices first) and `random` (shuffled indices) settings still apply. To enable topology selection in an existing config, set the following option.

```toml
[daemon]
gpu_allocation_strategy = "topology"
```

You can override the config when starting the daemon.

```bash
gflowd up --gpu-allocation-strategy topology
```

## Troubleshooting

### Job not getting GPU

```bash
ginfo
gqueue -j <job_id> -f JOBID,ST,NODES,NODELIST(REASON)
gctl show-gpus
```

### Job sees wrong GPUs

```bash
echo "CUDA_VISIBLE_DEVICES=$CUDA_VISIBLE_DEVICES"
gqueue -f JOBID,NODELIST(REASON)
```

### Out of memory

```bash
nvidia-smi --query-gpu=memory.free,memory.used --format=csv
```

If shared jobs fail with OOM, verify `--gpu-memory` is set and sized appropriately for each job.

## See Also

- [Job Submission](./job-submission) - Complete job submission guide
- [Job Dependencies](./job-dependencies) - Workflow management
- [Time Limits](./time-limits) - Job timeout management
- [Quick Reference](../reference/quick-reference) - Command cheat sheet
