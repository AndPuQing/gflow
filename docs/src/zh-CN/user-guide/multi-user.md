# 多人共用 Linux 工作站

使用同一批 GPU 的成员应加入同一个队列。每个人在自己的 Linux 账号下安装 CLI，队列所有者需要能用 NVML 查询 GPU。整个过程无需 root、系统服务或共用账号。

**只加入你信任的队列。** 运行 `gflowd` 的 Linux 账号能读取已保存的提交内容。你的 `_runner` 在线时，该账号还能让它以你的身份运行命令。通过 `gctl approve --admin` 授权的管理员可以管理队列，这一角色本身没有读取所有者文件或修改他人命令的权限。

## 建立队列

Bob 和 Alice 分别执行 `uv tool install runqd`。默认执行器还需要 tmux。若已运行个人调度器，先等任务结束，再运行 `gflowd down`。如需为共享队列开启 systemd 自启与崩溃拉起，可执行 `gflowd service install --share`（或先用 `gflowd service uninstall` 关闭个人服务自启）。个人队列和共享队列分别保存历史记录。

```bash
# Bob 启动共享调度器
gflowd up --share

# Alice 申请加入
gflowd join bob

# Bob 批准 Alice
gctl approve alice
```

批准后 Alice 可以直接提交，无需重新登录或再次加入。Bob 也可以先批准 Alice，再让她加入。CLI 会记住本机选择的队列，可用 `gflowd status` 查看。

## 提交任务

激活训练环境，进入项目目录，照常执行以下命令。

```bash
gbatch -g 1 python train.py
gqueue
gjob log @
gjob attach @
```

`gbatch` 直接向 `gflowd` 提交任务。调度器保存成功后，`gbatch` 在提交者账号下唤醒 `_runner`。同一账号在同一队列的所有任务共用这个进程和一条双向连接。调度器分配好资源后直接推送任务，取消请求和执行结果也走这条连接。所有任务结算后，`_runner` 空闲 30 秒会自动退出。查看队列、日志和连接 tmux 都不会启动它。

`_runner` 每 5 秒发一次心跳，确认连接和运行中的任务仍然存活。正常心跳不会扫描排队任务或触发调度。调度器单独通过 NVML 定期检查 GPU，发现队列外的程序释放了资源就会重新调度。

拿到资源的任务才会启动独立的 `_exec` 跟踪进程树。子进程退出会触发 Linux 的 `SIGCHLD` 信号。取消和完成通过 `inotify` 监听本地状态文件的变化，调度器重启后仍可核对结果。默认每个运行中的任务使用单独的 tmux 会话。如需直接运行，可在自己的配置文件中将 `[executor]` 下的 `type` 设为 `"process"`，此时无法 attach。另一个选项 `gbatch --shared` 用于让多个任务共享 GPU 显存。

## 任务保存在哪里

所有者的 `gflowd` 把命令、参数、工作目录和调度配置保存在权限为 `0600` 的 MessagePack 状态文件中。按路径提交的脚本需要在任务启动时仍能由提交者读取。通过 `gbatch -` 输入的脚本内容会保存在队列中。任务排队或挂起时，提交者可以用 `gjob update` 修改命令、参数、Conda 环境或重试次数。

同一批任务共用一份提交时的环境快照，自动重试也用这份快照。整批任务及重试结束后，调度器删除快照，保留任务历史。手动执行 `gjob redo` 会重新采集当前终端的环境。CLI 会过滤 `TMUX`、`SSH_AUTH_SOCK` 等会话变量、`GFLOW_*` 配置，以及 `HF_TOKEN`、`AWS_SECRET_ACCESS_KEY` 等常见凭据变量。**其他变量和命令参数仍可能包含敏感信息。** 请在提交前检查。

日志和运行中的任务跟踪文件默认位于提交者的 `~/.local/share/gflow/leases/`，排队任务无需在本地保存副本。用 `gjob show <job_id>` 查看日志路径和执行阶段。请保持 `XDG_DATA_HOME` 不变，避免在任务运行期间清理此目录。

