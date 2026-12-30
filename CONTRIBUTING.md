# Contributing

Bug reports and changes are welcome. For a larger change, open an issue first.

## Test

You need Linux, macOS or Windows (there with the `sh` of Git in the PATH). These four commands must pass:

    cargo fmt --check
    cargo clippy --all-targets -- -D warnings
    cargo test
    cargo test --no-default-features

- `tests/builds.rs` starts real processes and waits for them. It takes 20 to 60
  seconds. The tests use their own state folder and their own settings, so they do
  not touch your running builds.
- Each test uses at most 4 threads. On a busy machine, run
  `cargo test -- --test-threads=2`.
- With only Linux at hand, `rustup target add aarch64-apple-darwin` and
  `cargo clippy --all-targets --target aarch64-apple-darwin` find most mistakes in
  the part for macOS. For Windows the target is `x86_64-pc-windows-gnu`. The CI of a
  pull request runs only on Linux. The release runs the tests on each system; to do that
  earlier, start the workflow "release" by hand on your branch. It publishes nothing then.
- `examples/stand_in.rs` is a part of the tests: a stand-in build for macOS, where
  bash is too old for the script that Linux uses, and for Windows.
- `tests/cluster.rs` starts several "machines" on one computer. They talk over the
  loopback address only, each with its own UDP port. It needs Linux, and takes one to
  three minutes.
- One test is about the memory limit. Without a systemd user session it cannot
  check it and passes.
- To try the program by hand without touching your own pool, set `BUILDQ_DIR`,
  `BUILDQ_LOG` and `BUILDQ_CONFIG` to other places.

## Rules

- **No new dependency without a reason.** The core needs only `libc`, or
  `windows-sys` on Windows. The view may
  use `ratatui`, behind the feature `tui`, and the cluster `snow`, behind `cluster`. Say in the pull request why the new one
  is worth it.
- No panic on anything that a user can cause. The lints in `Cargo.toml` refuse
  `unwrap`, `expect` and indexing outside the tests.
- All `unsafe` code, and everything that depends on the system, is in `src/sys/`.
  The other files have no `cfg` for a system. `src/sys/mod.rs` says what a system
  must offer.
- A change of the pool or of the queue needs a test in `tests/builds.rs`, and a
  word in `DESIGN.md` about why it is safe.
- Text from outside (commands, folder names, logs) goes through `clean` before it
  is shown.
- Simple English in the texts. Only numbers that somebody measured.
- Add a line to `CHANGELOG.md`.

Debug builds of `buildq top` panic on purpose if `BUILDQ_TEST_PANIC` is set. A
test uses it to see that the terminal comes back.

Your contribution is under the Apache License 2.0, as the rest.
