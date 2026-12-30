# Design

This file says why buildq is built as it is, and what was tried. The numbers are
from one machine with 24 processors that also did other work, with cargo 1.100,
sccache 0.17 and systemd 261. They show the behaviour, not the speed.

## 1. One pool, and no lost threads

cargo and rustc speak the job server protocol of GNU make: read a byte from a
pipe before a step, write it back after. The simple way is one named pipe for
all builds. Its fault: a build that is killed takes its bytes with it, for ever.

buildq separates the two jobs of that pipe:

- **The pool** is a set of locks on single bytes of one file (`state`), one for
  each thread. They are "open file description" locks: the kernel drops them
  when the last process that has the file open is gone. No cleanup can be
  forgotten, and no daemon is needed.
- **Each build has its own named pipe.** buildq puts a byte in only after it has
  locked a thread for it. Bytes can get lost with the build; the locks cannot.

Rules of the pool:

- Each build has one lock for the step that a client may always run without a
  byte. It gets this lock before it starts and keeps it to its end. So the sum
  over all builds never goes above the pool, and a build can always go on.
- buildq keeps one unread byte in the pipe as an offer. When it is read, it
  locks the next thread. More unread bytes go back to the pool.
- An offer that stays unread for 0.1 s goes back if another build wants it. The
  build asks again after 0.25 s, then after twice the time, up to 2 s. A build
  that links or runs tests therefore blocks only its own one thread.
- When a build has less than its fair share and wants more, builds above their
  share give back. The fair share is an equal part of what the builds that want
  nothing leave over.

**Taking a byte back from a busy build** needs a trick. A busy cargo sleeps in
`read` on the pipe. The kernel gives a returned byte to a sleeping reader at
once, so buildq would never see an unread byte, and the first build would keep
the whole pool until its end. A thread in buildq therefore also sleeps in `read`
when a byte must come back. The kernel wakes readers in their order, so the
thread gets a byte soon; up to four such threads wait at once. If it is not needed any more, buildq writes it back.

**No polling.** inotify reports reads and writes of the pipe, writes to the
state file, and also the close of the state file by the kernel after a
`kill -9`. A running buildq uses almost no processor time while
nothing changes (there is a test for it). Only the pressure (part 2) is read
four times each second, because the kernel tells ordinary users about it at most
every 2 s. If inotify is not available, buildq looks 100
times each second.

## 2. Too much pressure

A thread count alone is not enough. In the first real trial one build used 15 to
24 threads to link about 15 very large test programs at once. The machine stood
still: load 126, 65 % of the time waiting for the disk. A fixed limit of 6 for
each build had not shown this.

**A limit for each build.** The default is a third of the pool. Three builds
then fill it, and the largest share of one build is near the old limit that
worked (8 of 24). The price: when only two builds run, up to a third of the pool
can stay free. Half of the pool would avoid that, but 12 large links at once are
close to the case that failed.

**A brake** on the `full` value for disk and memory. On at 20 %, off below 5 %.
Each of the two has its own limits, because a machine can be slow at only one of
them.
On a busy but healthy machine we saw values below 1 %; in the bad case 53 %. While it is
on, bytes that come back are caught (part 1) and their threads are freed. So a
build that only passes the same threads from one step to the next is braked too;
to refuse additional threads would not be enough. The state goes into the shared
table, so a new build starts braked.

**avg10 is late.** It is an average over 10 s. buildq also takes the raw counter
of the kernel (`total`) and computes the value of the last 1 to 2 s; the larger
one counts. In a trial with a real load, held in a small scope of its own, the
brake was on 0.8 s after the load began, while avg10 still showed 0.0 %.

**Slow growth.** Above the limit for one build, and everywhere above the low
mark, a build gets one more thread each 0.2 s at most. For 60 s after the brake
was on, the same holds and nobody goes above the limit.

**What this does not solve:** all compiles are done and 24 links start at once.
A compiler links inside its own step. It asks nobody before that, and a running
step is never stopped. So a build that is alone on a quiet machine can still
have as many links at once as it has threads. After the first wave the brake
holds the rest back. With other builds beside it, the limit for one build
bounds the wave from the beginning. A complete answer is a gate before the
linker (a small wrapper that waits for one of a few "link" locks). It must
change the linker setting of cargo, and that can build everything again and
clash with a user's own linker setting. So it is not done.

Catching has a delay: readers that slept on the pipe before the brake went on
are still served first. The number of threads never grows meanwhile.

