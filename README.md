# MaximaPool

MaximaPool is a Maxima server for [STACK](https://stack-assessment.org/), the
question type for mathematical assessment in Moodle and other platforms.
STACK sends every piece of computer-algebra work to Maxima: validating and
grading a student's answer, rendering a question. MaximaPool answers those
requests over HTTP. It is a drop-in replacement for the earlier Java
MaximaPool and for goemaxima, and speaks the same protocol as STACK's
"server" connection.

What it does:

- **Pre-started processes.** It keeps a pool of Maxima processes ready, each
  started from a saved image with STACK's Maxima library already loaded. A
  request costs only its own evaluation, not the seconds it takes to start
  Maxima and load STACK.
- **Self-built images.** It builds those images itself, from nothing more
  than a copy of the STACK source code, and rebuilds them when it changes.
- **Several STACK versions at once.** Each endpoint, `/<name>/`, serves one
  STACK version with the newest Maxima version that STACK supports.
- **Self-tuning pools.** It sizes the pools itself from the request rates
  and the memory available. There is no pool size to configure.
- **One process per request.** Every process serves exactly one request and
  is then destroyed. Each runs in its own sandbox: its own user id, no
  network, a read-only file system apart from its own directory, resource
  limits, a system-call filter and a hard memory limit.

## Intended environment: a closed network

MaximaPool evaluates code derived from student input. The sandbox makes
that safe for the server it runs on, but the HTTP interface itself is meant
for STACK only, not for the internet:

- **Keep it on a closed network.** Put it on the same host as Moodle, or on
  a private network or VLAN that only the Moodle servers can reach. By
  default it listens on `127.0.0.1:8080` only; listening on another address
  is a deliberate choice in the configuration.
- **There are no user accounts or rate limits.** Anyone who can reach an
  endpoint can make it evaluate Maxima code, and use up its capacity.
  Optional HTTP Basic authentication per endpoint, and a firewall, limit
  who that is.
  Request bodies are limited to 2 MiB (`limits.max_request_body`), about
  half a megabyte more than the largest STACK request seen; raise it only if
  your questions really need more.
- **TLS is optional.** The server can terminate TLS itself, but on a closed
  network plain HTTP or a reverse proxy is the usual setup.
- **Nothing is logged by default.** Inputs and outputs are never logged,
  because they contain student answers.

## Requirements

- **Linux 5.12 or newer**, with **cgroup v2** (the unified hierarchy). These
  meet both:
  - Debian 13;
  - Ubuntu 22.04 and newer;
  - RHEL 9 and its rebuilds.

  RHEL 8 needs `systemd.unified_cgroup_hierarchy=1`.
- **systemd**, for the recommended installation, or **Docker**.
- **Root.** The server starts as root, sets up its sandbox, and then keeps
  only the capabilities the sandbox needs.
- **Rust 1.85 or newer** to build it. That is Debian 13's packaged `rustc`.
- **Maxima**, built on a Lisp that can save an image: SBCL, CLISP or GCL.
  - It must be a version that your STACK version supports; STACK lists them
    in its `settings.php`.
  - SBCL is preferred. It starts fastest, and only SBCL images can use the
    fork spawner, which starts workers several times faster with a fraction
    of the memory.
  - Distribution packages are usually built on GCL. For SBCL, build Maxima
    from source; the Dockerfile's `maxima` stage is a working recipe.
- **A `C.UTF-8` locale** if an endpoint runs Maxima on CLISP. STACK needs
  Unicode text with UTF-8 input and output. MaximaPool runs every Maxima
  process with `LANG=C.UTF-8`, whatever the service's own locale. SBCL and
  GCL handle Unicode under any locale, but CLISP chooses its encoding from
  the locale. glibc 2.35 and newer have `C.UTF-8` built in. Every image
  build checks that Unicode text comes back intact and fails if it does
  not.
- **gnuplot**, for plots (`gnuplot-nox` is enough).
- **Memory:** a waiting worker needs about 15–25 MB, or under 10 MB with
  the fork spawner. Each worker may use up to 1 GiB while it evaluates.

## Installing with systemd

Build and install the binary, the configuration and the service:

```sh
cargo build --release --locked -p mp-server
sudo install -m 0755 target/release/maximapool /usr/local/bin/maximapool

sudo install -d /etc/maximapool/endpoints
sudo install -m 0644 packaging/maximapool.example.toml /etc/maximapool/maximapool.toml
sudo install -m 0644 packaging/systemd/maximapool.service /etc/systemd/system/
sudo install -D -m 0644 packaging/systemd/maximapool.sysusers /etc/sysusers.d/maximapool.conf
sudo systemd-sysusers
sudo systemctl daemon-reload
```

### Configuring

Edit `/etc/maximapool/maximapool.toml`. Every key is optional, and the
example file shows the defaults. Usually only these need changing:

```toml
listen = "127.0.0.1:8080"             # or a private address that Moodle reaches
admin_group = "maximapool-admin"      # who may run 'maximapool status' and 'reload'

[[maxima]]                            # one entry per Maxima installation
path = "/opt/maxima-5.49.0/bin/maxima"

```

If no `[[maxima]]` entry is given, `maxima` from `PATH` is used, with a
warning.

### Adding an endpoint

An endpoint is a directory below `/etc/maximapool/endpoints`, served at
`/<name>/`:

```text
/etc/maximapool/endpoints/stack-4.9/
    stack/               the qtype_stack directory of that STACK version: a copy or a symlink
    endpoint.toml        optional: pin a Maxima version or Lisp, set libraries,
                         authentication, the pool floor, the spawner
    maximalocal.mac      optional, see below
```

[`packaging/endpoint.example.toml`](packaging/endpoint.example.toml)
describes every `endpoint.toml` setting; copy it into the endpoint
directory as `endpoint.toml` and uncomment what you need. For example,
to pin Maxima 5.47.0 and require a password:

```sh
sudo install -m 0644 packaging/endpoint.example.toml /etc/maximapool/endpoints/stack-4.9/endpoint.toml
```

```toml
maxima_version = "5.47.0"

[auth.users]
stack = "$2y$10$..."   # from: htpasswd -nbB stack 'the password' | cut -d: -f2
```

In STACK, the same user and password go into *Server username:password*
as `stack:the password`.

The STACK source code is all an endpoint needs. STACK configures its
Maxima library through a file, `maximalocal.mac`, which a STACK site
writes from PHP. MaximaPool generates the same file from the STACK source
code, without PHP: the unit definitions and plot settings come from that
STACK version's code. Everything that depends on the site (paths, Maxima
version, gnuplot, per-process directories) is MaximaPool's own anyway.
For every STACK release from 3.5 on, the generated file matches what
STACK's own PHP writes. `maximapool check` reports for each endpoint
whether its file is generated.

