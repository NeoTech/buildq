# Cluster: several machines share the waiting builds

This file says how the cluster is built, and why. README.md, "Extra machines", says how
to use it. The cluster is the cargo feature `cluster`. It is off until a machine has
the secret of a cluster, and a build goes away only when its caller allows it.

## In short

- **No master.** Each machine keeps its own queue, pool and limits. A build that has to
  wait asks the other machines for a free place. The one that says yes gets the files
  and runs the command through its own queue, as `buildq COMMAND`.
- **One owner for each build:** the buildq that the caller started. It decides in one
  thread between "start here" and "start there", so a build never has two places.
- **A helper** is a machine that runs `buildq cluster serve`. A machine that only sends
  builds away needs no running program, only the secret and a way to find the others.

## Finding

`buildq cluster serve` sends a small UDP packet to the broadcast address of the network
each 5 s, and listens for those of the others, on `cluster_port` (47110). The packet
has a fixed word, the number of the protocol and the TCP port of the sender, and nothing
else: no name, no version, no sign of the secret. mDNS would need a library of the size
of the rest of the cluster, or the service of the system, which is another one on each
of the three systems. For networks without broadcast (a VPN, two subnets) there is
`cluster_peers = 192.168.1.20, big-box:47110`: these are asked directly.

Who answers on TCP is a member only after the handshake below. A machine of another
cluster, or anything else on that port, fails there and is asked again only after
a minute. The serve program writes what it learns into `cluster/peers` in the state
folder. `--status`, `top` and a build read that file; they never listen themselves.

## Trust

A build is a command that runs on another machine. So:

- **Off by default.** Without the secret file, buildq opens no port, starts no thread
  and reads no file more than before.
- **One secret for the cluster**, 32 random bytes. `buildq cluster new` makes it and
  prints it once as a code. `buildq cluster join` on the other machine asks for the
  code (it reads it from the input, so it is not in the list of processes or in the
  history of the shell). `buildq cluster leave` removes it. The file is
  `cluster-secret` beside the config file, readable by its owner only; buildq refuses a
  file that others can read. The secret is never in a log, in the status, in an
  announcement or on a command line.
- **The protocol is Noise**, `Noise_NNpsk0_25519_ChaChaPoly_SHA256`, from the crate
  `snow`. Both sides mix the secret into the handshake: without it, neither side can
  finish, so each one has proved it to the other. All later messages are encrypted and
  authenticated with keys from a new Diffie-Hellman exchange for each connection.
  A recorded conversation that is played again gets new keys from the helper and fails
  at its first message; the helper does nothing before that message is proved. An old
  recording also cannot be read later by somebody who steals the secret. buildq adds no
  cryptography of its own: no own hash of the secret, no own token.
  TLS 1.3 with pinned keys would do the same, with a larger library and certificates
  to make and to renew.
- **Before the handshake** a stranger can only open connections. A connection that has
  not proved the secret within 5 s is closed, at most 32 wait at once, and no length
  field of a stranger is believed (a message is at most 65535 bytes).
- **A stolen secret allows everything that the user of `serve` can do** on each helper:
  it runs any command there, and it can read the sources that are sent. It does not
  give access to a machine that only sends builds. Who fears this runs `serve` as a
  user of its own, or in a virtual machine. To change the secret: `leave` and `new`,
  and `join` again on each machine.
- **Members trust each other, not the files.** A helper checks each path that it gets,
  and a caller each path that comes back: no `..`, no absolute path, nothing through
  a link. A member with the secret can run commands anyway; the check is against
  mistakes and against a helper that writes outside the tree of its caller.
- **Code that is not trusted stays at home.** The guard runs on the caller before
  anything is sent. A build with `--box` is never sent: a helper cannot yet promise the
  same box (image, no network), and a promise that nobody checks is none.

## Who decides

A build with `--anywhere` joins the queue of its machine as always. When it has to wait
for a reason that another machine does not have (no free place, no thread, memory,
load, heat), a thread asks the members, the one with the most free threads first:
"a place for this tree, this system, these labels?". The helper says yes only when

1. fewer than `cluster_guests` builds of others run there,
2. **no build of its own waits**, it is not paused, and
3. a place below its `max_runs` is free, counting the guests that are on their way.

So local work goes first: a guest is not taken while a local build waits, and once it
is there it is an ordinary build in the queue, without `--first`. A local build that
arrives in the same second can come one place behind it.

A yes holds a place only while the connection lives. The caller takes the first of
"my turn here" and "a yes from there" and drops the other one: it leaves its queue, or
it closes the connection.

**No build lost, none with two results.**