**A hot drive** has its own brake. An SSD without a heatsink can get so hot under many
builds that it writes only a few megabytes in a second, and then all builds stand
still. Pressure shows that late, when the drive is slow already. The temperature comes from /sys/class/hwmon, which every user
can read (`nvme` and `drivetemp`), each 5 s. On at 75 C, off below 68 C. The brake
does the same as the one for pressure, and one thing more: no new build starts beside
another one. A drive cools slowly, and each new build would bring more to write. One
build may always start, or a drive that never cools would stop all work.

All drives count, not only the one under the build. To find that one is not simple: a
folder can be on LVM, RAID or an encrypted volume over several drives, and the target
folder, the sources and the compiler cache can each be somewhere else.

The state file has a second bit for this brake, in the byte of the first one. Version
0.1.0 takes any value but 0 as "braked", so old and new builds can share one pool. An
old build does not look at the temperature itself.

`buildq self-update` replaces the program while builds run, so this holds for each new
version: it must read the records of the version before, and that one must read the new
records. A version that cannot do this needs another name for the state file.

## 3. sccache

The sccache server starts the compilers. It has its own job server, with as many
threads as the processors that it sees when it starts. It does not use the pool
of the client. Two release builds of six crates each, both started with buildq
at the same time, sampled every 20 ms:

| Pool | Threads of the server | Compilers at once, most | Busy compiler threads, median and 95 % |
|---|---|---|---|
| 2 | no sccache | 2 | 2, 2 |
| 2 | 4 | 2 | 4, 4 |
| 4 | 2 | 2 | 2, 2 |

So the pool limits the number of compilers, and the server limits the threads
that they use inside. The compiler threads of all builds together stay at or
below the limit of the server. With equal numbers, which is the default of both,
only the steps outside sccache (linking, build scripts) can come on top. Single
samples were higher in each row, also without sccache (up to 7): short moments
in which threads of a compiler hand over work.

If `threads` is lower than the number of processors, the server needs the same
limit. sccache has no setting for it, but it counts the processors that it may
use, so `taskset` at the start does it. `taskset -a` can widen the server again
later; the count stays (measured: median 2 and 95 % 2 with a server that was
started on 2 processors and then widened to 24).

The cache is not harmed by the changing pipe name: the second run of the same
two builds had 12 hits of 12.

The server must not start inside a build: it would stay in the scope of that
build, with its memory limit. buildq cannot repair that without special code for
one tool, so the README says to start it before.

## 4. Processor weight and memory limit

Test programs do not ask a job server. Each build runs in a transient scope
(`systemd-run --user --scope`) with a processor weight, not with fixed cores: a
weight does nothing while the machine has free time. Normal programs have
weight 100, a build has 50.

The weight shares the time, but it does not make a program smaller. One that starts
a thread for each processor kept 44 threads busy in a build that counted as one.
`processors_per_run` gives a build a set of processors (`sched_setaffinity`), and
such programs then start fewer threads. A build that starts takes the processors
that the fewest running builds may use, under the mutex, so that two that start
together do not take the same ones. Fixed places that overlapped by a half left a
quarter of a machine idle while three builds shared the rest. It is off by default,
because a build that is alone gets slower.

systemd-run and the command must not be mixed up: if systemd-run fails, buildq
goes on without a scope; if the command fails, that is the result. So
systemd-run starts a small helper (buildq itself), which reports through a pipe
that it is up, and then becomes the command. The command travels in a memory
file, because systemd-run may change `$` in arguments. The helper also looks if
its group really has the two limits, because systemd is silent when it may not
set them.

## 5. The queue

The same file has a table of 256 records. A record counts only while its lock is
held. Every decision is made under one more lock, the mutex. The order is:
`--first` before the others, then by arrival. After `first_after` a waiting build
sets the mark of `--first` in its own record. Its number in the order of arrival is
lower than those of the builds that came later, so it goes before them, and a stream of
`--first` cannot hold it up for ever. Older versions read the same mark, so all agree
on the order. The head of the queue starts when

1. fewer than `max_runs` builds run,
2. no drive is too hot, the brake is off, the load average is not above `max_load`
   and `min_free_processors` are idle, or no other build runs,
3. enough memory is available, and
4. a thread of the pool is free. For this the running builds above their share
   give one back.

A build that waits for its key, or that is stopped with Ctrl-Z, does not hold up
the ones behind it. Memory: a build needs some seconds until its memory shows.
So each build that started in the last 10 s counts as one more `min_free_memory`
that is needed. If memory is short and no build runs, the queue still waits, and
says so.

The idle processors come from the counters of the whole machine (`/proc/stat`), as
the mean of 5 s. This sees at once what the pool does not count: test programs,
containers, compile servers. The load average is a minute late, and by then several
builds have begun. A build that is younger than 10 s does not show in the numbers
yet, so it counts as one more `min_free_processors` that is needed. Waiting for the
disk counts as idle: for a full disk there is the brake, which also stops new builds.

