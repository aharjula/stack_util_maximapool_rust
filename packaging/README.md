# Installing MaximaPool

Two ways to install it:
- **systemd service** (recommended): the full isolation, on the host.
- **Docker image**: Maxima for several Lisps included; full isolation needs extra container privileges.

## Requirements

- **Linux 5.12 or newer**, for `mount_setattr`.
- **cgroup v2** (the unified hierarchy).

These distributions meet both:
- Debian 13.
- Ubuntu 22.04 and newer.
- RHEL 9 and its rebuilds (kernel 5.14, systemd 252).

RHEL 8 boots with cgroup v1. It only works with `systemd.unified_cgroup_hierarchy=1` on the kernel command line, or with `cgroups = false`.

**Rust 1.85 or newer**, which is Debian 13's packaged `rustc`.

**Maxima**, built for a Lisp that can save an image: SBCL, GCL, CLISP or ECL.
- STACK lists the Maxima versions it supports in its `settings.php`.
- Distribution packages are usually built with GCL. For example, Debian 13's `maxima` is 5.47.0 on GCL.
- For SBCL, build from source. The Dockerfile's `maxima` stage is a working recipe.
- **gnuplot**, for plots.

## systemd

```sh
# Build (rustup's Rust, or: apt install rustc cargo build-essential)
cargo build --release --locked -p mp-server
# For development measurements, add --features startup-detail: the
# startup phases also by CPU use and by the forked child's own sandbox
# steps (each namespace separately). Many more series in /metrics.
sudo install -m 0755 target/release/maximapool /usr/local/bin/maximapool

# Configuration and endpoints
sudo install -d /etc/maximapool/endpoints
sudo install -m 0644 packaging/maximapool.example.toml /etc/maximapool/maximapool.toml
sudoedit /etc/maximapool/maximapool.toml     # [[maxima]] paths, listen, admin_group, ...

# Service and the admin group
sudo install -m 0644 packaging/systemd/maximapool.service /etc/systemd/system/
sudo install -D -m 0644 packaging/systemd/maximapool.sysusers /etc/sysusers.d/maximapool.conf
sudo systemd-sysusers
sudo systemctl daemon-reload
```

### Adding an endpoint

An endpoint is a directory below `endpoints_dir`, served as `/<name>/`.

```
/etc/maximapool/endpoints/stack-4.9/
    stack/               the qtype_stack directory (a copy or a symlink) of that STACK version
    endpoint.toml        optional: Maxima version or Lisp, libraries, auth, floor, spawner
    maximalocal.mac      optional: STACK's own, from its healthcheck page
```

Without `maximalocal.mac`, MaximaPool generates it from the STACK sources
(STACK 3.5 and newer); `maximapool check` shows which endpoints do.

Before starting the service, check the setup:

```sh
sudo maximapool check          # configuration, Maxima binaries, endpoints
sudo maximapool sandbox-check  # proves every isolation layer from inside
```

`sandbox-check` needs its own delegated cgroup to test cgroups. Run it as:

```sh
sudo systemd-run --scope -p Delegate=yes maximapool sandbox-check
```

Then start it:

```sh
sudo systemctl enable --now maximapool
systemctl status maximapool        # Status: "2 endpoint(s) ready"
```

The first start builds an image for each endpoint. That takes a minute or so per endpoint; requests queue until it is done.

### Reload

After changing endpoints or the configuration:

```sh
sudo systemctl reload maximapool    # or, as a member of admin_group:
maximapool reload [endpoint...]     # shows the progress
maximapool status
```

A reload:
- Rebuilds only the endpoints whose image would change.
- Stops serving a changed endpoint's old image at once.
- Fails (exit 1) if any endpoint does not end up ready.

To give a user access to `status` and `reload`:
1. Set `admin_group = "maximapool-admin"` in `maximapool.toml`.
2. Add the user to that group.

### Notes on the unit

- **Capabilities:** the server runs as root with 7 capabilities, and drops the ones its active isolation layers do not need.
- **Hardening:** the unit's hardening options leave the server's own sandboxing working. The ones it must not set are listed at the end of the unit file.
- **Moving directories:** if `state_dir` or `tmp_dir` move away from `/var/lib/maximapool` and `/run/maximapool`, add them to `ReadWritePaths=` (`ProtectSystem=strict`).
- **Worker uids:** the default range is `1900000000`–`1900000999`. They must belong to nothing else, because cleanup kills every process of a worker uid. The server warns at startup if the range overlaps users, subordinate uids or systemd's ranges.
- **SELinux (RHEL):** with the binary in `/usr/local/bin`, the service runs as `unconfined_service_t`. This is not tested yet.

## Docker

