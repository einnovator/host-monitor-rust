# TaIQ Host Monitor (Rust)

A single native binary for inspecting a host, VM, or container. It provides the
same `snapshot`, `watch`, and `serve` commands and JSON field names as
[`taiq-host-monitor`](https://github.com/einnovator/host-monitor-py) 0.1.
It needs no Python runtime on the monitored machine.

## Use

Download the archive for the target operating system from [Releases](https://github.com/einnovator/host-monitor-rust/releases), extract it, then run:

```sh
host-monitor snapshot
host-monitor snapshot --no-processes --hardware --gpu
host-monitor watch --interval 2
```

`snapshot` writes one compact JSON object; `watch` writes one per line. Use
`--environment vm|proc|docker|kubernetes|ate` to add a caller-supplied hint
without changing the detected environment. `snapshot --limit N` caps the
process list at 500. Process command lines are never included. The first
snapshot waits briefly to measure CPU usage. I/O rates need two snapshots, so
the first snapshot has no rate fields.

For a one-time remote snapshot over SSH:

```sh
ssh user@vm /path/to/host-monitor snapshot --no-processes
```

For repeated queries, start a loopback server on the VM and forward the port:

```sh
# On the VM:
HOST_MONITOR_TOKEN=secret host-monitor serve --host 127.0.0.1 --port 8765
# On your workstation:
ssh -L 8765:127.0.0.1:8765 user@vm
curl -H 'Authorization: Bearer secret' http://127.0.0.1:8765/api/snapshot
```

`GET /health` is public. `GET /api/snapshot` and `GET /ws` use bearer
authentication when a token is configured. A non-loopback listener requires
`HOST_MONITOR_TOKEN` or `--token`. The WebSocket accepts `interval` from 0.5
to 60 seconds and sends one JSON snapshot per frame. Both endpoints accept
`processes`, `hardware`, `gpu`, and `environment` query parameters.

The base metrics come from `sysinfo`: CPU, memory, swap, disks, network, and
processes. On Windows, native CPU counters also work when PDH performance
counters are unavailable. Disk I/O reports bytes, operation counts, and rates
on Windows, Linux, and macOS when the operating system exposes them. Linux
cgroup v1/v2 limits are reported separately from host usage.

`--hardware` adds CPU brand, advertised clock speed when present in the model
name, available temperature and fan sensors, and battery status. `--gpu` adds
NVIDIA live metrics through NVML and inventories other GPUs through the Windows
display registry, Linux PCI inventory, or macOS System Profiler. Hardware that
the operating system does not expose is omitted rather than reported as zero.

## Build and release

The monitor's `serve` command also listens for gRPC on HTTP port + 1 (8766 by
default). `--grpc-port` overrides it. The Bridge service is defined in
`proto/bridge.proto`; TaIQ tunnels it over SSH for VM monitoring.

```sh
cargo test
cargo build --release
```

Tagging a `v*` version runs the GitHub Actions release workflow. It tests and builds
Windows x86-64, Linux x86-64 (musl), macOS Apple Silicon, and macOS Intel
archives, then publishes them on the repository release page.
