# maitred-ios-sim

A [maitred](../../README.md) plugin that keeps a fixed pool of iOS simulators, one per slot of
its lock, named `<prefix>-<slot>`. Tasks reuse the pool instead of cloning a simulator each,
which is what fills CoreSimulator's disk. `acquire` creates the slot's simulator if it is
missing and boots it; `release` shuts it down; `reconcile` shuts down booted simulators that
maitred did not hand out; `purge` deletes the pool.

```toml
[locks.ios-sim]
capacity = 3
plugin = "maitred-ios-sim"
hand_over = true

[locks.ios-sim.env]
MAITRED_SIM_DEVICE_TYPE = "iPhone 17 Pro"
```

| Setting | Does |
|---|---|
| `MAITRED_SIM_DEVICE_TYPE` | Device type of new simulators; default the newest iPhone Pro |
| `MAITRED_SIM_RUNTIME` | Runtime of new simulators; default the newest iOS |
| `MAITRED_SIM_PREFIX` | Name prefix of the pool; default `maitred-sim` |
| `MAITRED_SIM_KEEP` | Regex of simulator names that `reconcile` leaves running |
| `MAITRED_SIM_ERASE` | `1` erases apps and data on release; set `hand_over = false` with it |

`purge` deletes the pool from the Mac's real simulator set, whatever `HOME` is: a test run
needs a `MAITRED_SIM_PREFIX` of its own.
