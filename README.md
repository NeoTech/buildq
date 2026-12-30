# buildq

Run several builds on one machine without letting them fight for the processor,
the memory and the disk. For Linux, macOS and Windows.

    buildq cargo test

When you start two or three builds at the same time, each one thinks that it is
alone and starts as many compilers as the machine has processors. The machine is
then overloaded, slow, and sometimes out of memory. If you give each build a
fixed, smaller limit, the machine is half idle when only one build runs.

With buildq, all builds share one pool of threads. A build that is alone can use
the whole pool. When a second one comes, the first one gives threads back as its
compilers end. A build that has nothing to do leaves its threads to the others.
When the disk or the memory cannot follow, or a drive gets too hot, all builds slow
down.

There is no server to install or to start. You only put `buildq` before the
command. This is `buildq top`, the live view:

    ┌──────────────────────────────────────────────────────────────────────────────┐
    │buildq   threads 9/16   runs 2/2   waiting 1   idle 5   load 9.1 8.4 6.0      │
    │memory free 23.9 GiB   disk free 383.4 GiB   disk pressure some 0.0% full 0.0%│
    │brake off (on at 20%, off below 5%)   memory pressure 0.0%   disk 47 C        │
    └──────────────────────────────────────────────────────────────────────────────┘
    ┌ Threads, 3m 10s ─────────────────────┐┌ Disk pressure full, max 0.0% ────────┐
    │                                      ││                                      │
    │                                     ▅││                                      │
    │                                     █││                                      │
    └──────────────────────────────────────┘└──────────────────────────────────────┘
    ┌ Running (2) ─────────────────────────────────────────────────────────────────┐
    │build                  age      threads compiling linking         command     │
    │webshop                6s       5/6     5         1               cargo test  │
    │parser                 6s       4/6     4         -               cargo build │
    └──────────────────────────────────────────────────────────────────────────────┘
    ┌ Waiting (1) ─────────────────────────────────────────────────────────────────┐
    │ 1. docs                         6s  first  cargo doc                         │
    └──────────────────────────────────────────────────────────────────────────────┘
    ┌ Finished ────────────────────────────────────────────────────────────────────┐
    │19:05Z ok         0s                     docs                   cargo doc     │
    └──────────────────────────────────────────────────────────────────────────────┘
     q quit · s settings · p pause

(The builds in this picture are stand-ins that only sleep.)

## Install

