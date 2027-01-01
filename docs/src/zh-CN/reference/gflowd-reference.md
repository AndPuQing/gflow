# gflowd 参考

`gflowd` 用于管理本地 gflow 守护进程。

## 用法

```bash
gflowd [options] [command]
gflowd completion <shell>
```

## 常见示例

```bash
# 交互式初始化配置
gflowd init

# 使用默认值无交互初始化
gflowd init --yes

# 启动守护进程
gflowd start

# 只使用部分 GPU，并启用随机分配策略
gflowd start --gpus 0,2 --gpu-allocation-strategy random

# 更快检测 GPU 占用变化
gflowd start --gpu-poll-interval-secs 3

# 安装可选的 systemd user service（开机自启 + 崩溃拉起）
gflowd service install

# 无停机热重载
gflowd reload

# 重启并更新 GPU 限制
gflowd restart --gpus 0-3

# 查看状态或停止守护进程
gflowd status
gflowd stop
```

## 全局选项

- `-c, --config <path>`：使用自定义配置文件
- `--cleanup`：清理配置文件
- `-v/-vv/-vvv/-vvvv`：提高守护进程日志级别
- `-q`：降低守护进程日志级别

## 子命令

### `gflowd init`

通过向导创建或更新配置文件。

```bash
gflowd init [--yes] [--force] [--advanced] [--gpus <indices>] [--host <host>] [--port <port>] [--timezone <tz>] [--gpu-allocation-strategy <strategy>] [--gpu-poll-interval-secs <seconds>]
```

选项：

- `--yes`：接受所有默认值，不进入交互
- `--force`：覆盖已存在的配置文件
- `--advanced`：配置通知等高级选项
- `--gpus <indices>`：限制调度器可见的 GPU，例如 `0,2` 或 `0-2`
- `--host <host>`：守护进程地址，默认 `localhost`
- `--port <port>`：守护进程端口，默认 `59000`
- `--timezone <tz>`：写入配置的时区，例如 `Asia/Shanghai` 或 `UTC`；传 `local` 表示保持未设置
- `--gpu-allocation-strategy <strategy>`：`topology`（默认）、`sequential` 或 `random`
- `--gpu-poll-interval-secs <seconds>`：每隔 N 秒轮询一次 NVML 检查 GPU 占用变化（默认 `10`，最小 `1`）

### `gflowd start`

个人模式下启动守护进程时，已安装 systemd user service 则走 systemd，
否则用 tmux，否则直接以独立进程方式启动。

```bash
gflowd start [--share] [--gpus <indices>] [--gpu-allocation-strategy <strategy>] [--gpu-poll-interval-secs <seconds>]
```

保留 `up` 作为 `start` 的别名。

### `gflowd reload`

个人模式支持无停机重载。共享模式会重启调度器，各用户的 `_runner` 会自动重连。

```bash
gflowd reload [--gpus <indices>] [--gpu-allocation-strategy <strategy>] [--gpu-poll-interval-secs <seconds>]
```

### `gflowd restart`

先停止，再重新启动守护进程。

```bash
gflowd restart [--gpus <indices>] [--gpu-allocation-strategy <strategy>] [--gpu-poll-interval-secs <seconds>]
```

适合可以接受完整重启的场景。

### `gflowd status`

显示守护进程是否在运行，以及当前托管方式（systemd user service、tmux 或
直接进程），并展示从运行中的守护进程获取的摘要（版本、PID、运行时长、
执行器、GPU 可用情况）。

```bash
gflowd status
```

共享模式下，`gflowd status` 通过本机 Unix socket 查询队列所有者的调度器。

以 systemd user service 方式托管时的示例：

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

停止守护进程。

```bash
gflowd stop
```

保留 `down` 作为 `stop` 的别名。

### `gflowd up --share`, `gflowd join <owner>`, `gflowd leave`

在 Linux 上，以普通账号启动[共享队列](../user-guide/multi-user)。其他用户分别安装 CLI 后，用所有者的账号名申请加入。请确保信任所有者，运行调度器的账号能读取提交环境，并向你的执行进程下发命令。所有者或管理员批准后即可提交作业。

```bash
gflowd up --share    # Bob
gflowd join bob      # Alice
gctl approve alice   # Bob
```

CLI 按主机记住选择。所有者之后可直接用 `gflowd up` 恢复共享调度。成员执行 `gflowd leave` 切回个人模式，保留已有作业和成员资格。所有者离开前需先运行 `gflowd down`。

### `gflowd service`

管理个人的 systemd 用户服务。

```bash
gflowd service install [--gpus <indices>] [--gpu-allocation-strategy <strategy>] [--gpu-poll-interval-secs <seconds>]
gflowd service uninstall
```

`install` 会写入 `~/.config/systemd/user/gflowd.service`、重载 systemd 并执行 `enable --now`。它需要 systemd 用户管理器。没有用户管理器时，可用 `gflowd start` 通过 tmux 或直接进程启动。

### `gflowd completion <shell>`

生成 shell 自动补全脚本。

```bash
gflowd completion bash
gflowd completion zsh
gflowd completion fish
```

## 说明

- `--gpus` 控制调度器为新任务分配哪些 GPU。
- `--gpu-allocation-strategy` 可选 `topology`（默认）、`sequential` 或 `random`。
- `--gpu-poll-interval-secs` 控制检测非 gflow GPU 占用变化的速度。
- `start`、`reload`、`restart` 三个子命令都支持相同的 GPU 相关覆盖参数。
- 在直接进程托管模式（无 systemd、无 tmux）下，daemon 会在运行时目录对
  `gflowd.lock` 持有排他 `flock`。该锁既是互斥信号（重复 `up` 会被拒绝），
  也是崩溃安全的存活信号：daemon 退出时锁会自动释放，因此 `status` 不会误报
  残留实例。锁文件同时记录 daemon 身份（`pid` + `pgid` + 进程启动时间）；
  `down`/`restart` 在发信号前会校验身份，从而绝不会对已被复用的 PID 误发
  SIGTERM/SIGKILL。这取代了旧的纯 PID `gflowd.pid`，后者不再写入或读取。

## 另见

- [配置](../user-guide/configuration)
- [GPU 管理](../user-guide/gpu-management)
- [快速参考](./quick-reference)
