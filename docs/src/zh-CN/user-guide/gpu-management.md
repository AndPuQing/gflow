# GPU 管理

gflow 会检测 NVIDIA GPU（通过 NVML），并通过设置 `CUDA_VISIBLE_DEVICES` 将 GPU 分配给任务。

## 快速开始

```bash
# 启动守护进程（如未运行）
gflowd up

# 查看可用性与当前分配
ginfo

# 提交 GPU 任务
gbatch --gpus 1 python train.py

# 跟踪任务与分配
gqueue -s Running,Queued -f JOBID,NAME,ST,NODES,NODELIST(REASON)
```

## 查看 GPU

```bash
ginfo
```

示例输出：
```
PARTITION  GPUS  NODES  STATE      JOB(REASON)
gpu        1     1      idle
gpu        1     0      allocated  5 (train-resnet)
```

- `NODES` 为物理 GPU 索引。
- 若 GPU 被占用但不是由 gflow 分配，可能会以“原因”的形式显示（如可获取）。

非 gflow 占用：
- 如果 NVML 检测到某张 GPU 上有运行中的计算进程，gflow 会将其视为不可用（常显示为 `Unmanaged`），不会去分配这张卡。
- gflow 不会抢占/终止非 gflow 进程；任务只会等待 GPU 变为空闲后再运行。

如需查看每张 GPU 是否被限制（allowed vs restricted）：

```bash
gctl show-gpus
```

### 依赖条件

- NVIDIA GPU + 驱动
- NVML 库可用（`libnvidia-ml.so`）

快速检查：

```bash
nvidia-smi
gflowd up
ginfo
```

无 GPU 的机器也可以正常使用 gflow；仅 GPU 分配不可用。

## 请求 GPU

```bash
gbatch --gpus 1 python train.py
gbatch --gpus 2 python multi_gpu_train.py
```

任务启动时，gflow 会分配**物理 GPU 索引**并导出到 `CUDA_VISIBLE_DEVICES`（多数框架会从 `0` 开始重新编号）。

查看某个任务实际分到的 GPU：

```bash
gqueue -s Running -f JOBID,NAME,ST,NODES,NODELIST(REASON)
gjob show <job_id>
```

### Backfill

假设排在最前的任务需要 4 张 GPU，现在有 3 张空闲，最后一张卡上的任务距离时限还有 20 分钟。
排在后面的任务如果只需要 10 分钟，就能先借一张空卡运行。

```bash
gbatch -g 1 --time 00:10:00 python evaluate.py
```