The load average is a limit for the start only, and not a brake for running
builds: they are a part of the load themselves, and it is a minute late, so
threads would go away and come back in waves. Linux also measures pressure for the
processor, but on a machine that builds all day some program always waits for a
processor, so that number does not tell a full machine from an overloaded one. The
rule "or no other build runs" makes the limit safe: a load that buildq did not
cause, and that may never end, slows the queue down to one build at a time and
cannot stop it.

**Above the limit.** `max_runs` can become smaller while builds run. Each running build
counts the running builds that started before it. If these are `max_runs` or more, it
stops its scope with `cgroup.freeze` and gives back all threads but the first. Its
record still says "running", with a mark, so new builds wait and it goes on before
them. This also holds for older versions, which do not know the mark. When it goes on,
the steps that stood still need their threads again: buildq locks free ones, and for the
rest it keeps the next bytes that the steps write back.

A frozen build can hold a file lock, such as the one of cargo's target folder, that a
build before it waits for. Both would wait for ever. So buildq looks in `/proc/locks`;
if a program outside waits for a lock of the build, the build goes on, and is not
stopped again. Without a scope nothing is frozen, because others would stand still too.

## 6. Two processes, so that nothing is left over

`kill -9` cannot be caught, so somebody else must clean up. buildq is a *front*
(the process that the user started) and a *keeper* (its child: queue, locks,
command). Both are "child subreapers", so processes that lose their parent
inside the build come to them and not to init.

- Front killed: the keeper sees its end of a pipe close, kills the build, and
  only then lets the locks go.
- Keeper killed: the kernel kills the command (parent death signal), and the
  front kills the rest.
- Command killed or interrupted: the keeper ends the rest, first with SIGTERM,
  after 2 s with SIGKILL.
- Both killed in the same moment: the command dies, but compilers that already
  run finish their file.

Processes with their own session are left alone. Servers such as sccache do
that on purpose. When the command ends normally, background processes stay, as
in a shell.

All locks and pipes close when the command starts, so a server that the command
starts can hold nothing. Ctrl-C comes from the terminal to all processes by
itself and is not sent a second time; signals from `kill` are passed on. The
front ends the way the command ended, also by the same signal.

A build inside a build runs directly. If it waited for its own place, the outer
build could wait for ever. The variable that shows this (`BUILDQ_RUN`) counts
only while that build is alive, because a server or a terminal can inherit it.

## 7. Containers

The pipe is a file of the machine, so a container does not see it. cargo then
prints a warning and uses its normal job count.

`--box` mounts the pipe, and only that. The command of such a build is buildq
itself (`src/boxed.rs`): it copies the commit and starts `docker run`. So the queue,
the signals and the exit code work as always. What is different:

- The container is a child of the Docker service, not of the build. Both halves of
  buildq remove it by its name at the end. If both are killed, the next build in
  that box removes it by its label.
- A freezer holds only `docker run`. So the container is paused too, and the threads
  go back only after both stand still.
- The code can write to its box, so nothing there is trusted: the next build compares
  the files with the commit and follows no link. A file that has not changed keeps
  its time, or each build would begin again.
- The code can write to the pipe and put too many threads into it, or keep some. The
  pipe belongs to this build alone, the processors of the container are fixed, and
  all threads come back when the build ends. So that can only change the speed.

**The guard** (`src/guard.rs`) refuses a build without `--box` when the folder has
commits of others. What was decided, and why:

- It runs before the build has a place in the queue, and also for a buildq inside a
  build, because the script may have changed the folder.
- The repository is not trusted. Only `git rev-parse`, `for-each-ref` and `rev-list` are
  used: they read no aliases and start no pager, hook, diff or signature program, as
  `git log` can. All `GIT_*` variables are taken away, and local replacements of commits
  do not count.
- The commits are found with the ids of the trusted branches, not with their names, so a
  tag of the same name cannot take their place.
- `guard_allow` covers what is before a commit, but only on the way down from `HEAD`.
  Who has read the last state of a branch has not read each state before it.
- The three settings have no variable. A variable in the command is quickly typed, and an
  agent repeats what worked once.
- A name that begins with `guard` and is not known is a mistake, not a note: the guard
  would be off and nobody would see it. For the same reason, `guard_base` without
  `guard_trusted` is one.

Time, the middle of 21 runs with git 2.55, in a repository with 20,000 commits and 300
worktrees: 28 ms from the start of buildq to the refusal, of which 2 ms are the start of
the program. Without a trusted branch, git reads all commits, and it takes 223 ms.

