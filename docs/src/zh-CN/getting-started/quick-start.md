# 快速入门

用下面几条命令跑通 gflow 的最小流程。

如果已有你信任的[共享队列](../user-guide/multi-user)，请运行 `gflowd join <所有者账号>`。获批后直接使用 `gqueue` 和 `gbatch`，跳过以下个人调度器的初始化和启动步骤。

::: tip 开始前
先确认 `tmux` 已安装。没有的话，先看[安装](./installation)。
:::

## 可选：初始化配置

生成默认配置：

```shell
gflowd init
```

## 第 1 步：启动调度器

启动守护进程：

```shell
gflowd start
```

::: tip
`gflowd start` 会按 已安装 systemd service → 瞬态 `systemd-run --user` 服务（自动崩溃拉起）→ 直接进程（`flock`）的顺序
自动选择托管方式，无需关心 daemon 由谁托管。
:::

::: warning
如果 `gflowd start` 失败，先检查 `logs/daemon.out.log`（或先用 `gflowd service install`
安装 systemd user service）。
:::

检查状态：

```shell
gflowd status
```

从另一个终端验证：

```shell
ginfo
```

## 第 2 步：提交任务

```shell
gbatch echo 'Hello from gflow!'
```

## 第 3 步：查看队列与日志

```shell
gqueue
```

查看日志：

```shell
gjob log <job_id>
```

::: info
通常先用 `gqueue` 找到任务编号。
:::

## 第 4 步：停止调度器

```shell
gflowd stop
```

## 接下来

- [提交任务](../user-guide/job-submission)
- [时间限制](../user-guide/time-limits)
- [任务依赖](../user-guide/job-dependencies)
- [GPU 管理](../user-guide/gpu-management)
- [配置](../user-guide/configuration)
- [多用户使用](../user-guide/multi-user)
- [命令速查](../reference/quick-reference)