Take the program for your system from the
[releases](https://github.com/NeoTech/buildq/releases), give it the name `buildq`
(`buildq.exe` on Windows) and put it in a folder of your `PATH`. On Linux and macOS:

    curl -fLo ~/.local/bin/buildq https://github.com/NeoTech/buildq/releases/latest/download/buildq-linux-x86_64
    chmod +x ~/.local/bin/buildq

The other files are `buildq-linux-arm64`, `buildq-macos-arm64` (Apple Silicon)
and `buildq-windows-x86_64.exe`. `SHA256SUMS` has their checksums.

Later, `buildq self-update` installs the newest release in the same place, and
`buildq self-update --check` only looks for one. It needs `curl`. It compares the
checksum and starts the new program once before it replaces the old one. Builds that
run or wait go on with the old program.

Or build it, with Rust 1.88 or later (on a Mac with Intel this is the only way):

    cargo install --locked --git https://github.com/NeoTech/buildq

The live view needs the crate `ratatui`, `self-update` the crate `sha2`, and the
cluster the crates `snow` and `sha2`. Without them, buildq needs only `libc`, or
`windows-sys` on Windows:

    cargo install --locked --git https://github.com/NeoTech/buildq --no-default-features

## Quick start

Put `buildq` before each build, in every terminal:

    buildq cargo build --release     wait for a place, then build
    buildq --first cargo test        go before the other waiting builds
    buildq --key web cargo test      never two builds with the key `web` at once
    buildq -- ./build.sh --fast      `--` ends the options of buildq
    buildq --status                  what runs, what waits, what is free
    buildq top                       watch it live
    buildq set threads 12            change a setting, also for running builds
    buildq --anywhere cargo test     run it on another machine when this one is full

- If a build must wait, buildq says why, again each minute.
- The exit code, the input, the output and signals such as Ctrl-C are those of
  the command.
- Errors of buildq itself give exit code 125. Code 126 means that the command
  could not run, 127 that it was not found, and 122 that the guard refused it (see
  "The guard").
- To run a program that is itself called `top` or `set`: `buildq -- top`.
- `buildq` inside a script that already runs under buildq does nothing extra.
  It uses the place that the script has. Options such as `--key` are then
  ignored.
- Do not give cargo a `-j` option. With a shared pool, cargo ignores it.

`buildq --status` looks like this:

    threads  9 of 16 in use, at most 6 for one build while others run or wait
    memory   21.4 GiB available, a new build needs 3.1 GiB
    pressure disk 1.2%, memory 0.0%; brake off (on at 20%, off below 5%)
    heat     disk 47 C, brake off (on at 75 C, off below 68 C)
    load     11.8, a new build waits above 32
    idle     5.3 processors, a new build beside others needs 3
    running  2 of at most 4
      pid 4242     0:02:10  threads 5  cargo test
      pid 4310     0:00:31  threads 4  cargo build --release
    waiting  1
      pid 4377     0:00:12  first  cargo check

## Several coding agents on one machine

Coding agents that work side by side start builds without knowing of each other.
That is the case for which buildq was made.

- Tell each agent, in the file with its instructions: *"Start every build and
  every test run with `buildq`, for example `buildq cargo test`. Do not use `-j`.
  If it says that it waits, let it wait and do not start it again."*
- Give each agent its own working copy. Two builds in one target folder only wait
  for each other's lock and hold a place in the queue; `--key` with one name for
  that folder avoids this.
- An agent may have a time limit for its commands. Waiting counts for that limit
  too, so make it long enough or let the build run in the background.
- `buildq --status`, `buildq top --once` and `buildq set` print plain text and
  need no terminal. Keep `--first` for a person or for the one urgent build.
  A build that waited an hour goes before newer ones with `--first` (`first_after`).
- `buildq set paused on` lets no new build start, and `buildq set paused off`
  goes on.
- All agents must run as the same user and see the same files. For agents in
  containers, see "Limits".
- Code that you do not trust, such as a pull request of a stranger, belongs in a
  box: see the next section. The guard after it refuses such a build when an agent
  forgets the box.

## Code that you do not trust

A build runs code: build scripts, macros and tests can do all that you can. With
`--box`, the command runs in a container. Only on Linux, with Docker:

```sh
buildq --box HEAD cargo test
buildq --box 1a2b3c4 cargo clippy
```

- **It gets** the files of that one commit in `/box/src`, a folder for the build
  output that stays for the next time (`/box/target`), a home folder of its own, and
  threads of the pool. Changes that you did not commit are not there. The history
  is not there either.
- **It does not get** a network, your home folder, your logins or your variables. It
  runs with your user number and has no other rights in the container.
- It waits in the queue like any other build, and `cpu_weight`, `memory_max`,
  `swap_max` and `processors_per_run` count for the container too. When the build
  ends or is stopped, the container is removed.
- Each working copy has its own box, or each `--key NAME` if you give one. `--clean`
  begins with an empty one. All are in `~/.cache/buildq/box`; you can delete them
  when no build uses them.

First choose an image that you have already; buildq does not load one. There is no
network, so the packages must come from your disk. In the config file, for a
toolchain of rustup:

```
box_image = buildpack-deps:trixie
box_args = --volume=/home/me/.rustup/toolchains/stable-x86_64-unknown-linux-gnu:/tc:ro --volume=/home/me/.cargo/registry:/cargo/registry:ro --env=CARGO_HOME=/cargo --env=PATH=/tc/bin:/usr/bin:/bin
```

The image needs a linker (this one has `gcc`), and `cargo fetch` in your own copy gets the
packages. `box_args` takes all options of `docker run`. **Each folder that you add is
open to the code in the box:** add nothing secret, and end it with `:ro`. A compile
cache that the box can write to must not be the one of your own builds.

A container uses the kernel of your machine. It stops code that takes what it can
reach. It is no wall against somebody who knows a new hole in the kernel; use a
virtual machine for that.

## The guard

It is easy to forget `--box`. With the guard, buildq refuses a build without it when the
folder has commits of somebody that you do not trust. It is off until you name the
people that you trust, in the config file:

    guard_trusted = ann@example.com, Build Robot, noreply@github.com
    guard_base = origin/main, upstream/main

Before a build waits in the queue, buildq looks at the git worktree of the folder in
which it was called. It takes the commits of `HEAD` that are in no branch of
`guard_base`. If the author **or** the committer of one of them is not in
`guard_trusted`, the build does not start:

    buildq: refused: this code has a commit of somebody who is not trusted
      commit: 5a83ac4d07a5c3a1f8c1f2ab7f5f13a7a5e3b9d2
      author: Sam Stranger <sam@example.org>
      not in origin/main, upstream/main; if it was merged there, `git fetch` first
      folder: /home/me/project
    Code that is not trusted runs only in a box:
      buildq --box 0c1d2e3f4a5b cargo test

The exit code is 122, and nothing was started. `buildq --status` says if the guard is on.

**It is a guard against mistakes, not against an attacker.** Everybody can write any name
into a commit. The box is the protection; the guard only reminds you of it.

- **`guard_trusted`**: names and addresses, with commas between them. An entry with an
  `@` is compared with the address, upper and lower case are the same. Any other entry
  is compared with the name, exactly. A commit that was made on the website of GitHub, such
  as a merge, has the committer `noreply@github.com`. Its author counts too, so it is
  safe to add that address.
- **`guard_base`**: branches in which all commits are trusted, because somebody looked at
  them before the merge. `origin/main` is what the last `git fetch` got from there; a tag
  or a branch of your own with that name does not count. For your own branch `main`, write
  `refs/heads/main`. When none of the branches is there, the whole history counts:
  a project with only trusted commits still builds, and else the message says which
  branches are missing.
- **`guard_allow`**: full ids of commits that you have read. Such a commit may run without a
  box, with all that is before it. A commit that comes later is refused again, and so is
  an older one alone. There is no option for the command line, so that nobody gets
  used to it:

      guard_allow = 5a83ac4d07a5c3a1f8c1f2ab7f5f13a7a5e3b9d2   # read on 3 May

- Each of the three can be there several times; the lines add up. They count only in the
  config file, not as variables. A wrong name that begins with `guard` stops new builds.
- **A trusted merge** on top of outside commits changes nothing: they still count. So do
  the commits of a merge that is not committed yet.
- **When it cannot be told** whose code it is, the build is refused and the message says
  why: git is missing, fails, or needs more than 10 s; the worktree has lost its
  repository; or a shallow clone ends before a trusted commit (`git fetch --unshallow`).
- A bare clone is treated as any other. A folder that is in no repository, and a
  repository without a commit, are not refused.

**What it does not see:**

- Changes that are not committed, whoever made them: a patch, `git merge --squash`,
  `git cherry-pick --no-commit`, files that git ignores, code from an archive.
- Commits that somebody changed to a trusted name, for example with a squash.
- Another folder that the command uses. It sees `sh -c "cd FOLDER && ..."` (also with
  `;`, and with bash, dash, zsh or ksh) when that is the first thing in the script and
  FOLDER is a plain name, and `git -C FOLDER`. It does not see a variable in the name, a
  `cd` later on, `make -C`, `--manifest-path`, or a script that goes elsewhere. A
  `buildq` inside such a script looks again, in its own folder.
- Submodules, dependencies, and a repository around the one of the folder.
- A checkout while the build waits in the queue.
- Whose repository `origin` is. In a clone of a stranger's fork, `origin/main` is the
  branch of that stranger.
- Builds that somebody starts without buildq, or with another file in `BUILDQ_CONFIG`.

## Extra machines

When this machine is full, a build can run on another one in the same network. Each
machine keeps its own queue and limits; a machine that helps runs the build as an
ordinary `buildq COMMAND` in a copy of your files. There is no master, and nothing to
install but buildq. It is off until you make a cluster.

**1. On the machine where you work:**

    buildq cluster new
    buildq cluster serve

`new` prints a code, such as `bq1-abcde-fghij-...`. It is the secret of the cluster.
`serve` runs until you stop it: it finds the other machines.

**2. On each extra machine**, with the same version of buildq and the tools that your
builds need (for Rust: the same `cargo --version`):

    buildq cluster join
    buildq cluster serve

`join` asks for the code. That is all: the machines find each other.
`buildq cluster` on any of them shows who is there:

    cluster  helps as `desk` on port 47110, guests 0 of at most 4, 2 other machines
      office-1         linux/x86_64    threads 0/12  runs 0/3  waiting 0  guests 0/3  free 14 GiB  0.6.0
      office-2         linux/x86_64    threads 3/12  runs 1/3  waiting 0  guests 1/3  free 9 GiB  0.6.0

**3. Let a build go:**

    buildq --anywhere cargo test
    buildq --anywhere --result target/release/app cargo build --release

The build starts here if there is room. If it has to wait, it asks the others, and the
first machine with a free place gets the files and runs it. You see its output as it
comes, and its exit code. Ctrl-C ends it there. A build without `--anywhere` never
leaves your machine.

To start `serve` with the system, `buildq cluster service` shows what it would do (a
user unit of systemd, an agent of launchd, or a task of Windows), and
`buildq cluster service --install` does it.

**What goes to the other machine**

- **The files:** everything in your worktree that git does not ignore, as it is now:
  also changes that are not committed. Only files that differ from the last time are
  sent. `.git` is not sent, so a build that reads the history must stay at home.
  In a folder that is in no repository, the folder in which you start the build is
  sent, without `target`.
- **The command, and a few variables:** `RUSTFLAGS`, `RUSTDOCFLAGS`, `RUST_BACKTRACE`,
  `CARGO_TERM_COLOR`, `CARGO_INCREMENTAL`, `CARGO_NET_OFFLINE`, and what you name.
  Never the others: your logins stay with you.
- **Not** files outside the worktree, not your input, and no terminal: programs there
  see a pipe, so set `CARGO_TERM_COLOR=always` if you want colours.

**What comes back:** the output, the exit code, and the files that you name with
`--result PATH` (a file or a folder; `target/...` is the target folder of cargo, which
is another folder on the helper). They come after the end of the build, also when it
failed. A binary from there has the paths of the helper in its debug information.

**What a project can say.** A file `.buildq` in the root of the worktree:

    anywhere = cargo test, cargo clippy     # these may go without --anywhere
    results = target/nextest/junit.xml      # always bring this back
    needs = protoc, cc                      # more tools that must be the same there
    labels = gtk                            # only to a helper with this label
    env = MY_FEATURE_FLAG                   # one more variable that may travel
    memory = 8G                             # only to a helper with this much free
    systems = linux/x86_64, linux/aarch64   # default: only the system of the caller

`anywhere` compares the first words of the command; `all` lets every command go.

**Which machine fits.** The same system and processor kind as yours (a Linux build
never lands on a Mac unless `systems` says so), all `labels`, and the same first line of
`TOOL --version` for the program of the command, for `rustc` with cargo, and for each
of `needs`. A helper that does not fit says why, and the build asks the next one. What
buildq cannot see, you say with a label: `cluster_labels = gtk, gpu` on the helper.

**Your own work goes first.** A helper takes a build of another machine only while none
of its own builds waits, a place below `max_runs` is free and it is not paused. Then
the guest is a build like the others there, with all limits of that machine.

**When something breaks**

| What | Then |
|---|---|
| The helper or the network goes away | The build goes back into your queue, at its old place, and **runs again from the start**, here or on a third machine. A line says so. Output of the first run stays on your screen. |
| Your buildq is killed, or your machine goes away | The helper ends the build, at the latest after 20 s of silence. |
| The helper has another version of a tool, or no room | It says no, and the build asks the next machine or waits here. |
| Two versions of buildq with different protocols | Each says which one is older. The build stays here. |

So use `--anywhere` for commands that are safe to run twice: builds and tests whose
results are their output, their exit code and files. Not for a command that publishes
or deploys.

**Trust: read this once.**

- The code from `new` is a password. **Who has it can run any command, as you, on every
  machine that serves the cluster**, and can read the files that builds send. It is in
  the file `cluster-secret` beside the config file, readable only by you.
  `buildq cluster code` shows it again. It is never in a log or in the status.
- Without it, a machine in your network learns only that a buildq listens. Each
  connection is encrypted, and both sides prove that they know the secret (the Noise
  protocol, see [CLUSTER.md](CLUSTER.md)).
- To throw a machine out, change the secret: `buildq cluster leave` and `new` on one
  machine, `leave` and `join` on the others.
- A helper runs the builds with the rights of the user that started `serve`. On a
  machine with data of its own, make a user only for it.
- Code that you do not trust is never sent: the guard looks before, and a build with
  `--box` stays here.

**Settings**, in the config file of each machine:

| Name | Default | Meaning |
|---|---|---|
| `cluster_guests` | `max_runs` | most builds of other machines here at once; `0`: this machine only sends |
| `cluster_labels` | empty | what this machine has that a project can ask for |
| `cluster_name` | the host name | how the others call this machine |
| `cluster_peers` | empty | machines to ask directly, as `192.168.1.20` or `name:port`, for networks in which they do not find each other (two subnets, a VPN) |
| `cluster_port` | `47110` | the port: UDP for finding, TCP for the builds. If the TCP port is taken, `serve` uses a free one and tells the others |
| `cluster_bind` | `0.0.0.0` | the address on which `serve` listens |
| `cluster_broadcast` | `255.255.255.255` | where the announcements go |
| `cluster_dir` | `~/.cache/buildq/cluster` | the copies of the trees of others, each with its target folder |
| `cluster_keep_days` | `14` | a copy that nobody used for so long is removed |
| `cluster_min_free_disk` | `10G` | no guest is taken with less free disk |
| `cluster_env` | empty | more variables that may travel from this machine |

Each has a variable too, such as `BUILDQ_CLUSTER_PORT`. `BUILDQ_ANYWHERE=off` keeps
every build at home.

- A firewall on a helper must let UDP and TCP port 47110 in from your network.
- The first build of a worktree on a helper sends all files and compiles everything.
  The copy and its target folder stay, so the next one is fast. For builds without
  network (`CARGO_NET_OFFLINE`), run `cargo fetch` there once.
- A machine with several network cards announces itself only where the system sends
  a broadcast. Name the others in `cluster_peers`.
- `buildq --status` and `buildq top` show the machines, and the builds of this machine
  that are away.
- On macOS and Windows the program is built with the cluster, but only its parts were
  tested there, not a whole build from one machine to another. See "Not tested".

## The live view

`buildq top` fills a terminal or a tmux pane and refreshes each second. It takes
no thread and changes no running build.

| Key | What it does |
|---|---|
| `q`, Ctrl-C | end the view; the builds go on |
| `s` | open the settings |
| `p` | pause: no new build starts, running ones go on; `p` again goes on. It asks before a pause. |

In the settings, up and down choose a line. Left and right change the value, or
you type it. Enter saves, Esc cancels. Each line shows the value now, the new
one, and for which builds it counts. A value that a variable in the environment
fixes cannot be changed there. The view asks again if you lower `threads` by more
than half. No other key writes anything.

- A build has the name of its `--key`, or else of its folder.
- "compiling" and "linking" count the compilers and linkers that run now. With
  sccache, the waiting sccache clients are counted, because the compilers run
  under its server.
- In a low pane, less important boxes disappear.
- The charts begin when you start the view. One bar is the highest value in 5 s.
- "disk free" is for the disk of the folder in which you started it.
- The finished builds come from the run log. With `log = off` there are none.

`buildq top --once` prints one picture as plain text, for scripts. The variable
`COLUMNS` sets its width.

You can add a box with the output of your own command:

    top_command = "my-script --status"
    top_filter = job

It runs each 5 s and is stopped after 3 s. Escape sequences are removed.
`top_filter` shows only the lines that begin with this text.

## Settings

Without any setting, buildq fits itself to the machine. Settings are in
`~/.config/buildq/config`. A variable in the environment wins over the file.

    # ~/.config/buildq/config
    threads = 16
    min_free_memory = 4G

`buildq set` shows the values and where they come from. `buildq set NAME VALUE`
and the live view change those that are marked "set" below. They check the value,
keep your comments, and keep the last version as `config.bak`. Edit the file for
the others.

| Name in the file | Variable | Default | Meaning | Counts for |
|---|---|---|---|---|
| `threads` | `BUILDQ_THREADS` | number of processors | size of the pool for all builds together | set, running builds |
| `max_threads_per_run` | `BUILDQ_MAX_THREADS_PER_RUN` | a third of `threads`, at least 2 | most threads for one build while others run or wait | set, running builds |
| `disk_pressure_high`, `disk_pressure_low` | `BUILDQ_DISK_PRESSURE_HIGH`, `..._LOW` | `20%`, `5%` | the brake goes on at the high value and off below the low one; high = `off` for no brake | set, running builds |
| `memory_pressure_high`, `memory_pressure_low` | `BUILDQ_MEMORY_PRESSURE_HIGH`, `..._LOW` | `20%`, `5%` | the same for the memory | set, running builds |
| `pressure_high`, `pressure_low` | `BUILDQ_PRESSURE_HIGH`, `..._LOW` | | one value for both; the exact names above win | set, running builds |
| `disk_temp_high`, `disk_temp_low` | `BUILDQ_DISK_TEMP_HIGH`, `..._LOW` | `75`, `68` | the brake for a hot drive, in degrees Celsius from 20 to 110: on at the high value, off below the low one; high = `off` for no brake. Only on Linux | set, running and waiting builds |
| `max_runs` | `BUILDQ_MAX_RUNS` | a quarter of `threads`, from 2 to 8 | most builds at once; never more than `threads`. On Linux, with a scope, running builds above a smaller value stand still until it is their turn | set, running and waiting builds |
| `min_free_memory` | `BUILDQ_MIN_FREE_MEMORY` | `10%` | a new build starts only with this much free memory | set, builds that start later |
| `max_load` | `BUILDQ_MAX_LOAD` | twice the number of processors | while a build runs, a new one starts only when the load average of the last minute is not above this; `off` for no limit. Not on Windows | set, builds that start later |
| `min_free_processors` | `BUILDQ_MIN_FREE_PROCESSORS` | half of `max_threads_per_run` | while a build runs, a new one starts only when this many processors have nothing to do; `off` for no limit. Only on Linux | set, builds that start later |
| `first_after` | `BUILDQ_FIRST_AFTER` | `60` | a build that waited this many minutes counts as one with `--first`; it came earlier, so it goes before those that came later. `off` for never | set, waiting builds |
| `processors_per_run` | `BUILDQ_PROCESSORS_PER_RUN` | `off` | how many processors one build sees, also when it is alone. Only on Linux | set, builds that start later |
| `paused` | `BUILDQ_PAUSED` | `off` | with `on`, no new build starts | set, waiting builds |
| `scope` | `BUILDQ_SCOPE` | `on` | put each build in its own systemd scope, for the next four settings | builds that start later |
| `cpu_weight` | `BUILDQ_CPU_WEIGHT` | `50` | share of the processor when it is full; normal programs have 100 | builds that start later |
| `memory_high` | `BUILDQ_MEMORY_HIGH` | `60%` | above this, one build is slowed down | builds that start later |
| `memory_max` | `BUILDQ_MEMORY_MAX` | `70%` | one build never has more than this; the rest goes to swap, and when that is full too, Linux ends the build. Not on macOS; different on Windows | builds that start later |
| `swap_max` | `BUILDQ_SWAP_MAX` | `off` | most swap for one build; with `0`, a build that needs more than `memory_max` is ended at once | builds that start later |
| `makeflags` | `BUILDQ_MAKEFLAGS` | `off` | offer the pool to make and ninja too | builds that start later |
| `log` | `BUILDQ_LOG` | `~/.local/state/buildq/runs.log` | the run log, or `off` | a new buildq |
| `top_command` | `BUILDQ_TOP_COMMAND` | `off` | a shell command whose output `buildq top` shows | a new view |
| `top_filter` | `BUILDQ_TOP_FILTER` | empty | show only its lines that begin with this | a new view |
| `box_image` | `BUILDQ_BOX_IMAGE` | `off` | the image for `--box` | a new buildq |
| `box_args` | `BUILDQ_BOX_ARGS` | empty | more options for `docker run`, split at spaces | a new buildq |
| `box_dir` | `BUILDQ_BOX_DIR` | `~/.cache/buildq/box` | the files of the boxes; no `:` in the name | a new buildq |
| `box_program` | `BUILDQ_BOX_PROGRAM` | `docker` | the program for containers | a new buildq |
| `guard_trusted` | none | `off` | whose commits may run without a box; see "The guard" | a new buildq |
| `guard_base` | none | empty | the branches whose commits are all trusted | a new buildq |
| `guard_allow` | none | empty | commits that you have read | a new buildq |
| `dir` | `BUILDQ_DIR` | `/run/user/<your id>/buildq` | the shared state; no spaces in the name | a new buildq |

Sizes are written as `8G`, `512M`, `20%` (of the memory of the machine) or
`off` (no limit). `BUILDQ_CONFIG` names a different config file.

- **A new value reaches running builds in about 3 s.** With a lower limit, no
  compile step is ended. Threads come back as steps end.
- **A mistake in the file** does not stop a running build. It keeps its old
  values, and `--status` and the view say what is wrong. A new build stops with
  the message.
- An unknown name gives a note and nothing else, except one that begins with `guard`.
- Put `threads`, `max_threads_per_run`, `max_runs` and `dir` in the file, not in
  the environment of one terminal. All builds must agree about them.

The run log has one line for each build that ran: end time, wait time and run
time in seconds, exit code, key, folder, command. It contains your full command
lines, and only you can read it.

## Which programs share the pool

| Program | Shares the pool? |
|---|---|
| cargo, rustc | Yes. |
| GNU make 4.4 or later, ninja 1.13 or later, started directly | Only with `makeflags = on`. Older versions of make can stop with an error then, so it is off by default. |
| Test programs | No. They run with their own threads. The processor weight and the memory limit keep them fair. `processors_per_run` makes them smaller. |
| All other programs | No, but they wait in the queue, and the weight and the memory limit count for them too. |

## When the disk or the memory is the problem

Many large programs that link at the same time can stop a machine while the
processors are almost idle. More threads make that worse. Linux measures this
"pressure": the share of time in which all work stood still because it waited
for the disk or for memory. buildq looks at it four times each second:

- **Quiet machine** (both below their low value): a build that is alone may use
  the whole pool. It goes above `max_threads_per_run` slowly, one thread each
  0.2 s.
- **Some pressure**: no build goes above `max_threads_per_run`, and every build
  grows slowly.
- **Brake on** (one of them reached its high value, until it is below its low
  value again): no build gets new threads. Steps that run go on. Each build keeps
  one thread, so nothing stops. For a minute after that, builds are still careful
  as under "some pressure".

If your kernel does not measure pressure, `buildq --status` says so. Then there
is no brake, and `max_threads_per_run` also holds for a build that is alone. The
same is true when both high values are `off`.

## When a drive is too hot

An SSD that gets too hot slows itself down, sometimes to a few megabytes in a
second. Then all builds stand still, and the drive stays hot because they still
want to write. So buildq reads the temperature of the drives each 5 s:

- **At `disk_temp_high`** (75 C) the brake goes on. As with pressure, no build gets
  new threads, steps that run go on, and each build keeps one thread. Also, no new
  build starts while another one runs. One build can always run.
- **From `disk_temp_low` on**, builds are careful, as under "some pressure".
- **Below `disk_temp_low`** (68 C) it goes off, and waiting builds start. For a
  minute after that, builds are still careful.

`--status`, the view and the messages of a build say for example
`disk 78 C, brake ON`.

- buildq takes the hottest of all NVMe and SATA drives, also of one that no build
  uses. If you have a drive that is always hot, set the values higher.
- SATA drives have a value only when the kernel module `drivetemp` is loaded.
- Without a sensor, or with a value that makes no sense, there is no brake.
- Some drives get slow below 75 C, others only above 80 C. The data sheet of the
  drive, or `nvme id-ctrl` (the line `wctemp`, in kelvin), says where it begins.

## When the processors have too much to do

The pool counts the threads of compilers. Test programs, containers and programs
that somebody started without buildq are not in it. So buildq also measures the
whole machine:

- **Fewer than `min_free_processors` idle** (mean of 5 s, only on Linux): no new
  build starts while another one runs. A build that began in the last 10 s counts
  as if it needed as many again, so builds that wait do not start all at once.
- **Above `max_load`** (twice the number of processors) no new build starts while
  another one runs. Builds that run go on, with all their threads. One build can
  always run, so the queue never stands still because of other programs.
- **While the brake is on** for the disk or the memory, no second build starts either.
- **Otherwise** waiting builds start.

Many test programs start one thread for each processor that they see. Six of them
on 24 processors are 144 threads. With `processors_per_run = 12` a build and all
its programs see 12 processors. A new build gets those that the fewest running
builds use, so builds share processors only when there are not enough for all.
A build that is alone cannot use more either, so do not set it too low. A server
that a build starts (sccache) keeps the limit of that build: start it before.

`--status`, the view and the messages of a build say for example
`load 52.3: a new build waits until it is not above 48`.

- The load average is slow: it needs about a minute to show that something began
  or ended.
- Programs that run at a low priority (`nice`) count as much as all others. If you
  have many of those on purpose, set `max_load` higher.
- On Linux, programs that wait for the disk count in the load too. A processor
  counts as idle while its program waits for the disk.

## On macOS

Everything above works the same, with these differences:

| | Linux | macOS |
|---|---|---|
| Disk pressure | measured, with a brake | not measured, so there is no brake for the disk. The settings `disk_pressure_*` do nothing |
| Temperature of a drive | measured, with a brake | not read, so there is no brake. The settings `disk_temp_*` do nothing |
| Memory pressure | in percent | one of three levels: from "warning" on, builds are careful; the brake is on while the level is "critical". Of `memory_pressure_high` only `off` counts |
| Idle processors | measured, with a limit for new builds | not measured. `min_free_processors` does nothing |
| Processor weight and memory limit for one build | with systemd | none. `scope`, `cpu_weight`, `memory_high`, `memory_max` and `swap_max` do nothing |
| Free memory | `MemAvailable` of the kernel | free pages, file pages and pages that a program marked as not needed |
| A build that is killed with `kill -9` | its threads are free at once | its threads are free at once; the others notice it within 0.25 s |
| A busy build must give up a thread | after at most one more step | after about one more step, sometimes up to ten |
| Both buildq processes of a build killed in the same moment | the command ends | the command runs on, outside the pool |
| `make` of the system | GNU make 4.4 or later can share the pool | version 3.81, which cannot. With `makeflags = on` it starts as many steps as `threads`, outside the pool, so leave that off |
| Shared state | `/run/user/<your id>/buildq` | `~/.cache/buildq` |

- If you set something that does nothing, buildq says so at each start of a build.
  `buildq --status`, `buildq top` and `buildq set` say what is not measured.
- So on macOS nothing holds back many large links on a slow disk. Set `threads` or
  `max_threads_per_run` lower if you see that.
- Before each release the tests run on macOS 15 (Apple Silicon). Other
  versions are not tested.

## On Windows

Everything above works the same, with these differences:

| | Linux | Windows |
|---|---|---|
| Disk pressure | measured, with a brake | not measured, so there is no brake for the disk. The settings `disk_pressure_*` do nothing |
| Temperature of a drive | measured, with a brake | not read, so there is no brake. The settings `disk_temp_*` do nothing |
| Memory pressure | in percent | Windows says when memory is low (the brake is on) and when there is plenty (builds may grow). Between the two, builds are careful. Of `memory_pressure_high` only `off` counts |
| Load average | measured, with a limit for new builds | Windows has none. `max_load` does nothing |
| Idle processors | measured, with a limit for new builds | not measured. `min_free_processors` does nothing |
| Fewer processors for one build | no | no. `processors_per_run` does nothing |
| `memory_max` | the rest goes to swap; when that is full, the build is ended | counts memory and swap together. Windows refuses more, so the compiler reports an error, and buildq says why |
| `memory_high`, `swap_max` | work | do nothing |
| `cpu_weight` | 1 to 10000 | Windows knows 9 steps; 100 is the middle one, 50 is step 2 |
| Ctrl-C | goes to the command | the same. In the first half second of a command, buildq ends the build itself |
| `kill`, or "End task", for buildq | the build ends | the build ends at once, without a chance to clean up. A server that this build started, such as sccache, ends too |
| Only the command is killed | what it started is ended too | what it started runs to its end, outside the pool |
| buildq notices a change | at once | within 0.05 s; it looks 20 times each second |
| `buildq top` | shows the folder of a build | not known for running builds; the finished ones have it |
| Tools that are `.cmd` files, such as `npm` | | found without the ending |
| Settings | `~/.config/buildq/config` | `%APPDATA%\buildq\config` |
| Run log | `~/.local/state/buildq/runs.log` | `%LOCALAPPDATA%\buildq\runs.log` |
| Shared state | `/run/user/<your id>/buildq` | `%LOCALAPPDATA%\buildq\run` |

- `top_command` runs with `cmd`, not with `sh`.
- WSL is Linux: buildq there and buildq in Windows do not know each other.
- Before each release the tests run on Windows Server 2025 (version 10.0.26100, x86-64).
  Windows 10 and 11, and ARM, are not tested. The tests do not cover the live view
  on Windows, only `buildq top --once`.

## With sccache

It works together. There are two things to know.

1. **Start the sccache server before the first build**, outside buildq, for
   example when you log in: `sccache --start-server`. If a build has to start
   the server, the server lives on inside the limits of that one build.
2. **The server has its own thread limit**: the number of processors that it
   sees when it starts. It does not know the pool. The pool still limits how
   many compilers run at once, but each compiler can use extra threads up to the
   limit of the server. If you leave `threads` at its default, both limits are
   the same, and there is nothing to do. If you set `threads` lower, start the
   server with the same number. This example is for 8 threads:

       taskset -c 0-7 sccache --start-server
       taskset -apc 0-$(($(nproc --all) - 1)) <pid of the server>

   The first line makes the server count 8 processors. The second line lets it
   use all of them again; the count stays. If you change `threads` later, the
   server keeps its number.

The server compiles outside the scope of the build. So the processor weight and
the memory limit of a build do not count for compilers that sccache runs.

## Limits

- **Linux, macOS and Windows only.** On other systems it does not build.
- **It never ends a step that runs, also not a link.** A build that is alone on a
  quiet machine can start as many links at once as the pool has threads, and the
  brake can only hold back what comes after them. If that is too much for your
  disk or memory, set `threads` lower.
- One pool for each user, not for the whole machine.
- **The cluster moves whole builds, not single compile steps.** One build is never
  faster than its one machine. A helper does not run a guest in a box, it has no copy of
  `.git`, and it cannot know which system libraries a build needs: say that with labels.
- The weight and the memory limit need systemd with a user session. Without it,
  buildq prints one line and runs the build without them.
- **Your own containers.** With `--box`, buildq does this for you. If you start one
  yourself, a command in it cannot see the pool, because the pool is a file of the
  machine. Normally the container does not get the variable `CARGO_MAKEFLAGS`
  either, and cargo uses its normal number of jobs. If you pass the variable but not
  the file, cargo prints a warning and does the same. So give such builds a fixed
  limit (`cargo build -j 4`). The container is also not in the scope of the build;
  use the limits of your container program.
- The container of a `--box` is not in the scope either, so `memory_high` does not
  count for it.
- The memory check is made only at the start of a build. It cannot know how much
  memory the build will need later.
- A build that you stop with Ctrl-Z keeps its threads until you continue it.
- Programs that start their own session, such as servers, are not stopped
  when you interrupt a build.

**Not tested:** Podman, rootless Docker, ninja, make older than 4.4, a kernel without
inotify, systemd that may not set the limits, the brake with a real overloaded
disk (the tests give it invented numbers; a real memory load was tried), and
the death of both buildq processes in the same moment. On macOS also: sccache, a
newer GNU make, a real high memory pressure, a drive that is really too hot, and
several large builds over hours.
On Windows also: sccache, GNU make, the live view, Ctrl-C from a real keyboard, a
real low memory, and several large builds over hours.
The automatic tests use pools of at most 4 threads.
The cluster: all its tests run several machines on one computer, over the loopback
address. Not tested: two real computers, a real broadcast in a network, a firewall, a
slow or lossy network, machines with different clocks, a helper with another system
than the caller, more than three machines, a tree with submodules, and the services of
launchd and of Windows. On macOS and Windows only the parts ran that need no second
machine (the protocol, the transfer of files, the texts), and those only in the tests
before a release.

## How it works, in short

1. The pool is a file with one lock for each thread.
2. Each build has a small pipe that cargo and rustc already understand, the "job
   server" of GNU make: take a byte before a step, put it back after.
3. buildq puts a byte into the pipe only after it has locked a thread for it.
4. The locks are file locks, so the system frees them when a build dies, even with
   `kill -9`.
5. Each build always has one thread, so it can always go on.
6. When another build wants more, builds above their fair share take bytes back
   as their steps end.
7. The queue is a table in the same file: `--first` before the others, then by
   arrival.
8. On Linux, a build runs in its own systemd scope with a processor weight and a
   memory limit.
9. Running builds look at the config file once each second.
10. There is no server. Each buildq does its part and ends with its command.

[DESIGN.md](DESIGN.md) has the details and the reasons. Two numbers from there,
measured on one machine with 24 processors: the brake was on 0.8 s after a real
memory load began, and with two release builds in a pool of 2 threads, the median
of the busy compiler threads was 2.

There is no table here that says how much faster your builds will be. That
depends on the builds. `bench/compare.sh` measures it: it runs your commands with
fixed limits and then with buildq, and shows the total time, how idle the
processor was, how much of the time all work stood still for the disk, and the
lowest free memory.

    printf '%s\n' 'cd ~/one && cargo build' 'cd ~/two && cargo build' > commands
    bench/compare.sh -r 2 -p 'rm -rf ~/one/target ~/two/target' commands

Turn sccache off for this, or empty its cache in the `-p` command. If not, the
second measurement only reads the cache.

## License

Copyright 2026 NeoTech. Licensed under the [Apache License 2.0](LICENSE).
[CONTRIBUTING.md](CONTRIBUTING.md) says how to help.
