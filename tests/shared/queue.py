"""Three-account integration test. Run via tests/shared/run.sh."""
import json
import os
import pwd
import re
import signal
import subprocess
import sys
import time
from pathlib import Path

if not Path("/etc/gflow-test-container").is_file() or os.geteuid() != 0:
    sys.exit("Run tests/shared/run.sh to create an isolated test container.")
KIT = Path("/kit")
ACCOUNTS = {name: pwd.getpwnam(name) for name in ("alice", "bob", "carol")}
ALICE, BOB, CAROL = (Path(user.pw_dir) for user in ACCOUNTS.values())
ALICE_DATA = ALICE / ".local" / "data dir '$HOME' #{pane_id} %Y"
ALICE_LEASES = ALICE_DATA / "gflow/leases"
GPU = BOB / "test-nvml"
SAMPLES = BOB / "samples"


def cli(name, *args, denied=False, stdin=None, **variables):
    account = ACCOUNTS[name]
    home = Path(account.pw_dir)

    def as_user():
        os.setgroups([])
        os.setgid(account.pw_gid)
        os.setuid(account.pw_uid)
        os.umask(0o077)
        home.mkdir(mode=0o700, exist_ok=True)
        os.chdir(home)

    env = dict(HOME=str(home), USER=name, LOGNAME=name, SHELL="/bin/bash",
               PATH=f"{home}/.local/bin:{os.environ['PATH']}", LANG="C.UTF-8",
               TOKIO_WORKER_THREADS="2", TERM="xterm-256color")
    if name == "alice":
        env["XDG_DATA_HOME"] = str(ALICE_DATA)
    if name == "bob" and args[0] == "gflowd":
        env["TEST_NVML_STATE"] = str(GPU)
        env["TEST_NVML_CALLS"] = str(SAMPLES)
        env["LD_LIBRARY_PATH"] = str(KIT)
    env.update(variables)
    result = subprocess.run(args, preexec_fn=as_user, env=env, text=True, input=stdin, timeout=30,
                            stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    assert (result.returncode != 0) == denied, (name, args, result.stdout)
    return result.stdout


def wait(predicate, description, timeout=10):
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        if predicate():
            return
        time.sleep(0.1)
    raise AssertionError(description)


def jobs():
    data = cli("bob", "gqueue", "-u", "all", "-a", "--output", "json")
    return {job["id"]: job for job in json.loads(data)["jobs"]}


def expect(job, status):
    wait(lambda: jobs()[job]["state"] == status, f"job {job} -> {status}")


def pids(name, role, job=None):
    found = []
    account = ACCOUNTS[name]
    for proc in Path("/proc").glob("[0-9]*"):
        try:
            if proc.stat().st_uid != account.pw_uid:
                continue
            args = (proc / "cmdline").read_bytes().split(b"\0")
            if role.encode() in args and (job is None or any(
                    Path(os.fsdecode(a)).name.startswith(f"{job}-") for a in args)):
                found.append(int(proc.name))
        except (FileNotFoundError, ProcessLookupError):
            pass
    return found


def pid(name, role, job=None):
    found = pids(name, role, job)
    assert len(found) == 1, (name, role, job, found)
    return found[0]


def alive(pid):
    try:
        return Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()[0] != "Z"
    except FileNotFoundError:
        return False


def switches(pid):
    status = Path(f"/proc/{pid}/status").read_text()
    return int(re.search(r"^voluntary_ctxt_switches:\s+(\d+)", status, re.M)[1])


def main():
    for user in ACCOUNTS.values():
        home = Path(user.pw_dir)
        if user.pw_uid == 0 or any((home / d).exists() for d in [".config/gflow", ".local"]):
            sys.exit(f"Expected a fresh test account for {user.pw_name}")
    for name in ACCOUNTS:
        cli(name, str(KIT / "uv"), "tool", "install", "--offline", "--no-index",
            "--find-links", str(KIT), "--python", sys.executable, "runqd")
    cli("bob", "gflowd", "up", "--share", "--gpu-poll-interval-secs", "1")
    assert "1 total" in cli("bob", "gflowd", "status")
    cli("bob", "gflowd", "leave", denied=True)
    joined = cli("alice", "gflowd", "join", "bob")
    assert "approve alice" in joined and "Trusting bob" in joined
    assert "403" in cli("alice", "gbatch", "echo", "no", denied=True)
    assert "Pending" in cli("bob", "gctl", "members")
    cli("bob", "gctl", "approve", "alice")
    cli("bob", "gctl", "approve", "carol")
    cli("carol", "gflowd", "join", "bob")
    cli("carol", "gctl", "approve", "carol", "--admin", denied=True)
    cli("carol", "gflowd", "down", denied=True)
    print("PASS separate uv installs, membership, owner-only daemon lifecycle")

    # A worker escapes the pane's process group and ignores SIGTERM.
    payload = """
import os, signal, sys, time
from pathlib import Path
assert "GFLOW_LOG_PATH" not in os.environ and "EXAMPLE_TOKEN" not in os.environ
print(os.getuid(), os.environ["USER"], os.environ["CUDA_VISIBLE_DEVICES"],
      os.environ["CONDA_PREFIX"], sys.argv[1], flush=True)
with open('starts','a') as f:
    print(os.getpid(),file=f)
if not os.fork():
    os.setsid()
    signal.signal(signal.SIGTERM, signal.SIG_IGN)
    if os.fork(): os._exit(0)
    Path('worker').write_text(str(os.getpid()))
    time.sleep(100)
    os._exit(0)
time.sleep(100)
"""
    marker = "private arg $HOME #{pane_id}"
    cli("alice", "gbatch", "-g", "1", sys.executable, "-c", payload, marker,
        USER="carol", CONDA_PREFIX="/private/env", EXAMPLE_TOKEN="do-not-send")
    wait(lambda: (ALICE / "worker").exists(), "job not started")
    assert (ALICE / "worker").stat().st_uid == ACCOUNTS["alice"].pw_uid
    training = int((ALICE / "starts").read_text())
    worker = int((ALICE / "worker").read_text())
    supervisor = pid("alice", "--supervise", 1)
    wait(lambda: f"PPid:\t{supervisor}\n" in Path(f"/proc/{worker}/status").read_text(),
         "orphan was not adopted by its job supervisor")
    assert jobs()[1]["user"] == "alice"
    log_stat = next(ALICE_LEASES.glob("*/1-*.log")).stat()
    assert log_stat.st_uid == ACCOUNTS["alice"].pw_uid
    assert log_stat.st_mode & 0o777 == 0o600
    log = cli("alice", "gjob", "log", "@", USER="carol")
    assert f"{ACCOUNTS['alice'].pw_uid} alice GPU-test /private/env {marker}" in log, log
    details = cli("alice", "gjob", "show", "1")
    label = re.search(r"TmuxSocket=(\S+)", details)[1]
    assert marker in cli("alice", "tmux", "-L", label, "capture-pane", "-pt", "main")
    # Exercise attach in an actual terminal, including the @ shorthand.
    cli("alice", sys.executable, "-c", """
import os, subprocess, sys, time
child, fd = os.forkpty()
if not child:
    os.execlp("gjob", "gjob", "attach", "@")
tmux = ["tmux", "-L", sys.argv[1]]
for _ in range(50):
    if subprocess.check_output(tmux + ["list-clients"]).strip():
        subprocess.check_call(tmux + ["detach-client", "-s", "main"])
        assert os.waitpid(child, 0)[1] == 0
        break
    if os.waitpid(child, os.WNOHANG)[0]:
        raise AssertionError(os.read(fd, 4096))
    time.sleep(0.1)
else:
    raise AssertionError("attach did not connect")
""", label)
    db = next((BOB / ".local/share/gflow/shared").glob("*/state.msgpack"))
    assert db.stat().st_mode & 0o777 == 0o600
    state = db.read_bytes()
    for field in (marker, str(ALICE), "time.sleep", "environments"):
        assert field.encode() in state, field
    assert b"do-not-send" not in state
    assert marker not in cli("carol", "gqueue", "-u", "all", "--output", "json")
    for args in [("gjob", "log", "1"), ("gjob", "attach", "1"),
                 ("gcancel", "1"), ("gjob", "show", "1")]:
        assert "403" in cli("carol", *args, denied=True)
    cli("alice", "gcancel", "--finish", "1", denied=True)
    cli("bob", "gctl", "revoke", "alice", denied=True)
    cli("bob", "gjob", "log", "1", denied=True)
    cli("bob", "gctl", "reclaim", "1", denied=True)
    cli("bob", "gctl", "approve", "--admin", "carol")
    cli("carol", "gjob", "show", "1", denied=True)
    cli("carol", "gjob", "update", "1", "--command", "false", denied=True)
    cli("bob", "gctl", "approve", "carol")
    print("PASS trusted scheduler stores payloads, UID, PTY, logs and role checks")

    cli("carol", "gbatch", "-g", "1", "touch", "second")
    expect(2, "Queued")
    cli("carol", "gjob", "hold", "2")
    expect(2, "Hold")
    assert "(Held)" in cli("carol", "gqueue", "-g", "-j", "2")
    cli("bob", "gjob", "update", "2", "--command", "false", denied=True)
    cli("carol", "gjob", "update", "2", "--command", "touch replaced")
    assert not list((CAROL / ".local/share/gflow/leases").rglob("*.*"))
    cli("carol", "gjob", "update", "2", "--priority", "42")
    cli("carol", "gjob", "release", "2")
    expect(2, "Queued")
    os.kill(pid("bob", "--share-internal"), signal.SIGKILL)
    cli("alice", "gqueue", denied=True)
    cli("bob", "gflowd", "up", "--gpu-poll-interval-secs", "1")
    time.sleep(1)
    assert alive(training) and alive(worker)
    assert len((ALICE / "starts").read_text().splitlines()) == 1
    assert not (CAROL / "replaced").exists()
    recovered = cli("carol", "gjob", "show", "2")
    assert "State=Queued" in recovered and "Priority=42" in recovered, recovered
    print("PASS SIGKILL recovery keeps the lease and does not execute twice")

    GPU.write_text("busy")
    cli("alice", "gcancel", "1")
    expect(1, "Cancelled")
    assert not alive(worker) and not alive(training)
    assert not (CAROL / "replaced").exists()
    GPU.write_text("error")
    time.sleep(1.3)
    assert not (CAROL / "replaced").exists()
    GPU.write_text("idle")
    expect(2, "Finished")
    assert (CAROL / "replaced").exists() and not (CAROL / "second").exists()
    print("PASS cancellation reaps orphan workers, busy/error NVML blocks allocation")

    cli("alice", "gbatch", "-g", "1", "/bin/sh", "-c", "echo $$ > started; exec sleep 100")
    wait(lambda: (ALICE / "started").exists(), "detachment job")
    detached = int((ALICE / "started").read_text())
    os.kill(pid("alice", "--supervise", 3), signal.SIGKILL)
    cli("carol", "gbatch", "-g", "1", "touch", "next")
    os.kill(pid("carol", "_runner"), signal.SIGKILL)
    wait(lambda: "Detached" in cli("alice", "gjob", "show", "3"), "detached", 22)
    assert jobs()[3]["reason"] == "Detached"
    wait(lambda: jobs()[4]["reason"] == "Detached", "offline runner", 5)
    assert "(Runner offline)" in cli("carol", "gqueue", "-j", "4")
    assert not pids("carol", "_runner")
    assert jobs()[4]["state"] == "Queued" and not (CAROL / "next").exists()
    assert not pids("carol", "--supervise")
    GPU.write_text("busy")
    cli("bob", "gctl", "reclaim", "3", denied=True)
    socket = re.search(r"TmuxSocket=(\S+)", cli("alice", "gjob", "show", "3"))[1]
    assert alive(detached)
    cli("alice", "tmux", "-L", socket, "kill-server")
    wait(lambda: not alive(detached), "detached job still running")
    GPU.write_text("idle")
    cli("bob", "gctl", "reclaim", "3")
    expect(3, "Unknown")
    expect(4, "Queued")
    cli("carol", "gbatch", "touch", "resume")
    expect(4, "Finished")
    expect(5, "Finished")
    assert (CAROL / "next").exists()
    print("PASS disconnected queue retained, next submission recovers it, reclaim requires idle GPU")

    cli("alice", "gbatch", "--array", "1-3", "sh", "-c",
        'echo "$GFLOW_ARRAY_TASK_ID"; echo done >&2')
    for job in range(6, 9):
        expect(job, "Finished")
        assert cli("alice", "gjob", "log", str(job)).splitlines() == [str(job - 5), "done"]
    cli("alice", "gbatch", "--max-retries", "1", "/bin/sh", "-c",
        'if test ! -e tried; then touch tried; exit 7; fi; echo "success $SUBMISSION"',
        SUBMISSION="original")
    expect(9, "Failed")
    expect(10, "Finished")
    assert "success original" in cli("alice", "gjob", "log", "10")
    cli("alice", "gjob", "redo", "10", SUBMISSION="manual")
    expect(11, "Finished")
    assert "success manual" in cli("alice", "gjob", "log", "11")
    cli("alice", "gbatch", "-g", "1", "-", GFLOW_EXECUTOR__TYPE="process",
        stdin="#" + "x" * (132 * 1024) + "\n"  # Larger than a single argv entry.
              'echo "$GFLOW_JOB_ID $CUDA_VISIBLE_DEVICES"\ntouch direct\n'
              'until test -e finish; do sleep .1; done\necho done\n')
    wait(lambda: (ALICE / "direct").exists(), "direct job")
    assert "TmuxSocket" not in cli("alice", "gjob", "show", "12")
    cli("alice", "gjob", "attach", "12", denied=True)
    cli("alice", "gbatch", "-g", "1", "sh", "-c",
        'echo "$SUBMISSION" >> recovered', SUBMISSION="second")
    expect(13, "Queued")
    os.kill(pid("alice", "_runner"), signal.SIGKILL)
    wait(lambda: not pids("alice", "_runner"), "runner still running")
    assert "12 GPU-test" in cli("alice", "gjob", "log", "12")
    cli("alice", "gqueue")
    assert not pids("alice", "_runner")
    cli("bob", "gflowd", "down")
    cli("alice", "touch", "finish")
    wait(lambda: list(ALICE_LEASES.glob("*/12-*.done")),
         "exit during scheduler downtime")
    cli("bob", "gflowd", "up")
    # Concurrent cold submissions must start exactly one runner. Each gets
    # its own environment, even across the recovery of a previous batch.
    cli("alice", sys.executable, "-c", """
import os, subprocess
children = [subprocess.Popen(["gbatch", "sh", "-c", 'echo "$SUBMISSION" >> parallel'],
            env=dict(os.environ, SUBMISSION=str(i))) for i in range(4)]
assert all(child.wait() == 0 for child in children)
""")
    runner = pid("alice", "_runner")
    for job in range(12, 18):
        expect(job, "Finished")
    assert (ALICE / "recovered").read_text().splitlines() == ["second"]
    assert sorted((ALICE / "parallel").read_text().splitlines()) == ["0", "1", "2", "3"]
    assert "12 GPU-test\ndone" in cli("alice", "gjob", "log", "12")
    print("PASS concurrent startup, per-submission environments and completion during downtime")

    for name in ["one", "two"]:
        cli("alice", "gbatch", "/bin/sh", "-c", f"echo $$ > {name}; exec sleep 100")
    wait(lambda: (ALICE / "two").exists() and (ALICE / "one").exists(), "two jobs")
    first, second = (int((ALICE / name).read_text()) for name in ["one", "two"])
    assert pid("alice", "_runner") == runner
    os.kill(runner, signal.SIGKILL)
    wait(lambda: not pids("alice", "_runner"), "exit before recovery")
    status = cli("alice", "gflowd", "status")
    assert "Local runner: Not running" in status
    assert "gflowd join bob" in status
    assert not pids("alice", "_runner")
    joined = cli("alice", "gflowd", "join", "bob")
    assert "Triggered local runner recovery" in joined
    wait(lambda: bool(pids("alice", "_runner")), "runner recovered by join")
    cli("alice", "gcancel", "18")
    cli("alice", "gbatch", "true")
    expect(18, "Cancelled")
    assert not alive(first) and alive(second)
    cli("alice", "gcancel", "19")
    expect(19, "Cancelled")
    expect(20, "Finished")
    assert b"environments" not in db.read_bytes()
    assert not list(ALICE_LEASES.rglob("*.msgpack"))
    assert not list(ALICE_LEASES.rglob("*.json"))
    wait(lambda: not pids("alice", "_runner"), "idle exit", 38)
    cli("alice", "gjob", "log", "12")
    assert not pids("alice", "_runner")
    print("PASS adoption, independent cancellation, idle exit and read-only commands")

    # No periodic GPU observation can rescue a missed notification here.
    cli("bob", "gflowd", "down")
    topology = BOB / "topology-calls"
    cli("bob", "gflowd", "up", "--gpu-poll-interval-secs", "3600",
        TEST_NVML_TOPOLOGY=str(topology))
    probes = topology.read_bytes()
    assert probes.count(b"n") == 29 and probes.count(b"p") == 27, probes
    # A single job should take the unpaired card even though GPU 2 sorts
    # first. The next job must get the NVLink pair while the first is live.
    cli("bob", "gctl", "set-gpus", "2,5,6")
    cli("bob", "gctl", "quota", "set", "--user", "alice", "--max-running-jobs", "1")
    cli("alice", "gbatch", "-g", "1", "sh", "-c", 'echo "$CUDA_VISIBLE_DEVICES" > live; exec sleep 100',
        GFLOW_EXECUTOR__TYPE="process")
    wait(lambda: (ALICE / "live").exists(), "running job before quota change")
    supervisor = pid("alice", "--supervise", 21)
    cli("alice", "gbatch", "-g", "2", "sh", "-c", 'echo "$CUDA_VISIBLE_DEVICES" > released',
        GFLOW_EXECUTOR__TYPE="process")
    expect(22, "Queued")
    time.sleep(0.5)
    before = switches(supervisor)
    time.sleep(2)
    delta = switches(supervisor) - before
    assert delta < 5, ("supervisor polling a sleeping child", delta)
    assert "(Quota reached)" in cli("alice", "gqueue", "-j", "22")
    placement = cli("alice", "gjob", "show", "21")
    assert "Placement=Preserved an idle NVLink pair" in placement, placement
    cli("bob", "gctl", "quota", "remove", "--user", "alice")
    wait(lambda: jobs()[22]["state"] == "Finished", "quota change did not wake queue", 3)
    assert (ALICE / "live").read_text().strip() == "GPU-test-5"
    assert (ALICE / "released").read_text().strip() == "GPU-test-2,GPU-test-6"
    print("PASS single GPU job preserves the NVLink pair for a two-GPU job")
    cli("alice", "gcancel", "21")
    expect(21, "Cancelled")
    cli("bob", "gctl", "set-gpus", "all")
    cli("alice", "gbatch", "--time", "00:00:01", "sleep", "100", GFLOW_EXECUTOR__TYPE="process")
    wait(lambda: jobs()[23]["state"] == "Timeout", "deadline did not stop job", 5)
    print(f"PASS quota change, completion, cancel and timeout with hourly GPU sampling, "
          f"{delta} voluntary supervisor switches in 2s")

    for job, indices in [(24, [2, 6]), (25, [0, 2, 4, 6]), (26, [0, 4])]:
        if job == 26:
            cli("bob", "gctl", "set-gpus", "0,1,3,4")
        cli("alice", "gbatch", "-g", str(len(indices)), "sh", "-c", 'echo "$CUDA_VISIBLE_DEVICES"')
        expect(job, "Finished")
        devices = cli("alice", "gjob", "log", str(job)).strip()
        assert devices == ",".join(f"GPU-test-{i}" for i in indices), devices
    cli("bob", "gctl", "set-gpus", "all")
    assert topology.read_bytes() == probes, "topology re-probed during dispatch"
    print("PASS cached 8-GPU topology, NVLink, four GPUs on one NUMA node and restricted PCIe pair")

    cli("bob", "gflowd", "down")
    cli("bob", "gflowd", "up", "--gpu-poll-interval-secs", "3600",
        "--gpu-allocation-strategy", "sequential", TEST_NVML_TOPOLOGY=str(topology))
    cli("alice", "gbatch", "-g", "2", "sh", "-c", 'echo "$CUDA_VISIBLE_DEVICES"')
    expect(27, "Finished")
    assert cli("alice", "gjob", "log", "27").strip() == "GPU-test-0,GPU-test-1"
    assert topology.read_bytes() == probes, "explicit sequential strategy probed topology"
    print("PASS explicit sequential allocation bypasses topology after restart")

    # Alice needs both cards. Bob can borrow the idle one only for a job
    # that fits before the running job's deadline.
    cli("bob", "gctl", "set-gpus", "0,1")
    cli("alice", "gbatch", "-g", "1", "--time", "00:20:00", "sh", "-c",
        "touch blocker; exec sleep 800")
    wait(lambda: (ALICE / "blocker").exists(), "backfill blocker")
    cli("alice", "gbatch", "-g", "2", "-p", "90", "touch", "both")
    cli("bob", "gbatch", "-g", "1", "-p", "10", "--time", "00:30:00", "touch", "long")
    wait(lambda: jobs()[30]["reason"] == "Backfill:29", "protected two-GPU job")
    decision = jobs()[30]["scheduling"]
    assert decision["code"] == "backfill_blocked"
    assert decision["detail"]["blocking_job_id"] == 29
    assert 0 < decision["detail"]["available_gap_secs"] <= 1200
    assert "scheduling" not in jobs()[29], "other users must not see private decisions"
    detail = cli("bob", "gjob", "show", "30")
    assert "Reason=May delay #29" in detail and "Backfill=30m requested" in detail, detail
    assert "(May delay #29)" in cli("bob", "gqueue", "-j", "30")
    assert "(1 GPU short)" in cli("alice", "gqueue", "-j", "29")
    cli("bob", "gbatch", "-g", "1", "-p", "10", "--time", "00:02:00", "touch", "short")
    expect(31, "Finished")
    assert (BOB / "short").exists() and not (BOB / "long").exists()
    cli("alice", "gjob", "hold", "29")
    expect(30, "Finished")
    assert (BOB / "long").exists() and not (ALICE / "both").exists()
    cli("alice", "gjob", "release", "29")
    cli("bob", "gbatch", "-g", "1", "-p", "10", "--time", "00:30:00", "touch", "unblocked")
    wait(lambda: jobs()[32]["reason"] == "Backfill:29", "head protected after release")
    # The untimed head would overlap Carol's booking. Creating it must
    # wake Bob's job immediately, with GPU sampling still set to one hour.
    start = time.strftime("%Y-%m-%dT%H:00:00Z", time.gmtime(time.time() + 7200))
    cli("bob", "gctl", "reserve", "create", "--user", "carol", "--gpu-spec", "0",
        "--start", start, "--timezone", "UTC", "--duration", "1h")
    expect(32, "Finished")
    assert (BOB / "unblocked").exists() and not (ALICE / "both").exists()
    cli("bob", "gctl", "reserve", "cancel", "1")
    print("PASS future reservation creation immediately re-evaluates backfill")
    cli("alice", "gcancel", "28")
    expect(28, "Cancelled")
    expect(29, "Finished")
    assert (ALICE / "both").exists()
    cli("bob", "gctl", "set-gpus", "all")
    print("PASS cross-user backfill, wait reason and immediate release on hold")

    cli("bob", "gctl", "approve", "--admin", "alice")
    cli("alice", "gctl", "revoke", "carol")
    cli("carol", "gqueue", denied=True)
    cli("carol", "gflowd", "leave")

    GPU.write_text("busy")
    time.sleep(1.5)
    cli("alice", "gbatch", "-g", "1", "--array", "1-1000", "touch", "never")
    assert sum(j["state"] == "Queued" for j in jobs().values()) == 1000
    runner = pid("alice", "_runner")
    assert not pids("alice", "--supervise") and not (ALICE / "never").exists()
    def connection_inodes():
        name = f"@gflow-{ACCOUNTS['bob'].pw_uid}"
        return {fields[6] for fields in map(str.split, Path("/proc/net/unix").read_text().splitlines())
                if len(fields) == 8 and fields[5] == "03" and fields[7] == name}
    wait(lambda: len(connection_inodes()) == 1, "one scheduler connection")
    assert len(list(Path(f"/proc/{runner}/fd").iterdir())) < 32
    time.sleep(0.5)
    connection = connection_inodes()
    assert len(connection) == 1
    samples = SAMPLES.stat().st_size
    before = switches(runner)
    time.sleep(6)  # Cross a heartbeat without changing any job or GPU.
    delta = switches(runner) - before
    assert SAMPLES.stat().st_size == samples, "heartbeat re-ran scheduling"
    assert pid("alice", "_runner") == runner and connection_inodes() == connection
    print(f"PASS idle queue across heartbeat, 0 GPU probes and {delta} voluntary runner switches in 6s")
    assert not pids("alice", "_wait")
    assert not list(ALICE_LEASES.rglob("*.msgpack"))
    assert not list(ALICE_LEASES.rglob("*.json"))
    assert not list(ALICE_LEASES.rglob("*.sh"))
    os.kill(runner, signal.SIGKILL)
    print("PASS one runner and one queue connection for 1000 pending jobs")
    cli("alice", "gflowd", "leave")
    cli("bob", "gflowd", "down")
    cli("bob", "gflowd", "leave")
    print("PASS arrays, bounded retry, redo, delegated admin, revoke and leave")


if __name__ == "__main__":
    main()