## 8. The live view

`buildq top` and `--status` read the same data (`src/snapshot.rs`): the state
file, the unread bytes of the pipes, the run log and /proc. They only ask if a
lock is held and never take one, so a view cannot disturb a build.

The costly part is to count compilers and linkers, because it reads every
process. It is done at most each 2 s, and only while a build runs. The drawing
(`src/top.rs`) gets one plain value with everything in it, so the tests draw any
situation without a terminal.

The view writes in one case only: the settings and the pause write the config
file (part 9). It never talks to a build.

All text from outside loses its escape sequences and control characters before
it is drawn. The `top_command` runs in its own thread and its own process group.
The group is killed after the time limit and when the view ends.

## 9. New settings while builds run

There is no message to the builds. Each buildq looks at the time, size and
number of the config file once each second, in a loop that is awake anyway for
the pressure. A new file is used when it looks the same at two looks in a row,
because an editor may be in the middle of writing it. A new value therefore
counts after 1 to 3 s. If the file has a mistake, a running build keeps its old
values and marks this in its record, so that `--status` can say it.

**The size of the pool** is the hard part, because for a few seconds some builds
know the new size and others the old one. There is no moment at which all change
together, and none is needed:

- *Never more threads than the larger of the two sizes.* A thread is a lock on a
  number. A build only locks numbers below the size that it knows, and one number
  has one owner. So all locks together are never more than the larger size,
  whatever each build knows.
- *Going up* needs nothing else. The new numbers are free, and the builds that
  know them take them.
- *Going down*, no step is ended. Locks above the new size stay until their step
  ends. While there are any, a free number below the new size is not enough to
  take a thread: a build locks it, counts all locks, and lets it go again if the
  sum is more than the new size. It locks first and counts then, so of two builds
  that do this at the same time at least one sees the other. The sum falls with
  each step that ends, and what comes back is not given out again.
- *The first thread of each build* (the one that cargo may use without a byte) is
  one of these locks and is always counted. A build never gives it back, so a
  build can always go on and there is no deadlock. If more builds run than the
  new size has threads, each keeps this one thread, and the sum is above the new
  size until some builds end.
- *Moving down.* A build that has a lock above the new size changes it for a free
  number below, first locking the new one, then freeing the old one. The number of
  its threads does not change. While any lock is above the new size, no build
  keeps more than its fair share. Without this rule, a build whose only thread is
  above the size could wait for ever for a free number, while another one had
  more than its share. A test found this.
- *No lost thread.* The kernel still frees all locks of a build that dies,
  above and below the new size.

This holds only if all builds read the same size in the end. A build with its own
`BUILDQ_THREADS` keeps it. If its number is larger than that of the others, its
high locks make the others wait. `--status` shows how many builds use another
size.

**Writing the file.** `buildq set` and the view change only the value in its
line. The new text goes into a temporary file beside the real one (behind a
link, if the config file is one) and is renamed, so nobody reads half a file. A
lock on the folder puts two writers in order. The view also compares the file
with what it read when the settings were opened, and saves nothing if somebody
else changed it. An editor does not take the lock. A save by an editor in the
same few milliseconds could be lost; it is then in no copy.

The checks for a new value are stricter than those for reading the file: a file
from an older version or a larger machine must still work.

## 10. macOS

`src/sys/` has everything that depends on the system. The queue, the pool and the
views are the same code on both. The parts of Linux that macOS does not have:

**Locks.** macOS has open file description locks too (`F_OFD_SETLK`), with the same
rules: they belong to the open file and end with its last user. buildq tries one
at the start, and stops with a message if the file system refuses it.

**The pipe.** On macOS a named pipe has two ends inside, also for one descriptor that
reads and writes. The number of unread bytes is right only for a descriptor that
can do nothing but read, so buildq has one for that question.
Linux gives a byte that comes back to the reader that has waited longest. macOS
wakes all of them. So when a busy build must give up a thread, it starts at most one
more step on Linux, and on macOS about one on average, but sometimes up to ten.

**inotify.** kqueue reports writes of the state file. For the job server it reports
that there is new room in the pipe, which happens each time that a client reads a
byte. It does not report that the kernel freed the locks of a build that was
killed, so buildq looks at least each 0.25 s.