如果申请 30 分钟或未设置时限，且启动后可能耽误四卡任务，就会继续排队。
`gqueue` 显示的 `May delay #42` 表示正在为任务 42 留出资源。请按实际需要填写 `--time`，超时会终止任务。
如果必须等待没有时限的任务释放 GPU，调度器会在[可配置的宽限期](configuration.md#backfill)过后逐张留卡。

每轮调度按现有队列顺序，最多保护一个符合条件的多卡任务。
预计空档由运行中任务的启动时间和时限推算。优先级变化、提前完成、退出耗时或外部占卡都会影响实际启动时间。
GPU 仍需正常释放并通过可用性检查后才能重新分配。

调度器会检查每个新启动的 GPU 任务和受保护队首的整个预计运行区间，避开其他用户通过 `gctl reserve` 预约的卡号或数量。
任务可以恰好在预约开始时结束，也可以改用其他空闲卡。未设置时限的任务按没有结束时间处理。
新建预约不会中断已经运行的任务。

### GPU 共享模式

当你希望多个任务共用同一张物理 GPU 时，可使用共享模式。

```bash
gbatch --gpus 1 --shared --gpu-memory 20G python train.py
```

- `--shared` 任务只会和其他 `--shared` 任务共享。
- `--shared` 必须配合每卡显存上限 `--gpu-memory`（别名：`--max-gpu-mem`）。
- `--memory`（`--max-mem`）仍然表示主机内存，不是 GPU 显存。

### 可选的 NVIDIA GPU 启动阈值

在 `gflow.toml` 中添加下列配置即可启用检查。两个阈值都必须是 1 到 100 之间的整数。

```toml
[daemon.gpu_admission]
max_utilization_percent = 50
max_memory_used_percent = 60
```

`gflowd` 在选卡前采集整张卡的利用率和已用显存比例，并在调用执行器前逐张复检已分配的 GPU。每张卡的两项读数都必须严格低于对应阈值。读数达到阈值或无法获取时，该卡无法通过检查。

例如，一个任务申请两张卡。如果其中一张卡在启动前复检时达到阈值，调度器会释放两张卡的本轮分配，让原任务回到队列并显示 `GPU load limit`。后续调度会重新选卡。预分配期间，任务可能短暂显示为 `Running`，此时任务进程尚未启动。

阈值只在启动时生效。共享任务还需满足各卡的显存请求。

### GPU 可见性

```bash
#!/bin/bash
# GFLOW --gpus 2

echo "CUDA_VISIBLE_DEVICES=$CUDA_VISIBLE_DEVICES"
python train.py
```

## 限制 gflow 可用 GPU

限制调度器允许分配的物理 GPU（只影响新的分配）：

```bash
gctl set-gpus 0,2
gctl show-gpus

# 或使用守护进程 CLI 参数（覆盖配置文件）
gflowd restart --gpus 0-3
```

另见：[配置 -> GPU 选择](./configuration#gpu-选择)。

## 选择 GPU 分配策略

默认的 `topology` 策略会在可用的 GPU 中选择连接紧密的一组。提交命令保持不变。例如，GPU 0 已占用，GPU 1 和 GPU 2 跨 NUMA 节点，GPU 2 和 GPU 3 共享 PCIe 交换机时，`gbatch -g 2 python train.py` 会得到 GPU 2 和 GPU 3。

`gflowd` 启动时通过 NVML 查询双向 NVLink 支持，在 Linux 上还会查询 PCIe 和 NUMA 拓扑。调度器先检查 GPU 范围、预约、占用和显存限制，再比较组内所有卡对。它优先减少未知连接和跨 NUMA 连接，再依次偏好更近的 PCIe 路径和 NVLink。任务不会为了等待更近的卡而额外排队。

如果几种分配方式对当前任务的通信效果相同，调度器会尽量为后续任务保留连接紧密的空闲卡组。例如，GPU 0、1 在同一个 NUMA 节点，另一个节点的 GPU 2 空闲、GPU 3 正忙。单卡任务会先用 GPU 2，接下来的双卡任务就能用 GPU 0、1。

单卡任务和通信条件相同的多卡任务都遵循这套规则。提交 `--shared` 任务时，优先复用显存足够、允许共享的在用卡。接着，调度器会尽量保留候选空闲卡之间的高速连接，先比较能保留多少条 NVLink，再依次比较较慢的连接。仍然并列时优先选低编号。缺少拓扑数据时，只应用共享和编号偏好。

候选卡不超过 16 张时，调度器比较所有可行组合。超过 16 张时，先选连接最近的一对，再逐张加入与已选卡连接最好的 GPU。拓扑只能估计通信距离，实际吞吐还取决于硬件带宽和训练框架。

已有配置若显式指定了 `sequential`（低编号优先）或 `random`（随机顺序），会保留该策略。可以在调度器配置中改用拓扑选卡。

```toml
[daemon]
gpu_allocation_strategy = "topology"
```

也可以在启动时覆盖配置。

```bash
gflowd up --gpu-allocation-strategy topology
```

## 故障排除

### 任务拿不到 GPU

```bash
ginfo
gqueue -j <job_id> -f JOBID,ST,NODES,NODELIST(REASON)
gctl show-gpus
```

### 任务看到错误的 GPU

```bash
echo "CUDA_VISIBLE_DEVICES=$CUDA_VISIBLE_DEVICES"
gqueue -f JOBID,NODELIST(REASON)
```

### 显存不足

```bash
nvidia-smi --query-gpu=memory.free,memory.used --format=csv
```

若共享任务出现显存 OOM，请优先检查 `--gpu-memory` 是否已设置且数值是否合理。

## 另见

- [任务提交](./job-submission) - 完整的任务提交指南
- [任务依赖](./job-dependencies) - 工作流管理
- [时间限制](./time-limits) - 任务超时管理
- [快速参考](../reference/quick-reference) - 命令速查表