```sh
docker build -f packaging/docker/Dockerfile -t maximapool .
# Other versions or Lisps:
docker build -f packaging/docker/Dockerfile -t maximapool \
  --build-arg MAXIMA_VERSIONS="5.47.0 5.49.0" --build-arg MAXIMA_LISPS="sbcl clisp ecl" .
```

Maxima is built from source for every listed version and Lisp, which takes a while. The default Lisps are SBCL and CLISP.

**Source tarballs:** the build downloads each version from SourceForge. To use tarballs you already have instead, put them in `packaging/docker/sources/` as `maxima-<version>.tar.gz`.

**GCL is not in the image by default.**
- **Why:** GCL calls `personality()` (`ADDR_NO_RANDOMIZE`, `READ_IMPLIES_EXEC`), and Docker's default seccomp profile refuses those flags, so GCL segfaults at its first start.
- **What it needs:** a seccomp profile that allows those calls, `--security-opt seccomp=unconfined` or your own, both while building the image and when running it.
- **Recommendation:** for Maxima on GCL, the systemd installation is simpler.
- **What happens if you list it:** a build with `gcl` in `MAXIMA_LISPS` stops at once if GCL cannot run.

**Run it:**

```sh
docker run -d --name maximapool \
  --cap-add SYS_ADMIN --security-opt apparmor=unconfined \
  --stop-timeout 70 \
  -p 127.0.0.1:8080:8080 \
  -v /srv/maximapool/endpoints:/etc/maximapool/endpoints:ro \
  -v maximapool-state:/var/lib/maximapool \
  maximapool
docker exec maximapool maximapool status
docker exec maximapool maximapool reload
```

**Paths inside the container:**
- Endpoints go in `/etc/maximapool/endpoints`, as above. Symlinks must point inside the container.
- `/var/lib/maximapool` holds the built images; a named volume lets restarts reuse them.
- `/etc/maximapool/maximapool.toml` is the configuration. The image lists its Maxima versions there as `[[maxima]]` entries.

**What the server needs from the container:**
- **Be PID 1:** do not use `--init`. The server is its own init: it reaps orphaned processes and forwards signals.
- **`--stop-timeout 70`:** in-flight requests get 60 s after `docker stop`.

### Isolation layers and container privileges

| Layer | Needs | With Docker's defaults |
|---|---|---|
| `separate_uids` | `CAP_SETUID`, `CAP_SETGID`, `CAP_CHOWN`, `CAP_KILL`, `CAP_DAC_OVERRIDE`, `CAP_FOWNER` | works (default capabilities) |
| `seccomp`, `no_new_privs`, `rlimits` | nothing | works |
| `mount_namespace`, `pid_namespace`, `ipc_namespace`, `uts_namespace`, `net_namespace` | `--cap-add SYS_ADMIN`, and mounts allowed: `--security-opt apparmor=unconfined` (Docker's AppArmor profile forbids `mount`) | fails: turn them off |
| Maxima on GCL | `personality()` allowed: `--security-opt seccomp=unconfined` or a custom profile | GCL segfaults; use SBCL, CLISP or ECL |
| `cgroups` | a private cgroup namespace (the default on cgroup v2) and `--cap-add SYS_ADMIN` with mounts allowed, so that the server can make the read-only cgroup mount writable | fails: turn it off |

An enabled layer that cannot be applied stops the server at startup, naming the setting to turn off. The exception is cgroups, which only warn.

With Docker's default privileges, mount a configuration with:

```toml
[isolation]
mount_namespace = false
pid_namespace = false
ipc_namespace = false
uts_namespace = false
net_namespace = false
cgroups = false
```

What is lost without them:
- **No mount namespace:** workers can read everything in the container that their uid may read.
- **No pid namespace:** workers see each other's processes, though they cannot signal them.
- **No net namespace:** workers can reach the network.
- **No cgroups:** there is no hard memory limit per worker. A runaway Maxima can use the container's whole memory (`--memory` still caps the container).

Separate uids, seccomp and rlimits still confine each worker.

**Rootless Docker or Podman:** this is untested. A user namespace maps only a small uid range, so set `isolation.uid_range` inside it.

### Smoke test

```sh
sudo packaging/docker/smoke-test.sh /path/to/qtype_stack [/path/to/maximalocal.mac]
```

The script builds the image, then checks both modes in turn: all layers, and default privileges.
- `sandbox-check`, then readiness.
- A request, and a timed-out request with no zombie processes left after it.
- `status` and `reload`.
- A graceful stop.

Both modes use the fork spawner, the default, as the image's configuration
does. The script checks that the endpoint really forks its workers and that
a plot comes back from a forked worker, and runs `sandbox-check --fork`,
which repeats the sandbox checks through the mother. To check the exec
spawner instead, set `SPAWNER=exec` (with `sudo`, pass it as
`sudo SPAWNER=exec packaging/docker/smoke-test.sh ...`).
