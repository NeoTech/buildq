# Changelog

## 0.6.0

- A cluster: `buildq --anywhere COMMAND` runs on another machine of the network when
  this one is full. `buildq cluster new` and `join` make the machines members,
  `buildq cluster serve` lets one help, `buildq cluster service` starts that with the
  system. Off until a machine has the secret of a cluster. README.md, "Extra machines",
  says how, and what a stolen secret allows; CLUSTER.md says why it is built this way.
  New settings: `cluster_guests`, `cluster_labels`, `cluster_name`, `cluster_peers`,
  `cluster_port`, `cluster_bind`, `cluster_broadcast`, `cluster_dir`, `cluster_keep_days`,
  `cluster_min_free_disk`, `cluster_env`. A project says in a file `.buildq` which of
  its commands may go and what they need. New cargo feature `cluster`, with the crate
  `snow`; `--no-default-features` builds without it.

## 0.5.2

- `first_after`: a build that waited 60 minutes counts as one with `--first`, so newer
  builds with `--first` cannot hold it up for ever. Another time, or `off`, in the
  config file or with `buildq set`.

## 0.5.1

- The guard on Windows: the call in its message has the folder in a form that a shell
  understands. (0.5.0 was never published: this test failed on Windows.)

## 0.5.0

- A guard: code with commits of people that you do not trust runs only with `--box`.
  Off until `guard_trusted` is in the config file. A build that it refuses never
  waits in the queue, names the commit and the right call, and ends with exit code 122.
  New settings, only in the config file: `guard_trusted`, `guard_base`, `guard_allow`.
  It is against mistakes, not against an attacker: README.md says what it does not see.

## 0.4.0

- `buildq --box COMMIT` runs the command in a container (Linux, Docker), for code that
  you do not trust: only the files of that commit, no network, no logins. It waits in
  the queue as any other build, and the container ends with it. New settings:
  `box_image`, `box_args`, `box_dir`, `box_program`. `--clean` begins with an empty box.

## 0.3.0

- A smaller `max_runs` counts at once, also for builds that run already (Linux, with
  a scope): the newest ones stand still, give their threads back, and go on when it is
  their turn. `buildq --status` and `buildq top` show them as `frozen`. They keep their
  memory. A build goes on above the limit when another program waits for a file that it
  has locked.
- `buildq self-update` says on a Mac with an Intel processor that there is no program
  to download. Build it there with cargo.

## 0.2.1

- `processors_per_run`: a new build gets the processors that the fewest running builds
  use. Before, builds beside each other shared half of theirs while others were idle.

## 0.2.0

- Programs to download for Linux, macOS and Windows, and `buildq self-update`, which
  installs the newest one. `--check` only looks for it.
- A brake for a hot drive (Linux): `disk_temp_high`, `disk_temp_low`. Above the high
  value, builds get no new threads and no second build starts.
- `max_load`: while the load average is above it (twice the number of processors), no
  second build starts. It counts everything on the machine, also what is not in the
  pool, such as test programs and containers.
- `min_free_processors` (Linux): no second build starts while fewer processors than this
  have nothing to do. The default is half of `max_threads_per_run`.
- No second build starts while the brake for the disk or the memory is on.
- `processors_per_run` (Linux): one build and its programs see only so many processors.
  Test programs that start a thread for each processor then start fewer.
- macOS, on Apple Silicon and Intel. README.md says what is different there.
- Windows. README.md says what is different there.
- `buildq top` ends when its terminal is gone. It stayed, and used a whole
  processor.

## 0.1.0

First version.

- `buildq COMMAND`: all builds of one user share one pool of threads through the
  job server protocol of cargo and make. A queue with `--first` and `--key`.
- A limit for one build, and a brake when the disk or the memory cannot follow.
- A systemd scope for each build, with a processor weight and a memory limit.
- `buildq --status` and the live view `buildq top` (feature `tui`).
- `buildq set` and the settings in the view. Running builds take new values,
  also a new size of the pool. A pause for new builds.
