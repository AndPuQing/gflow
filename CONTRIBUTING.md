# Contributing to gflow

First off, thank you for considering contributing to gflow! It's people like you that make gflow such a great tool.

## Where do I go from here?

If you've noticed a bug or have a feature request, [open an issue](https://github.com/AndPuQing/gflow/issues/new/choose). It's generally best if you get confirmation of your bug or approval for your feature request this way before starting to code.

### Fork & create a branch

If this is something you think you can fix, then [fork gflow](https://github.com/AndPuQing/gflow/fork) and create a branch with a descriptive name.

A good branch name would be (where issue #33 is the ticket you're working on):

```sh
git checkout -b 33-add-new-command
```

### Get the code

```sh
git clone https://github.com/your-username/gflow.git
cd gflow
git checkout 33-add-new-command
```

### Setting up the development environment

gflow is built with Rust, so you'll need to have the Rust toolchain installed. You can find instructions on how to do that [here](https://www.rust-lang.org/tools/install).

Once you have Rust installed, you can build the project with:

```sh
cargo build
```

### Running the tests

Run the Rust suite with `just test` or the following command.

```sh
cargo test --workspace
```

You can leave your own daemon and tmux sessions running. Tests that launch
processes or load user configuration use temporary home and XDG directories.
The tmux tests start private servers and skip when tmux is unavailable.
Linux daemon tests use `cc` to build a simulated NVML library. No GPU is needed.

On Linux, `tests/check-isolation.sh` runs the full suite as CI does. It creates a
temporary account environment with existing sessions, settings and a job log,
then checks that the suite left them intact.

Run the three-user queue test on Linux with `just test-shared` or
`tests/shared/run.sh`. It needs Docker, Rust, `cc` and `uv`. The script uses
`uvx` if maturin is missing. The first build may download dependencies.
The wheel uses the `shared-test` Cargo profile, keeping its binaries separate
from `target/debug`. Three users each run `uv tool install` in a disposable,
offline container with a simulated GPU. Only staged test artifacts are
mounted, read-only. The accounts and their files live inside the container.
Standard Cargo, uv and Docker build caches can remain after tests finish.

### Submitting a pull request

When you're done with your changes, you can submit a pull request. Make sure to reference the issue you're working on in the pull request description.

### Code of Conduct

This project and everyone participating in it is governed by the [gflow Code of Conduct](CODE_OF_CONDUCT.md). By participating, you are expected to uphold this code. Please report unacceptable behavior to [me@puqing.work](mailto:me@puqing.work).
