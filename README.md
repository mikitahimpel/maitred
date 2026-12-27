# maitred

Seats agents' heavy work on one Mac. Each resource (iOS simulators, Xcode builds, anything a
plugin can start and stop) has a fixed number of slots. Work waits in line for a slot, and no new
slot is handed out while memory runs short. macOS has no cgroups, so maitred limits how many
things run at once rather than how much memory each one takes.

```
$ maitred status
memory: pressure normal, 41% free

RESOURCE          IN USE  WAITING
ios-sim              3/3  checkout-flow
xcodebuild           2/2  onboarding, settings-sheet

RESOURCE       TASK                       OWNER  SLOT   IDLE  STATE     HANDLE
ios-sim        tab-bar                    28364     1     3m  held      78E0…
xcodebuild     loading-state               3758     1     0m  running
```

## How work gets a slot

- **Shims.** `maitred shims` links `~/.local/bin/xcodebuild` to maitred. Every `xcodebuild` then
  waits for a slot, runs, and frees the slot when it exits. Callers don't need to know about maitred.
- **`maitred run <resource> -- <command>`.** The same for any command, explicitly.
- **`maitred acquire <resource>`.** A slot held across many commands, such as a simulator for a
  whole task. It is freed by `maitred release <resource>`, when the agent process exits, or after
  `idle_release_minutes` without use.
- **The Claude Code hook.** `maitred hook` refuses a shell command that boots a simulator
  unless the agent holds an `ios-sim` slot, and tells the agent to run `maitred acquire ios-sim`.
  Other simulator commands mark the slot as used.

A held slot belongs to the nearest ancestor process named in `owner_names` (the agent), or else
to the terminal session.

When the daemon cannot be reached, commands run as if maitred were not there: it must never
be the reason work stops.

## Pausing

`maitred pause <task>` stops (SIGSTOP) the processes of a task's slots, and `maitred resume <task>`
continues them. Paused slots don't count as idle.

## Plugins

A resource with a `plugin` starts and stops real instances. The plugin is any executable:

| Call | Environment | Does |
|---|---|---|
| `acquire` | `MAITRED_SLOT`, `MAITRED_TASK`, the resource's `env` | Starts the slot's instance and prints `{"handle", "env", "message"}` as JSON |
| `release` | `MAITRED_HANDLE` | Stops that instance |
| `reconcile` | `MAITRED_HANDLES`, one per line | Stops instances maitred did not hand out (only with `reconcile = true`) |

The plugin's stdout must hold only that JSON. Send everything else to stderr, which goes to the
daemon's log.

`plugins/ios-sim` keeps a pool of simulators named `maitred-sim-<slot>`, so tasks reuse them
instead of cloning a new one each time.

## Setup

With Nix and home-manager, take this flake as an input and turn on its module:

```nix
imports = [ inputs.maitred.homeManagerModules.default ];
maitred.enable = true;
maitred.settings.resources.ios-sim.capacity = 4;   # any key of config.example.toml
```

It installs the command, writes the config, links the shims and runs the daemon as a launchd
agent. Without Nix:

```sh
cargo build --release
mkdir -p ~/.config/maitred && cp config.example.toml ~/.config/maitred/config.toml
maitred shims
```

In `~/.claude/settings.json`:

```json
{
  "hooks": {
    "PreToolUse": [
      { "matcher": "Bash", "hooks": [{ "type": "command", "command": "maitred hook" }] }
    ]
  }
}
```

Any command starts the daemon when it is not running. `maitred stop` stops it, and it then
forgets its slots, so restart it only when nothing is held. Files: `~/.config/maitred/config.toml`,
and the socket, lock and log in `~/Library/Application Support/maitred/`.