To use a STACK site's own file instead, put it in the endpoint directory.
It is the file STACK shows on its healthcheck page (*Site administration →
Plugins → Question types → STACK → Healthcheck*). A supplied file always
takes precedence. Releases older than 3.5 need one, and so would a future
STACK whose file MaximaPool does not recognise; `check` says so.

A supplied file carries the units of the STACK version it was copied
from. When its unit definitions differ from the endpoint's STACK sources
(typically a file kept when the endpoint moved to a newer STACK), `check`
and every build warn, naming the units that differ. Remove the file to
have it generated, or replace it.

### Checking and starting

```sh
sudo maximapool check                                            # configuration, Maxima, endpoints
sudo systemd-run --scope -p Delegate=yes maximapool sandbox-check  # proves each isolation layer
sudo systemctl enable --now maximapool
systemctl status maximapool                                      # Status: "1 endpoint(s) ready"
maximapool status                                                # pools, rates, memory
```

The first start builds an image for each endpoint. That takes a minute or
so per endpoint, and requests queue until it is done.

### Pointing STACK at it

In STACK's settings, set the platform to *Server* and the Maxima server URL
to the endpoint, for example `http://maximapool.internal:8080/stack-4.9/`.
STACK's healthcheck page then confirms the connection. Each endpoint's
status page is at the same URL, opened in a browser. It shows the pool,
the image, and request statistics: outcomes, and the mean, largest value
and percentiles of the queue wait, evaluation time, and request and
response sizes. The same statistics are at `/metrics` for Prometheus,
as histograms. To run on a port below 1024, such as 80, set `listen`
accordingly; the packaged unit allows it, and the server gives up the
permission right after opening the port.

### After changes

After changing an endpoint or the configuration:

```sh
sudo systemctl reload maximapool        # or, as a member of admin_group:
maximapool reload [endpoint...]         # shows the progress
```

A reload rebuilds only the endpoints whose image would change. A changed
endpoint stops serving its old image at once, and requests wait for the new
one. The reload fails, with exit status 1, if any endpoint does not end up
ready.

## Docker

A Docker image is also available. It is built from
`packaging/docker/Dockerfile`, includes Maxima built from source for the
versions and Lisps you choose, and runs the same server:

```sh
docker build -f packaging/docker/Dockerfile -t maximapool .
docker run -d --name maximapool --cap-add SYS_ADMIN --security-opt apparmor=unconfined \
  --stop-timeout 70 -p 127.0.0.1:8080:8080 \
  -v /srv/maximapool/endpoints:/etc/maximapool/endpoints:ro \
  -v maximapool-state:/var/lib/maximapool maximapool
```

Full isolation in a container needs `CAP_SYS_ADMIN` and mounts allowed.
With Docker's default privileges, the namespace and cgroup layers must be
turned off, which weakens the sandbox. The systemd installation is the
better-isolated and better-tested option.

## Further documentation

- [`packaging/README.md`](packaging/README.md): installation in detail.
  - The systemd unit's hardening, and why some options must stay off.
  - Docker build options, and which privilege each isolation layer needs.
  - The smoke test.
- [`packaging/maximapool.example.toml`](packaging/maximapool.example.toml):
  every configuration key, with its default.
- [`packaging/endpoint.example.toml`](packaging/endpoint.example.toml):
  every per-endpoint setting.
- [`docs/metrics.md`](docs/metrics.md): every metric at `/metrics`, the
  values seen on test machines, and what an unusual value suggests.
- The source documentation, built with `cargo doc --workspace --no-deps --open`.
  - How a request is processed, step by step: the `mp-server` crate and its
    `http` module.
  - How workers are started and sized: `mp-pool`.
  - How they are isolated: `mp-sandbox`.
  - How images are built: `mp-maxima`.

## Licence

GPL-3.0-or-later. See the SPDX headers in each source file.

## Acknowledgements

This software was written by Claude, an AI model made by Anthropic, working
in Claude Code. The model was **Claude Opus 5.5** (`claude-opus-5-5`)
throughout; every commit in the history carries it as co-author.

Claude's part:
- It drafted the design by interviewing the maintainer about each
  decision.
- It wrote the code, the tests, the packaging and this documentation.
- It ran the unprivileged tests against real Maxima installations.

The maintainer's part:
- They made the design decisions and set the requirements.
- They reviewed the work.
- They ran the privileged tests, as root, under systemd and Docker.

Those privileged tests found several of the problems fixed along the way.
