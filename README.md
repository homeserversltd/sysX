![sysX — Declarative per-process cages in Rust](assets/hero.png)

# sysX

**Pre-release — not production-ready.**

**Declarative per-process cages in Rust.** SysX is a Rust control stack and PID-1 execution fabric that spawns every workload into a policy-defined environment you declare in schema. Namespaces (mount, network, PID, user), capability sets, cgroup v2 hard envelopes (CPU weight, memory, PIDs), and filesystem views (read-only root, `tmpfs` maps) are first-class inputs enforced before `execve` — not afterthoughts bolted on outside the supervisor.

## Why sysX exists

Traditional init systems inherit a black-box PID 1 and rely on PID files, wrapper scripts, and bolted-on limits.

SysX treats process isolation and lifecycle as data, not folklore. You can land a process in a minimal cage (no usable network view, no inherited filesystem beyond what you explicitly mount, privilege dropped before `execve`) or run a conventional service under hard CPU, RAM, and PID bounds using the same schema. Cleanup and observability stay tied to **cgroup v2 ground truth**.

## How it works

![How sysX cages a process: Declare, Cage, Limit, Watch](assets/how-it-works.png)

1. **Declare** — Write namespaces, capabilities, mounts, and limits in one `ServiceSchema` YAML file per service (see [`SCHEMA.md`](SCHEMA.md)). `sysx-compiler` forges them into a sealed `core.bin` boot artifact.
2. **Cage** — Namespaces, root view, and capabilities are set up before `execve`, with privilege dropped.
3. **Limit** — CPU, memory, and process-count caps are applied through cgroup v2.
4. **Watch** — `sysxd` tracks the service and cleans up by following the cgroup, not PID files.

## Repository layout

| Path | Role |
| --- | --- |
| `SCHEMA.md` | Every YAML key accepted by **`ServiceSchema`** |
| `sysx-schema/` | YAML → `ServiceSchema` with strict validation |
| `sysx-compiler/` | Compiler CLI and sealed `core.bin` forger |
| `sysx-runtime/` | Cgroup, namespace, and capability policy types and path helpers |
| `sysxd/` | Supervisor (reactor and lifecycle) |
| `sysx-cli/` | Operator CLI |
| `sysx-ipc/` | Binary IPC framing |
| `sysx-reaper/` | Process reaping |

## Build

```bash
cargo build
```

## Part of HOMESERVER LLC

SysX is an experimental systems-control project from **HOMESERVER LLC**, preserved alongside the **Sovereign 3** appliance suite at **[arpaservers.com](https://arpaservers.com)**.

## License

SysX is licensed under the **GNU General Public License v3.0**. See [LICENSE](LICENSE) for the full terms.