## 管理成员和资源

```bash
gctl members
gctl approve --admin alice
gctl revoke carol
gqueue -u all
gctl show-gpus
```

只有所有者可以管理守护进程和授予管理员权限。所有者和管理员可以批准普通成员、调整资源限制、用 `gcancel <job_id>` 请求取消其他成员的任务。撤销成员资格前，先等该成员的任务结束或取消任务。其他人只能看到队列摘要。CLI 只允许提交者查看详情、修改任务、连接 tmux 和读取日志。

所有者可以在自己的配置中设置项目标签和配额。

```toml
[projects]
known_projects = ["ml-research", "cv-team"]
require_project = true

[quota]
default_user = { max_running_jobs = 4, max_running_gpus = 2, max_queued_jobs = 50 }

[quota.projects]
cv-team = { max_running_gpus = 8 }
```

超过运行配额的任务会继续排队，原因显示为 `Quota`。超过排队上限时会拒绝新提交。详见[配置](./configuration)和 [gctl 参考](../reference/gctl-reference)。

```bash
gbatch --project ml-research python train.py
gqueue --project ml-research
gctl quota list
gctl set-gpus 0-3
gctl reserve list --active
```

## 重启和失联

- 所有者用 `gflowd down` 暂停调度，用 `gflowd up` 恢复。运行中的任务继续执行，后台进程会自动重连到原账号和原队列。调度器先按 UUID 恢复 GPU 租约，再派发新任务。
- 如果本地 `_runner` 意外退出，已启动的任务可以继续运行。失联超过 15 秒后，任务显示 `Detached`。排队和挂起的任务保留，离线时不会启动，已分配的 GPU 继续保留。下次向同一队列提交任务时会自动恢复之前的任务。当系统支持 `systemd-run --user` 时，`_runner` 会作为瞬态用户服务运行（`Restart=on-failure`），异常退出后自动拉起并恢复对账。否则（或需要显式触发恢复时），成员重新执行 `gflowd join <owner>`、所有者执行 `gflowd up --share` 即可幂等恢复本地执行连接。写操作（`gbatch`、`gcancel`、`gjob release`、`gjob update`）也会自动唤醒 `_runner`；`gflowd status` 会以只读方式显示 `Local runner` 状态，不会拉起它。
- 如果跟踪某个任务的 `_exec` 也已丢失，恢复后该任务仍可能显示 `Detached`。请先确认该任务的**所有子进程**均已退出，再由管理员执行 `gctl reclaim <job_id>`。只有 NVML 确认每张卡都空闲时才能回收，任务会标为 `Unknown`，不会自动重试。
- `gflowd leave` 让本机 CLI 切回个人模式，保留成员资格和已有任务。已有的 `_runner` 仍会连接原调度器，直到任务结算。所有者需先停止共享调度器。再次加入即可使用原队列。
- 共享协议 v4 使用双向连接，不支持与旧版混用。从旧版共享协议升级前，请先完成或取消所有任务，停止共享调度器，各账号分别运行 `uv tool upgrade runqd`，再由所有者启动调度器。
- 若主机启用了 `KillUserProcesses=yes`，退出登录时系统可能终止 `_runner`、训练任务或所有者的调度器。此类主机上请保持相关会话在线。

## 适用范围

共享模式适合同一台 Linux 工作站上相互协作的用户。双方通过 Unix socket 的内核凭据确认身份。共享模式关闭 TCP 和 Web UI，连接失败会直接报错。所有者控制调度，跨账号取消依赖提交者的 `_runner` 配合。有 GPU 使用权限的用户仍能绕开队列运行程序，多个独立调度器之间也不会同步租约。

个人模式以守护进程的账号运行命令。任何能连接该 HTTP API 的用户都能提交命令。与不受信任的账号共用机器时，请避免开启个人模式的监听端口。