**Signals.** There is no signalfd. A handler writes the number of the signal into
a pipe. A signal that the caller ignores (`nohup`) stays ignored, also for the
command. buildq must not send Ctrl-C a second time, because the
terminal gives it to the whole group itself. Linux says who sent a signal. On macOS
that number was wrong in both ways in the CI: missing for some signals from `kill`,
and there for some Ctrl-C. So buildq does not use it. TERM and the USR signals never
come from the terminal and are passed on at once. INT, QUIT and HUP can, if buildq is
in the foreground of a terminal. Then the front tells the keeper what it got. If both
got the signal, it was the terminal, and the command has it already. If the front says
nothing, the keeper asks it, and the front reads all its signals before it answers. So
a slow machine cannot lead to a wrong result. If only one of the two has the signal, it
was `kill`, and the keeper passes it on after 0.2 s.

**Pressure.** macOS has no number for the time that is lost. It has a level for
the memory: normal, warning or critical. The brake is on while it is critical. It
does not wait for "normal", as the low mark on Linux would suggest: a machine with
little memory can stay at "warning" for hours, and a build would have one thread
all that time. While there is a warning, and for 60 s after the brake was on, no
build goes above the limit for one build. For the disk there is nothing.
buildq does not make up a number for it.

**Nothing left over.** A process that loses its parent goes to launchd, and nothing
tells later where it came from. There is also no signal for a child when its
parent dies. So front and keeper each have a thread that keeps a list of all
processes of the build: kqueue reports each fork and each end of a process that is
in the list, and the thread then adds the new children. With that list

- the front ends the whole build when the keeper is killed,
- the keeper ends it when the front is killed or the build is interrupted.

Weaker than on Linux are two cases. When both are killed in the same moment, nobody
is left, and the command runs on outside the pool. And a process that starts
another one and ends before the thread has looked can hide it.

**The start of a command** needs no helper, because there is no systemd-run between.

**make.** The `make` of macOS is version 3.81. It does not know `--jobserver-auth`.
With `makeflags = on` it reports no error. It takes only the `-j` from the variable
and starts that many steps, outside the pool (there is a test for it). `makeflags`
is off by default.

## 11. Windows

`src/sys/windows.rs` has all of it. Three things are simpler than on unix, and two
are weaker.

**Locks.** `LockFileEx` locks single bytes for one handle, and Windows frees them when
the process is gone. It has no question "is this locked?". So buildq takes a shared
lock for a moment to find out. Two that ask do not disturb each other. Somebody who
wants the lock in that moment tries again. The same handle can lock its own byte
twice, and the first unlock would then free the wrong one, so buildq remembers its
own bytes and never asks about those.

**The job server** is a semaphore with a name. cargo, rustc and GNU make for Windows
know that form of `--jobserver-auth`. Each build has a new name, because a server from
an old build can still have the old one open. The file `semaphore-<place>` tells the
name to `--status`.

**One process.** buildq puts itself into a job object before it starts the command.
Everything that is started after that is in the job from its first moment. Windows
ends all of it when the last handle of the job is closed, so also after "End task".
There is no front and no keeper. When a build ends by itself, buildq takes that rule
off, and a server that it started can stay. The job also has the memory limit and the
processor weight.

**Looking.** Windows tells nobody that a client took a thread from a semaphore, or that
a lock is free again. buildq looks 20 times each second. A test checks that this
costs almost no processor time.

**Ctrl-C** goes to all programs of the console. buildq waits for the command to end and
then ends what is left after 2 s. The console does not know a new program at once.
A Ctrl-C in the first 0.5 s may not reach the command, so then buildq ends it.

**What killed the command?** Windows has only a number for the end of a program, not a
signal. So buildq cannot see that the command was killed, and leaves what it had
started. On unix it ends that too.

## 12. The cluster

[CLUSTER.md](CLUSTER.md) has the design. What it changes in the parts above:

- **The queue.** A build that goes to another machine leaves its record, as a build that
  ends. If the other machine does not bring it to an end, it joins again with the number
  that it had. That is safe: the counter only grows, so nobody else has that number, and
  the build is in the table at most once because it left before. `leave` now also frees
  the lock of the record, as its last step: the files of the record are gone before
  somebody else can take it.
- **Nothing else.** A helper starts `buildq COMMAND` for a guest, so pool, brake and
  limits are the code above. The serve program only reads the table to count the builds,
  as `--status` does.
- **A build that may go** has one thread more while it waits: it asks the other machines.
  Without the secret file there is no such thread, no socket and no other file that is
  read; a test compares the threads and sockets of a waiting build.
- **The second buildq around a guest.** The serve program starts `buildq` for a guest
  through one more buildq, which holds a pipe to the serve program and ends the build
  when the pipe closes. So a serve program that is killed leaves no build behind, on each
  system and without a signal from the kernel.

## Not done

- One pool for several users.
- A pool for the threads of test programs. `processors_per_run` only makes each
  build smaller.
- Other systems than Linux, macOS and Windows.
