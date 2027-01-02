//! Tests that depend on process-wide state run in a fresh copy of the current
//! test binary. This keeps the parent libtest process safe for parallel tests.
use std::env;
use std::fs;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::Command;

const PARENT: &str = "_GFLOW_SANDBOX_PARENT";
const PATH: &str = "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin";

fn tmux_socket(root: &Path) -> PathBuf {
    // SAFETY: `geteuid` takes no pointers, has no preconditions, and cannot cause UB.
    let uid = unsafe { libc::geteuid() };
    root.join(format!("tmux-{uid}/default"))
}

/// Returns true only to the child running this exact test. The parent owns
/// the directory and tears down the private server even on a test panic.
pub fn enter() -> bool {
    enter_with_paths(&[])
}

/// Supply paths relative to the sandbox work directory at process startup.
pub fn enter_with_paths(paths: &[(&str, &str)]) -> bool {
    if let Ok(parent) = env::var(PARENT) {
        // SAFETY: `getppid` takes no pointers, has no preconditions, and cannot cause UB.
        let ppid = unsafe { libc::getppid() };
        assert_eq!(parent, ppid.to_string());
        let root = PathBuf::from(env::var_os("HOME").unwrap());
        assert_eq!(
            env::var_os("TMUX_TMPDIR").as_deref(),
            Some(root.as_os_str())
        );
        assert!(env::var_os("TMUX").is_none());
        fs::write(root.join(".entered"), b"").unwrap();
        return true;
    }

    // A short path keeps the socket within sockaddr_un.sun_path on macOS too.
    let home = tempfile::Builder::new()
        .prefix("gflow-test-")
        .permissions(fs::Permissions::from_mode(0o700))
        .tempdir_in("/tmp")
        .unwrap();
    let root = home.path();
    let socket = tmux_socket(root);
    for dir in ["config", "data", "cache", "state", "run", "tmp", "work"] {
        fs::DirBuilder::new()
            .mode(0o700)
            .create(root.join(dir))
            .unwrap();
    }
    fs::DirBuilder::new()
        .mode(0o700)
        .create(socket.parent().unwrap())
        .unwrap();

    let current = std::thread::current();
    let name = current.name().expect("expected a named libtest thread");
    let mut cmd = Command::new(env::current_exe().unwrap());
    cmd.args(["--exact", name, "--nocapture"])
        .current_dir(root.join("work"))
        .env_clear()
        .env(PARENT, std::process::id().to_string())
        .env("HOME", root)
        .env("PATH", PATH)
        .env("SHELL", "/bin/bash")
        .env("USER", "gflow-test")
        .env("LOGNAME", "gflow-test")
        .env("LANG", "C.UTF-8")
        .env("TERM", "xterm-256color")
        .env("TMPDIR", root.join("tmp"))
        .env("TMUX_TMPDIR", root)
        .env("XDG_CONFIG_HOME", root.join("config"))
        .env("XDG_DATA_HOME", root.join("data"))
        .env("XDG_CACHE_HOME", root.join("cache"))
        .env("XDG_STATE_HOME", root.join("state"))
        .env("XDG_RUNTIME_DIR", root.join("run"))
        .env("GFLOW_DISABLE_DEV_AUTO", "1")
        .env("TOKIO_WORKER_THREADS", "2")
        .env("CUDA_VISIBLE_DEVICES", "");
    for (key, path) in paths {
        cmd.env(key, root.join("work").join(path));
    }
    if let Some(profile) = env::var_os("LLVM_PROFILE_FILE") {
        cmd.env("LLVM_PROFILE_FILE", profile);
    }
    let output = cmd.output().expect("failed to run sandboxed test");
    if socket.exists() {
        // Always address an explicit socket, including during teardown.
        let _ = Command::new("tmux")
            .env_clear()
            .env("PATH", PATH)
            .arg("-S")
            .arg(&socket)
            .arg("kill-server")
            .output();
    }
    assert!(
        output.status.success() && root.join(".entered").exists(),
        "sandboxed test {name} failed ({})\n{}{}",
        output.status,
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    false
}

/// Enter the sandbox and start one server without user config. All subsequent
/// tmux commands, including those in the daemon, inherit TMUX_TMPDIR.
pub fn enter_with_tmux(cmd: &mut Command) -> bool {
    if !enter() {
        return false;
    }
    let socket = tmux_socket(Path::new(&env::var_os("TMUX_TMPDIR").unwrap()));
    let result = cmd
        .arg("-S")
        .arg(&socket)
        .args([
            "-f",
            "/dev/null",
            "new-session",
            "-d",
            "-s",
            "test-bootstrap",
            "sleep 300",
            ";",
            "set-option",
            "-g",
            "default-command",
            "exec /bin/bash --noprofile --norc",
        ])
        .output();
    match result {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            eprintln!("Skipping tmux test because tmux is unavailable");
            false
        }
        Ok(out) => {
            assert!(
                out.status.success(),
                "tmux failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            true
        }
        Err(err) => panic!("Cannot start private tmux server: {err}"),
    }
}