- The helper runs a build only inside the connection of its caller, and ends it when
  the connection ends or is silent for 20 s. So a caller that dies takes its build
  with it, also with `kill -9`.
- Before the command has started there (a refusal, a missing tool, a broken transfer),
  the build takes its old place in the local queue again.
- After the command has started and the helper or the network goes away, the build
  **also goes back into the local queue and starts again**, with a line that says so.
  This is safe because the first run happened in a copy on another machine: the tree
  of the caller has seen nothing of it, since results come back only after the end.
  The price: output of the first run was already shown, and for up to 20 s both runs
  can exist. `--anywhere` is therefore for commands whose only wanted effects are
  the exit code, the output and the named result files, not for one that publishes or
  deploys.

## What a build needs on the other machine

| Need | What happens |
|---|---|
| Source tree | The worktree of git around the folder of the caller: all files that git does not ignore, with changes that are not committed, new files, links and the executable bit; deleted files go away there too. Without git: the folder of the caller itself, with all files but `.git` and `target`. Compared by SHA-256, only what differs is sent. `.git` is not sent; the helper makes an empty repository so that tools can ask what is ignored. A build that reads the history must stay at home. |
| Submodules | Their files are sent as a part of the tree. |
| Paths | The tree has a fixed folder on the helper for each machine and folder of the caller. It is another absolute path than at home: paths that are compiled in are right for tests that run there, but a binary that comes back has the paths of the helper. |
| Target folder | `CARGO_TARGET_DIR` is a folder beside the copy and stays warm for the next build of that worktree. A compile cache (sccache) on the helper gets hits for the same reason. |
| Toolchain | The caller sends the first line of `TOOL --version` of each needed tool (the program of the command; for cargo also rustc; more with `needs`). The helper runs the same in the copy, so a `rust-toolchain` file counts, and refuses when a line differs. |
| System libraries, files outside the tree, a display | Not checked and not sent. A helper says what it has with `cluster_labels`, a project what it needs with `labels`. For a display, the command starts its own (`xvfb-run`). |
| Environment | Only the names in a list: `RUSTFLAGS`, `RUSTDOCFLAGS`, `RUST_BACKTRACE`, `CARGO_TERM_COLOR`, `CARGO_INCREMENTAL`, `CARGO_NET_OFFLINE` and what the project names in `env`. Never everything. |
| Network, registry | Those of the helper. With `Cargo.lock` it loads the same packages; for offline builds, fetch them there once. |
| Disk | A copy that was not used for `cluster_keep_days` (14) is removed. No guest is taken below `cluster_min_free_disk` (10 GiB). |
| Results | Output of both streams live, the exit code, signals and Ctrl-C. No input, and no terminal: programs see a pipe. Files come back only when named: `--result PATH` or `results` of the project, after the end, also of a failed build; `target/...` means the target folder. |

**The switch.** `buildq --anywhere COMMAND`, or a file `.buildq` in the root of the
tree with `anywhere = cargo test, cargo clippy` (the first words of the command). All
other builds stay local as today. `BUILDQ_ANYWHERE=off` keeps everything at home.

## A fitting machine

A helper tells the members its system, processor kind, threads, memory, labels and
version. A build goes only to the same system and processor kind, unless the project
names others (`systems = linux/x86_64, macos/aarch64`); to a helper that has all
`labels`; with enough memory if `memory` is set; and with the same tool versions.

## Faults

| Fault | What happens |
|---|---|
| Helper or network gone | Silence for 20 s or a closed connection: back into the local queue, see above. |
| Slow network | Only silence counts, not speed; both sides send a sign of life each 2 s. |
| Clocks differ | No message carries a time. Files get the time of the helper when they are written there. |
| Two versions | Both sides say the number of the protocol before the handshake; if it differs, the message names both, and the build stays local. |
| Helper is full | It says no, and the caller asks the next one, and again later. |
| Caller dies | The connection ends, and the helper ends the build. |
| Helper's `serve` dies | The guest builds end with it, and their callers run them again. |

## What sccache would give instead

A shared sccache store gives a machine the compiler output that another one made, when
paths and flags are the same; `sccache-dist` also sends single compiles to builders,
which must be Linux with a packed toolchain and a sandbox that needs root. Neither moves
linking, build scripts or tests, and here these were the load that stopped the machine
(DESIGN.md, part 2). The cluster moves whole builds with their tests, and needs
nothing installed but buildq. It does not make one build faster than one machine. Both
fit together: a shared store would warm the first build on a new helper. Not done here.

## Not done

A box on the helper; mDNS; IPv6; more than one network card (the broadcast goes where
the system sends it); the terminal and the input of the caller; a limit for the size
of a helper's target folders other than their age.
