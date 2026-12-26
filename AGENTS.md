# Motor worker guide

Motor is a standalone Rust workspace. Dependencies come from crates.io and this
repository; the ordinary build and test suite needs no adjacent CortexKit
checkout and no running daemon. [CONTRIBUTING.md](CONTRIBUTING.md) is the
reference for prerequisites, the CI gate, the server gate, the operator-only
tests. [ARCHITECTURE.md](ARCHITECTURE.md) maps the system and
[STRUCTURE.md](STRUCTURE.md) maps the code and where it goes. This guide adds
what an agent working here must do.

## Running gates

- Clear inherited Git configuration for every Cargo command; some tests compare
  Git behavior exactly:

  ```sh
  env -u GIT_CONFIG_COUNT -u GIT_CONFIG_KEY_0 -u GIT_CONFIG_VALUE_0 cargo ...
  ```

- Run Cargo gates serially, one at a time.
- Builds, tests, clippy and type checks always run on the build servers: Linux by
  default, `ck motor run --platform macos` or `--platform windows` for code that
  only those systems compile. Nothing compiles or tests on the machine you work
  on; formatting and small Python scripts may run there. Do not report one
  system's result as another's.
- Linux scratch needs a reflink-capable filesystem (XFS), not ext4 `/tmp`; point
  `TMPDIR` at it.
- Record `rustc --version`, `cargo --version` and `cargo nextest --version`, and
  report pass, fail and ignored counts.
- `cargo fmt --all --check` is silent on success; report its exit code and
  `cargo fmt --version`.

The portable gate, with the prefix above on each Cargo line:

```sh
cargo fmt --all --check
cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo nextest run --workspace --locked --no-tests fail
python3 crates/motor-protocol/tests/generate_vectors.py --check
scripts/check-cortexkit-layout.sh
python3 scripts/test-binary-fold.py
python3 scripts/unreachable-modules.py
python3 scripts/test-dev-binaries.py
python3 scripts/test-scratch.py
python3 scripts/subc-daemon-env.py
python3 -m unittest -v scripts/tests/test_test_binary_fold.py scripts/tests/test_unreachable_modules.py scripts/tests/test_safety_fences.py
```

`python3 scripts/mixed-version.py` needs complete Git history, including the
revision pinned in `scripts/compat-client-revision`; run it on Linux.

## Release builds

```sh
# Client module
env -u GIT_CONFIG_COUNT -u GIT_CONFIG_KEY_0 -u GIT_CONFIG_VALUE_0 scripts/build-ck-motor-card.sh
# Run --version on the binary path printed by the helper.
# Linux runner
env -u GIT_CONFIG_COUNT -u GIT_CONFIG_KEY_0 -u GIT_CONFIG_VALUE_0 MOTOR_BUILD_COMMIT="$(git rev-parse HEAD)" cargo build --release -p motor-runner --locked
target/release/motor-runner --version
```

## Operator-only tests

The ignored runner `isolated_` tests, the Windows qualification lane, and the
microVM crates' feature-gated lanes need a trusted, dedicated host with
privileges. Never run them through the remote runner or on a machine with
unrelated workloads, and never count a skip as a pass. A green portable suite
does not establish the isolation boundaries.
[CONTRIBUTING.md](CONTRIBUTING.md#tests-that-need-an-operator-host) lists them
and [docs/server-gate.md](docs/server-gate.md) runs the runner's lanes.

## Documentation

Docs live in `docs/`, one topic per file. Follow the conventions in
[ARCHITECTURE.md](ARCHITECTURE.md#documentation-conventions): describe
the code as it is, name the test behind each contract rule, and keep
production numbers, host names and private paths out.
