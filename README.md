# maitred

Locks for agents' heavy work on one Mac. Each type of work (Xcode builds, iOS simulators,
Gradle, anything) has a lock: it runs only as many at once as the lock allows, and only while
the Mac has the memory and CPU to spare. The rest waits in line. macOS has no cgroups, so
maitred decides what may start rather than capping what is already running.

```
$ maitred status
memory: pressure normal, 21.4 GB available
cpu: 41% busy over the last 10 s
held for work just started: 6.0 GB, 6.0 cores

LOCK              IN USE  WAITING
ios-sim              2/3
xcodebuild           2/2
                          onboarding: all 2 xcodebuild locks are taken
heavy                4/4  (group)
```

## Install

```sh
curl -fsSL https://raw.githubusercontent.com/mikitahimpel/maitred/main/install.sh | sh
```

This puts `maitred` and its plugins in `~/.local/bin` and runs `maitred install`, which:

- writes `~/.config/maitred/config.toml` (kept if it exists),
- runs the daemon as a launchd agent,
- links `~/.local/bin/xcodebuild` to maitred, so every build takes the `xcodebuild` lock,
- adds a PreToolUse hook to `~/.claude/settings.json`.

`--no-launchd`, `--no-shims` and `--no-hook` leave a part out
(`curl … | sh -s -- --no-hook`).

To remove all of it, the programs included:

```sh
maitred uninstall           # --purge also deletes the config, the log and the simulator pool
```

With Nix and home-manager, use this flake's module instead; it does the same except the
hook, which goes in your Claude Code settings:

```nix
imports = [ inputs.maitred.homeManagerModules.default ];
maitred.enable = true;
maitred.settings.locks.ios-sim.capacity = 4;   # any key of config.example.toml
```

## Lock types

Every key is in [config.example.toml](config.example.toml), which is also the default config.

```toml
[defaults]                 # every lock type starts from these
capacity = 2               # how many may run at once
block_at = "warn"          # no new lock at this memory pressure or above
min_free_memory_gb = 2     # a new lock must leave this much memory available
max_cpu_percent = 85       # ...and keep the CPU at most this busy, in percent
memory_gb = 1              # what one instance is expected to take
cpu_cores = 1
warmup_seconds = 90        # how long that expected cost counts, until the CPU shows it
priority = 0               # higher goes first when several types wait for the Mac's load

[locks.xcodebuild]
capacity = 2
memory_gb = 6
cpu_cores = 6
group = "heavy"
shims = ["xcodebuild"]

[groups.heavy]             # one limit across several lock types
capacity = 4
```

A request for a lock is granted when, in this order:

1. no earlier request for the same lock is waiting,
2. the lock and its group have a free place, and fewer than `starts_at_once` instances of the
   lock are still in their warmup,
3. no request of a higher priority is waiting for the Mac's load,
4. memory pressure is below `block_at`,
5. the memory available, minus what work started in the last `warmup_seconds` is expected to
   take, minus this lock's `memory_gb`, is at least `min_free_memory_gb`,
6. the share of the CPU that was busy over the last 10 seconds, plus the cores of recently
   started work and this lock's `cpu_cores` as a share of all cores, is at most
   `max_cpu_percent`.

Step 5 and 6 count recent work because a new build takes a minute to reach its full use of
memory and CPU: without it, five builds would start at once on an idle Mac. When nothing of
maitred's runs, a lock's own memory cost is left out and the CPU is not checked, so one big
job never waits forever on its own estimate or on other programs.

maitred measures the CPU's busy time rather than the load average: on macOS the load average
also counts threads waiting on disk, and it reads 7 per core while a third of the CPU is idle.

A lock type the config doesn't list works too, with the limits of `[defaults]`
(`allow_unlisted = false` turns that off).

## Taking a lock

- **Shims.** A command listed in a lock's `shims` and linked to maitred takes that lock
  whenever it runs. Callers don't need to know about maitred.
- **`maitred run <lock> -- <command>`.** The same for any command.
- **`maitred acquire <lock>`.** A lock held across many commands, such as a simulator for a
  whole task. It goes back on `maitred release <lock>`, when the agent process exits, or after
  `idle_release_minutes` without use.
- **The Claude Code hook.** Refuses a shell command that matches a `require` rule unless the
  agent holds that lock, and tells the agent to run `maitred acquire`. `touch` rules mark the
  lock as used.

A held lock belongs to the nearest ancestor process named in `owner_names` (the agent), or
else to the terminal session. When the daemon cannot be reached, commands run as if maitred
were not there: it must never be the reason work stops.

`maitred pause <task>` stops (SIGSTOP) the processes of a task's locks and `maitred resume
<task>` continues them.

## Plugins

A lock with a `plugin` starts and stops a real instance for each place, such as a simulator.
A plugin is a program of its own; maitred and the plugins know nothing of each other and meet
only in the interface, [`crates/maitred-plugin`](crates/maitred-plugin/src/lib.rs):

| Action | Environment | Does |
|---|---|---|
| `acquire` | `MAITRED_SLOT`, `MAITRED_TASK` | Starts the slot's instance and prints `{"handle", "env", "message"}` as JSON |
| `release` | `MAITRED_HANDLE` | Stops that instance |
| `reconcile` | `MAITRED_HANDLES`, one per line | Stops instances maitred did not hand out (with `reconcile = true`) |
| `purge` | | Deletes everything the plugin created (`maitred uninstall --purge`) |

Every action also gets `MAITRED_LOCK` and the lock's `env` table, which carries the plugin's
own settings. Stdout holds only the JSON; everything else goes to stderr, which lands in the
log. A plugin in Rust implements the crate's `Plugin` trait and calls `maitred_plugin::run`;
one in any other language follows the table.

`plugin = "maitred-ios-sim"` names a program, looked up next to `maitred` and then on PATH; a
value with a `/` is a path, relative to the config's folder.

With `hand_over = true`, a released instance is not stopped while another request for the same
lock waits: that request gets the slot with the instance still running, so a simulator passes
between tasks without a shutdown and a boot. `acquire` must therefore accept an instance that
is already running. If the request has not taken it within two minutes (it may be waiting for
the Mac's load), the instance is stopped.

| Plugin | Does |
|---|---|
| [`maitred-ios-sim`](plugins/ios-sim) | A pool of iOS simulators, one per slot, reused across tasks |

## Files

- `~/.config/maitred/config.toml`: the config. The daemon reads it when it starts; after a
  change, `maitred stop` (launchd starts it again). Held locks are forgotten on a restart.
- `~/Library/Application Support/maitred/`: the socket, the lock file and `maitred.log`.
