# MaximaPool (Rust) — Design

Status: milestones 1–7 implemented and verified (§15); milestone 8, the SBCL fork spawner (§12), implemented and verified. Licence: GPL-3.0-or-later (all crates, SPDX headers).

A process pool of pre-started, sandboxed Maxima processes serving STACK's server
connector protocol. Successor to `stack_util_maximapool` (Java) with automated
image building, self-tuning pool sizing and strong isolation.

Decision references (Qn) point to the design interview that produced this document.

---

## 1. Platform and stack

- Linux only; cgroup v2 assumed for limits and accounting (Q2).
- tokio + axum (hyper underneath); TLS via rustls, optional — reverse proxy is the
  expected deployment (Q1).
- Default listen address `127.0.0.1:8080`; network exposure is an explicit opt-in (Q25).

## 2. Configuration layout (Q24)

```
/etc/maximapool/maximapool.toml      global config
<endpoints_dir>/<name>/              one endpoint per directory  -> /<name>/
    maximalocal.mac                  optional: from STACK's healthcheck page (alias: stackmaxima.mac, warns);
                                     generated from stack/stack/cas/*.php when absent
    stack/stack/maxima/...           STACK source of the supported version
    stack/settings.php               source of supported Maxima versions
    endpoint.toml                    optional: version/lisp pin, libraries, gnuplot, auth, spawner, overrides
/var/lib/maximapool/<name>/          state: images, manifests, rewritten .mac, calibration, debug dumps
/run/maximapool/  (tmpfs)            worker temp dirs, admin socket
```

Global config contains: listen address / TLS, `endpoints_dir`, `state_dir`,
`tmp_dir`, Maxima binaries list, gnuplot command (default `gnuplot` from
`PATH`), isolation layer toggles, worker uid range,
per-worker memory cap (default 1 GiB) and pids cap, pooled-memory share (default
50%), queue wait limit (default 60 s), max request timeout (default 30 s),
ready-process max age (default 1 h), per-endpoint floor default (10), debug dump
settings.

Endpoint names: `[A-Za-z0-9._-]+`. Reserved: `metrics`, `healthz`, `readyz`,
`static` (Q35).

Configuration is never changed through HTTP. Changes take effect only on reload
or restart.

## 3. HTTP protocol (Q9, Q10)

Compatible with STACK's `connector.server.class.php` and goemaxima.

- `POST /<name>` or `/<name>/`, form-urlencoded:
  - `input` — Maxima code (required).
  - `timeout` — ms; default 3000 if missing; capped at configured max (default 30000).
  - `ploturlbase` — if not the literal `!ploturl!`, prepend `URL_BASE: "<value>"$`.
  - `version` — ignored; the endpoint path selects the version.
- Responses:
  - No files in `output/`: `200 text/plain;charset=UTF-8`, body = output.
  - Files present: `200 application/zip`, first entry `OUTPUT`, then each plot as
    `/<relative name>`.
  - Timeout: `416`, body = partial output.
  - Internal error / memory limit hit / failed build: `500` with short reason.
  - Queue wait limit exceeded: `503` + `Retry-After`.
- Optional per-endpoint HTTP Basic auth (argon2/bcrypt hashes in `endpoint.toml`);
  covers that endpoint's status page as well (Q25).

Details settled in M5:

- **Request parsing:** the body is parsed as urlencoded whatever the
  `Content-Type`; query parameters are a fallback, and the first occurrence of a
  field wins. A missing or empty `input` gives `400`. `timeout` may be
  fractional (STACK computes it from seconds); if it is not a non-negative
  number, the response is `400`, as in goemaxima.
- **Per-endpoint limit:** `max_request_timeout` in `endpoint.toml` overrides
  the global cap.
- **Body limit:** `limits.max_request_body`, 2 MiB by default (the largest STACK requests seen are about 1.5 MB; much larger is more likely an attack), reloadable. Enforced in the handler after authentication, reading at most the limit; `413` otherwise.
- **`500` bodies** are generic. Build errors are shown on the status page, never
  to the client.
- **`503`** carries `Retry-After: 10`.
- **Zip:** the zip entries are stored, not compressed. Plots in
  subdirectories keep their relative path.
- **`401`** carries `WWW-Authenticate: Basic realm="maximapool /<name>/"`, which
  STACK's `CURLAUTH_ANY` needs to choose Basic. curl first sends each request
  without credentials, so with authentication every STACK request costs one
  extra `401` (counted as `unauthorized`).
- **Password hashes:** they are checked when the endpoint is registered; an
  unknown format makes the endpoint fail. Successful verifications are
  remembered in memory, keyed by a SHA-256 of user, password and hash, because
  argon2 or bcrypt on every request would cost tens of milliseconds of CPU each.
- **Health check:** `?health=1` works with or without the trailing slash and
  requires authentication if the endpoint has it. Like goemaxima, it writes a
  file in the worker's directory and prints it back, and it is not counted as a
  request.
- **`/readyz`** returns `503` when there are no endpoints at all.
- **Logging:** a successful request is logged at debug level and any other at
  info level, with status, timeout and duration but never the input.

### Read-only GET pages (Q8, Q33, Q34)

- `GET /` — overview of all endpoints; auth-protected endpoints show only name + state.
- `GET /<name>/` — HTML status (pool sizes, rates, startup times, memory, build
  info, active isolation layers, last build error). `Accept: application/json` or
  `?format=json` gives JSON.
- `GET /<name>/?health=1` — real evaluation through the pool (goemaxima-compatible).
- `GET /metrics` — Prometheus.
- `GET /healthz` — process alive. `GET /readyz` — 200 iff all endpoints ready.
- No evaluation form on any GET page.

## 4. Endpoint lifecycle

States: `Building` → `Ready` | `Failed`; `Draining` during reload; removed → 404.

### Startup (Q19, Q27)
- HTTP port opens immediately. Requests start queuing at once.
- While building: requests wait up to the **queue wait limit** (default 60 s).
  The request's own `timeout` only starts once it holds a process.
- If the build fails, all queued and subsequent requests for that endpoint get
  `500` immediately until a successful reload.
- Build errors are logged at startup.

### Stopping
- On SIGTERM or SIGINT the server stops accepting connections. In-flight
  requests (including queued ones) get up to 60 s to finish, then the ready
  workers are killed. Worker directories left behind by a crash are removed at
  the next start (`<endpoint>-<pid>-<n>` whose server pid is gone).

### Reload (Q6, Q7, Q17, Q18)
- Triggered only through the admin Unix socket (`/run/maximapool/admin.sock`,
  mode 0660, admin group). No SIGHUP.
- CLI: `maximapool reload [endpoint...]` streams newline-delimited JSON progress
  and build errors. It exits 0 only if every affected endpoint reached `Ready`.
  `maximapool status` uses the same socket.
- Re-reads the global config too. Endpoints whose chosen binary changed are rebuilt.
- Changed endpoint: ready processes are drained at once. In-flight requests
  finish normally. **The old image is never used again.** Rebuild, then refill.
  Requests queue meanwhile. A failed build gives 500s (fail closed).
- Unchanged endpoints are untouched. New directories become new endpoints.
  Removed directories are drained and then return 404.

Implementation (M6):

- **Admin socket:** `admin_socket`, mode 0660, group `admin_group`, created in
  the privileged setup. A socket file that still answers means another server
  is running, which is an error; a stale file is replaced. The file is removed
  on exit.
- **Protocol:** one JSON request line per connection, `{"cmd":"status"}` or
  `{"cmd":"reload","endpoints":[...]}`. Answers are NDJSON events: `started`,
  `waiting`, `warning`, `error`, `endpoint` (`unchanged`, `settings-updated`,
  `added`, `building`, `rebuilding`, `removed`), `ready`, `failed`, `status`,
  and finally `done` with `ok`.
- **Client:** `maximapool reload [endpoints] [--json]` prints the events (raw
  with `--json`) and exits with `done.ok`. `maximapool status [--json]` shows
  every endpoint in full, including protected ones. Both take `--socket`.
- **Logging:** a reload continues if the client goes away. Every event is also
  logged, with the requesting uid.
- **One at a time:** reloads are serialised, and a reload sent during the
  startup builds waits for them.
- **Global config:** it is re-read on every reload. Settings fixed at start
  keep their old values and are reported as an error (so the reload exits 1):
  `listen`, `tls`, the paths, `admin_*`, `isolation`, `logging`, and the
  limits the sandbox derives its rlimits from (`worker_memory_max`,
  `worker_pids_max`, `max_request_timeout`, `build_timeout`). Everything else
  applies at once: the Maxima binaries, `gnuplot`, the pool settings, the
  queue and request defaults, `ready_max_age`, `max_concurrent_builds` and
  `[debug]`.
- **Deciding per endpoint:** the image fingerprint it would have now is
  computed without building, using the same inputs as a build.
  - Equal to the served image's fingerprint: `unchanged`, or
    `settings-updated` if only auth, `max_request_timeout` or the floor
    changed. Floors change without touching the workers.
  - Different, or the endpoint is failed or building: rebuild.
  - Cannot be computed (sources unreadable or unparsable, no usable Maxima):
    `failed` at once.
  - Every decision is applied before the first build starts, so no changed
    endpoint serves its old image while others build.
- **Recovery:** a reload after a fix finds the previous image on disk if the
  fingerprint matches it again (`up-to-date`, no build).

## 5. Maxima discovery and version selection (Q13, Q14)

- **Default binary fallback:**
  - If the global config defines **no** Maxima binaries, log a warning that a
    default will be tried, then use `maxima` from the `PATH` the server runs with.
  - If any binaries are defined, never look for a default.
  - In fallback mode, it is an error if no `maxima` is found in `PATH`. It is
    also an error if the binary found is not compatible with an endpoint. That
    means none of its versions is supported by that endpoint's `settings.php`,
    or it offers only Lisps other than SBCL/CLISP/GCL (e.g. ECL, CCL). The error
    surfaces like a failed build: in startup output and reload CLI output, and
    as 500s for the affected endpoints.
- For each configured binary, `maxima --list-avail` gives (version, lisp) pairs.
- Each pair is probed with `--use-version=V --lisp=L` and a batch that prints
  `?\*autoconf\-version\*`, `:lisp (lisp-implementation-type)` and
  `(lisp-implementation-version)`.
- Probe results are cached, keyed by binary path + mtime + size.
- Supported versions are parsed from `stack/settings.php` (the
  `admin_setting_configselect` array; `default` is ignored).
- Selection: the highest version that is both available and supported. Lisp
  preference is SBCL > CLISP > GCL.
- `endpoint.toml` may pin a version and/or Lisp.

## 6. maximalocal.mac rewriting (Q12, Q14, Q40)

Parsed with `stack_maxima_parser` (crates.io dependency). Edits are byte-range
splices on node positions (`MPPosition.startbyte..endbyte`). The splice helper is
kept local in `mp-maxima`, not upstreamed. `:lisp` lines are stripped or masked
before parsing. A parse failure fails the build with a clear error; there is no
regex fallback.

Rewritten:
- `file_search_maxima` / `file_search_lisp` entries are replaced by ours,
  pointing to `<endpoint>/stack/stack/maxima/` and `<state>/<endpoint>/logs/`.
- Inside `STACK_SETUP`:
  - `MAXIMA_PLATFORM` is forced to `"server"`.
  - `MAXIMA_VERSION_NUM_EXPECTED` / `MAXIMA_VERSION_EXPECTED` are set to the
    version actually selected.
  - `GNUPLOT_CMD` is set to the endpoint's `gnuplot` from `endpoint.toml` if
    given, else the global `gnuplot`. A bare name is looked up in `PATH`.
  - `URL_BASE` is forced to `"!ploturl!"`.
  - `maxima_tempdir` / `IMAGE_DIR` become calls `MAXIMAPOOL_WORK_DIR()` /
    `MAXIMAPOOL_OUTPUT_DIR()`. These are **functions**, not variables, because
    `stack_reset` in `stackmaxima.mac` runs `kill(allbut [functions])`. Each
    process gets them redefined, followed by `STACK_SETUP(true)` (see §8).
  - Everything else, notably the units block, is kept byte for byte.
- Trailing `load("stackmaxima.mac")`, `STACK_SETUP(true)` and the
  "STACK-Maxima started" print are removed. The build phase adds its own loads.
- Library loads (`load("stats")` etc.) are removed. The libraries loaded are
  `maxima_libraries` from `endpoint.toml` if set, otherwise **always** STACK's
  defaults (`stats, distrib, descriptive, simplex`), whatever the file loads.
  STACK is moving towards the same fixed set for every installation. Libraries
  the file loads beyond the defaults are reported in a warning. Optimised-install files
  should not be supplied, but they are accepted with a warning: their
  `STACK_SETUP(true)` is removed, and the build phase always loads
  `stackmaxima.mac` (found via the `stack/stack/maxima` search path) plus the
  libraries.
- Any other statement is kept, with a warning.

Generating the file (added 2026-12-06): an endpoint without `maximalocal.mac`
gets one generated from its STACK sources, without PHP (`mp_maxima::maximalocal`).
- The site-dependent parts are replaced by the rewrite anyway. What is left comes from the code of that STACK version: the unit lists (three PHP arrays in `stack/cas/casstring.units.class.php`) and the literal plot options in `stack/cas/installhelper.class.php`. The template has been unchanged since STACK 4.1.
- Verified against STACK's own PHP, run with stubbed Moodle functions, for every release tag: byte-identical (apart from the date line) for all 57 releases from 3.5 to the current development head. Releases before 3.5 have no unit definitions and are refused.
- The generator refuses a STACK whose `installhelper.class.php` sets an unknown `STACK_SETUP` variable or lacks the template's markers, so a future change cannot silently produce a different file. `maximapool check` runs the generator and reports this.
- A supplied file always takes precedence. When generating, the source fingerprint covers the two PHP files instead of `maximalocal.mac`.
- Unicode (added 2026-12-06): every Maxima process (probe, build, smoke test, worker, mother) runs with a cleared environment, a fixed `PATH` and `LANG=C.UTF-8` (`mp_maxima::process::maxima_env`). Measured: SBCL 2.6 and both GCLs read and write UTF-8 under any locale; CLISP chooses its encoding at every start from the locale and garbles non-ASCII under `C`, so baking `adjust_external_format()` into an image would not help it. The smoke test checks `slength(sconcat("äöũé", unicode(8704))) = 5` and the text coming back intact, and fails the build otherwise.
- A supplied file whose `stack_unit_*` lists differ from the sources' (an old healthcheck copy kept across a STACK upgrade, a problem seen with existing pools) gives a warning in `check` and in every build, naming the unit codes missing or extra. Checked across all release pairs: it warns exactly when the two releases' unit definitions differ.

## 7. Image building (Q15, Q31, Q32)

- Rebuild trigger: a content hash over the `stack/stack/maxima/**` tree,
  `maximalocal.mac`, `settings.php`, the binary identity (path, mtime, size),
  the version, the Lisp and its version, the rewritten text, the libraries, and
  the versions of our rewrite logic and manifest format. It is stored in a
  manifest beside the image.
- Build steps follow `connectorhelper.class.php`. Load
  `maximalocal-build.mac`, which holds the directory functions, the rewritten
  text, `load("stackmaxima.mac")`, the libraries, and a final marker print. A
  missing marker means loading failed. The file name avoids a second dot,
  because Maxima's `load()` then picks the Lisp loader. Then:
  - SBCL: `:lisp (sb-ext:save-lisp-and-die "<img>" :toplevel #'cl-user::run :executable t)`; run `<img>`.
  - GCL: `:lisp (si::save-system "<img>")`; run `<img> -eval '(cl-user::run)'`.
  - CLISP: `:lisp (ext:saveinitmem "<img>.mem" :init-function #'user::run)`; run `<lisp.run> -q -M <img>.mem`.
- Builds run under the same isolation as workers (own uid and cgroup, no network).
  Timeout 5 min. At most 2 concurrent builds; endpoints with queued requests go first.
- Probing and builds set `MAXIMA_USERDIR` to an empty directory, so a user's
  `maxima-init.mac` cannot interfere. The image's run environment uses its own
  empty `userdir/`.
- Probe results are cached in `<state>/probe-cache.json`, keyed by binary path,
  mtime and size. Failed probes are not cached.
- State layout per endpoint: `images/<fp16>-<millis>/` holds
  `maximalocal-build.mac`, `build.log`, `smoke.log`, `userdir/`,
  `maxima-image[.mem]` and `manifest.json`, which is written last.
  `current -> images/...` is switched atomically by renaming a new symlink over
  it. Older images are then deleted; running processes keep their unlinked
  files. The most recent failure is kept in `images/failed/` with its logs.
- An exclusive `flock` on `<state>/<endpoint>/.lock` prevents concurrent builds
  of one endpoint.
- `maximapool build [endpoint...] [--force] [--json]` runs all of this from the
  CLI (endpoints one after another).
- Smoke test, all of which must pass for `Ready`:
  - The image starts.
  - `MAXIMA_VERSION_STR` matches the selected version.
  - `stackmaximaversion` matches the value in the endpoint's `stackmaxima.mac`.
  - A trivial `plot(...)` produces an SVG in `output/` (gnuplot works in the sandbox).

## 8. Workers: spawn, readiness, execution (Q3, Q11, Q16, Q23)

- Single-use, always.
- `Spawner` trait. v1 is the exec spawner. v1.1 adds the SBCL fork spawner (§12).
- Spawn: the worker uid from the pool. Fresh `<tmp>/<id>/{work,output}` owned by
  that uid. cwd = the temp dir. Isolation applied (§9).
- Readiness: send `MAXIMAPOOL_WORK_DIR():="…/work/"$ MAXIMAPOOL_OUTPUT_DIR():="…/output/"$ STACK_SETUP(true)$`
  (from the manifest's process setup), then print a random **startup nonce**. The process is ready when the nonce appears.
- Execution: optional `URL_BASE…$`, then the input, then a fresh random
  **completion nonce** print, then close stdin. The output is everything up to the
  nonce. Completion is when the nonce appears or the process exits.
- Timeout: kill the whole process tree (cgroup kill / uid sweep), respond 416
  with the partial output.
- Cleanup: the temp dir is removed immediately after the response or kill, and
  the uid goes to the back of the free queue. A startup sweep removes stale dirs.
  Cleanup runs on a blocking thread, not on the request path. It kills the
  worker, reaps the server's own child, and only then releases the
  confinement. An unreaped child is a zombie that still carries the worker uid.

## 9. Isolation (Q4, Q20, Q21)

Implemented in `mp-sandbox`. Each layer can be toggled in `[isolation]`.
**An enabled layer that cannot be applied makes startup fail**, naming the
setting to turn off. The one exception is cgroups, which degrade to a warning
and no hard memory cap (Q21). `maximapool sandbox-check` lists the active
layers and proves each one from inside (§13).

Every confined process gets a lease (`Confinement`). Dropping it kills
whatever is left, removes the cgroup, gives the writable directories back to
the server uid, and releases the worker uid. Commands are confined through
`Isolation::confine(cmd, profile, writable_dirs)`, and the first writable
directory becomes `HOME` and `TMPDIR`. Probes, image builds and smoke tests
already run this way.

Layers, applied between fork and exec in this order:
1. **cgroup**: the child writes itself into its worker cgroup's
   `cgroup.procs`. The descriptor is opened by the parent.
2. **Namespaces** (`unshare`): mount, ipc, uts (hostname `maxima`), net
   (empty, so no network) and pid. For pid, the child forks once more. The
   intermediate process drops to the worker uid, closes every descriptor and
   relays the grandchild's exit status. The grandchild is pid 1 of the
   namespace, so leftovers die with it.
3. **Mounts**: `/` becomes recursively private, then read-only and nosuid
   (`mount_setattr`, Linux ≥ 5.12). The writable directories are bind mounts
   that stay read-write. With a pid namespace there is a fresh `/proc`. The
   working directory is re-entered so it refers to the new mounts.
4. **Uid/gid**: a worker uid (gid = uid, no supplementary groups) from the
   range. Uids are handed out in rotation (default 1900000000-1900000999, a FIFO free
   queue rather than lowest-free-first), so the same uid does not reappear in
   logs too soon. The writable directories are chowned to the worker for the
   lease and back afterwards; during the lease they are private to it (mode
   0700, the previous mode restored after), so a worker cannot read another
   worker's files even though `tmp_dir` is traversable and the names are
   predictable. The child enters its working directory only after dropping
   to the worker uid, which is why the fork spawner's mother needs no
   `CAP_DAC_OVERRIDE`. The `private_dirs` check proves it with two workers
   running at once. Cleanup kills everything owned by the uid, via a
   forked helper that becomes the uid and calls `kill(-1, SIGKILL)`. A uid
   whose processes cannot be confirmed gone is quarantined, not reused.
   Zombies are not counted, since they run nothing. Quarantined uids are
   checked again at most every 30 s and return to the free queue once their
   processes are gone.
   The uids must belong to nothing else, since cleanup kills every process of
   a worker uid. The default lies in a range that systemd's table
   (UIDS-GIDS.md) lists as unused: above the subordinate uids that
   `useradd` hands out for rootless containers (`SUB_UID_MAX` 600100000) and
   the nspawn range, below 2³¹. At startup the server warns if the range
   overlaps `/etc/passwd`, `/etc/subuid` or a systemd range (DynamicUser
   61184-65519, homed, nspawn, foreign images). Uids that already have
   processes start in quarantine.
5. **rlimits**: `NOFILE`, `FSIZE`, `CPU`, `CORE`=0, and `NPROC` (only with
   separate uids, where it counts just that worker). No `RLIMIT_AS`, because
   SBCL reserves a large dynamic space.
6. **no_new_privs**, then **seccomp** last. It is a deny-list returning
   `EPERM`: ptrace, process_vm_*, mount family and new mount API, unshare,
   setns, bpf, keyrings, kexec, modules, perf, userfaultfd, handles, swap,
   reboot, acct, quotactl, syslog, fanotify, io_uring, vhangup, and on x86_64
   iopl/ioperm/modify_ldt/uselib and the x32 ABI. `clone` with namespace flags
   is denied. `clone3` returns `ENOSYS`, so libc falls back to `clone`.
   `execve` (gnuplot) and `personality` (GCL re-executes itself) stay allowed.
   A foreign architecture is killed. seccomp requires no_new_privs.

cgroup v2 layout, below the server's delegated cgroup (`Delegate=yes`):
`supervisor/` holds the server, `workers/w-<n>/` holds one worker each with
`memory.max`, `memory.swap.max`=0, `memory.oom.group`=1 and `pids.max`. Killing
writes `cgroup.kill`. An OOM is read from `memory.events`. Only the server
process moves into `supervisor/`. If anything else shares the cgroup (e.g. a
login session under plain `sudo`), cgroups are refused with an explanation;
use `systemd-run --scope -p Delegate=yes` for manual runs.

In a container with its own cgroup namespace (Docker's default on cgroup
v2), the server's cgroup is the namespace root `/sys/fs/cgroup`. It is
accepted when it is not the host's root (it has `cgroup.type`). If the
runtime mounted it read-only, the server clears the read-only flag of that
one mount with `mount_setattr`, which needs `CAP_SYS_ADMIN` and no AppArmor
mount restriction.

As PID 1 (in a container) the server forks first. PID 1 stays a minimal init
that reaps orphans and forwards signals to the server, and exits with its
status. `docker --init` cannot be used instead: tini would share the
container's cgroup. The server's own init is recognised (same executable,
its parent) and moves into `supervisor/` with it.

Limits per profile:

| | memory.max | pids.max | NOFILE | FSIZE | CPU |
|---|---|---|---|---|---|
| Worker (pool, smoke test) | `worker_memory_max` | `worker_pids_max` | 256 | 256 MiB | `max_request_timeout` + 60 s |
| Probe | `worker_memory_max` | `worker_pids_max` | 256 | 64 MiB | 120 s |
| Build | max(4 × worker, 2 GiB) | max(worker, 256) | 1024 | 4 GiB | `build_timeout` + 60 s |

The server needs `CAP_SETUID`, `CAP_SETGID`, `CAP_CHOWN`, `CAP_KILL`,
`CAP_DAC_OVERRIDE` and `CAP_FOWNER` for separate uids, and `CAP_SYS_ADMIN`
for namespaces. In practice it runs as root. `maximapool serve` does its
privileged setup while still single-threaded: cgroups, directories, binding the
port, and reading the TLS key. It then keeps only the capabilities the active
layers need: the bounding set is reduced (with `CAP_SETPCAP`), the ambient and
inheritable sets are cleared, and the effective and permitted sets are reduced.
Only then does the async runtime start, and its threads inherit the reduced
sets. The status page lists the capabilities kept.

Resource limits are applied after the worker ids are set, so they can only be
lowered: a configured value above the server's own hard limit becomes that hard
limit. Worker uids must be able to traverse to `state_dir`, `tmp_dir` and the
endpoint directories (o+x on every ancestor), which `build`, `serve` and
`sandbox-check` verify. `tmp_dir` is mode 0711, so workers can reach their own
directory without listing the others.

## 10. Pool controller (Q5, Q22, Q28, Q29, Q30)

No manual pool-size tuning.

- **Memory measurement:** worker footprint = PSS (`/proc/<pid>/smaps_rollup`).
  Available memory = `min(cgroup memory.max − memory.current, MemAvailable)`,
  sampled about every 1 s.
- **Budget:** pooled (ready + starting) processes target ≤ 50% (configurable) of
  memory. The rest is for in-use processes.
- **Per-endpoint target:** `max(floor, ceil(λ × T_startup × 1.5))`, where λ is the
  request rate (≈30 s moving average) and T_startup is the time to ready. Floor
  default is 10, at least 1. When the budget is short, floors are met first and
  the remainder is shared in proportion to λ. If even the floors don't fit, this
  is reported loudly.
- **Pressure:** stop spawning, then evict ready processes from the lowest-λ
  endpoint first, never below 1 per endpoint.
- **Ageing:** ready processes older than the max age (default 1 h) are retired.
- **Parallel startup calibration:** run once on the first ready image. Start at
  N=2 and step by 2, taking the median time-to-ready for each batch. Stop at the
  first N+2 that is ≥15% slower than N, which gives limit N. The pools fill
  normally meanwhile. The result is persisted in the state dir as a starting
  point for the next boot.
- **Calibration maximum (2026-12-11):** the search stops at 0.8 batches per
  CPU, rounded, at least 2 (`calibration_max`); the last step lands on it
  even when it is odd. Before, the maximum was 32. On a 6-CPU VM the
  calibration found no slowdown up to 32, probably because warm file caches
  made its startups cheap. Under a cheap load (`1+1;`, 8–64 clients), the
  same VM gave:

  | Limit | Startups/s | Evaluation, mean |
  |---|---|---|
  | 4 | 418–435 | 1.0 ms |
  | 5 | 468–493 | 1.3 ms |
  | 6 | 479–495 | 1.8 ms |
  | 8 | 500–520 | 2.8 ms |
  | 12 | 492–554 | 1.8–4.8 ms |
  | 32 | 500–522 | 1.8–5.0 ms; startups wait 40–50 ms for a mother |

  Throughput stops growing at 5 (0.83 per CPU). Higher limits only take CPU
  from evaluations. On the 32-CPU machine, 24 (0.75 per CPU) gave 9 % more
  than 18, with the sandbox setup twice as slow. A limit in
  `calibration.json` is never capped, whether set by hand or saved earlier:
  other hardware (SMT, fast IO) may do better than the x86 machines this
  was measured on.
- **No runtime adaptation (changed 2026-12-08):** the calibrated limit stays
  fixed. The first design cut the limit when startups ran more than 15 % above a
  baseline (the median of the first five startups) and raised it when they stayed
  near it. Measured on a 6-core pool, `maximapool_worker_startup_seconds` showed
  single forked startups ranging from 23 ms (p25) to 283 ms (p90), and two at
  once no slower than one (median 60 ms for both). With a baseline near 25 ms,
  two thirds of startups counted as slow on their own, so the limit was cut
  every 10 s down to 1 and requests queued; growth needed startups near the
  baseline for a minute, which never happened. Calibration, which compares batch
  sizes under the same conditions, stays.

Implementation details (M4, `mp-pool`):

- **Spawner trait:** `Spawner::spawn(endpoint, image) -> Worker` (ready), and
  `Worker::execute(self, req)` is single-use. Dropping a worker kills it and
  removes its directory. The controller is generic over the spawner and uses
  `tokio::time`, so it is tested with a fake spawner under a paused clock
  (`tests/controller.rs`). `tests/real_exec.rs` (ignored) runs the exec spawner
  and the pool against a real Maxima. With all four test Lisps, startup is
  25–65 ms and PSS is 17–40 MB per worker.
- **Capacity:** at each memory sample, capacity = available + the pool's own
  workers (ready ones as measured, starting and in-use ones as estimated). The
  pooled budget is `pooled_memory_share` of that. An endpoint's worker estimate
  is an EWMA of measured PSS, with a default until the first measurement.
- **Allocation:** floors are handed out round-robin, busiest endpoint first.
  The rest goes one worker at a time to the endpoint with the highest
  `λ / (extra + 1)` that is below its target. Queued requests count towards
  the target (`target ≥ waiting`).
- **One-worker guarantee:** if even the floors don't fit, every ready endpoint
  is still allowed one worker, and its first worker starts regardless of memory.
- **Spawning order:** endpoints with waiting requests first, then the largest
  shortfall. Each spawn is limited by the parallel startup limit and by the
  remaining budget.
- **Failures:** a failed startup backs off exponentially (2 s … 30 s) and is
  shown in the status (`last_spawn_error`).
- **Calibration:** it waits until no endpoint is building, since a build
  competes for the CPU; pools fill normally meanwhile. Each batch size is measured 3 times, and the median is taken
  over all samples. A step counts as a slowdown only if it is ≥15% slower **and**
  at least 5 ms slower. With images that start in about 25 ms, single batches
  differed by more than 15% from jitter alone. Batch timings are not used for
  the startup statistics, because the batches are oversubscribed on purpose.
  The result goes to
  `<state_dir>/calibration.json`; when that file exists, the saved limit is used
  and calibration is skipped. Afterwards, ready workers more than twice an
  endpoint's allowance are trimmed.
- **Generations:** `set_building`, `set_ready` and `set_failed` start a new
  generation. Old ready workers are killed, and late startups from an old
  generation are discarded, so an old image never serves after a reload.
- **Exec worker output:** the startup nonce and the completion nonce are printed
  with `print(sconcat(a, b))`, so the literal never appears in the input echo.
  Output past the startup nonce is kept for the request. On a timeout, the
  output read so far plus anything left in the pipe is returned. Plot files are
  everything left in `output/`, capped at 64 MiB, and the output is capped at
  64 MiB as well.

## 11. Logging (Q36)

- Structured logging via `tracing` (text or JSON).
- Maxima inputs and outputs are never logged by default. They are personal data
  (student answers).
- Opt-in debug: dump failed or timed-out requests to the state dir, with
  count/age retention. Each dump is a private (0600) JSON file in
  `<state_dir>/debug-dumps/`, holding the endpoint, outcome, timeout,
  `URL_BASE`, input and output.
- `[logging] level` is a `tracing` filter; `RUST_LOG` overrides it.

## 12. SBCL fork spawner — v1.1 (Q26)

Measured on a 4-core machine with the same image and readiness protocol, without the sandbox:

| | exec | fork |
|---|---|---|
| 1 worker ready | 35 ms | 7.5 ms |
| 8 workers ready in parallel | 81 ms | 19 ms |
| PSS of a waiting worker | ~17–20 MiB | ~6 MiB |
| of which private | 13 MiB | 0.6 MiB |

Decisions (2026-12-06):
- **Opt-in per endpoint.** `[pool] spawner = "exec" | "fork"` sets the default (`exec`). An endpoint's `spawner` overrides it. Endpoints whose Maxima is not on SBCL always use exec, with an info log.
- **Privileged mother.** One mother process per endpoint image runs the saved image as root. It keeps only `CAP_SETUID`, `CAP_SETGID` and `CAP_SYS_ADMIN`, and loads only the admin's STACK code. Untrusted input runs only in children, after they apply the full per-worker sandbox: the same uid, namespaces, rlimits, no_new_privs, seccomp and cgroup as exec workers.
- **Fallback to exec.** If the mother cannot start or dies, the endpoint keeps serving through the exec spawner with a warning. The mother is restarted with backoff.

How it works:
- **One sandbox plan, two executors.** `mp-sandbox` turns a confinement into an ordered list of operations: join the cgroup, unshare, fork for the pid namespace, mounts, chdir, hostname, ids, rlimits, no_new_privs, seccomp. Each operation carries its failure-report step code. The exec path runs the list in Rust between fork and exec. The fork path renders it as an s-expression and the mother's child interprets it with `sb-alien` system calls. Order and content have a single source, and the Lisp side does no policy.
- **Mother protocol.** The server spawns the image with a `SOCK_SEQPACKET` socket as fd 3 and loads `mother.lisp` (built into the binary). For each worker it sends one message: the plan and the environment as text, plus `SCM_RIGHTS` descriptors (stdin read end, stdout write end, the report pipe, and the worker cgroup's `cgroup.procs`). The mother forks with `sb-posix:fork` and replies with the pid. The child closes the control socket, makes the descriptors its stdio, runs the plan, closes everything else, rebuilds its Lisp streams and returns to the Maxima REPL. From there the readiness and execution protocol is the exec spawner's (§8).
- **Reaping.** The mother reaps its children (waitpid, polled). The server kills through the confinement (cgroup kill or uid sweep) and the pid, as for exec workers. A worker's exit shows as EOF on its stdout.
- **Memory.** The mother's memory is accounted once per endpoint. Pages a child shares with the mother stay charged to the mother's cgroup, so a worker's cgroup only sees what it writes itself. Parallel-startup calibration still runs but is mostly moot.
- **Lifetime.** A mother belongs to one image generation. A reload that changes the image stops the old mother along with the old image.
- **Conformance.** The same `mp_sandbox::conformance` checks run through the mother. In test mode the child ends its plan with `execve` of the check script instead of returning to the REPL. `maximapool sandbox-check --fork ENDPOINT` runs them for an endpoint's image.

Found while building it:
- **The mother must neither compile nor interpret.** Loading `mother.lisp` with the compiler touched about 60 MB of the image in the mother, and every page the mother touches is shared with, and charged to, its workers. Interpreted, it stayed small but allocated on every step, in the mother and in each child. So a throwaway run of the image compiles it to a fasl once per image (in `<tmp_dir>/<endpoint>-mother/`), and the mother loads that.
- **The forked child must be a single thread.** SBCL runs a finalizer thread, and `sb-posix:fork` restarts it on both sides of a fork. `unshare`, `seccomp` and `no_new_privs` act on the calling thread only, so that thread stayed in the host's namespaces without the filter. The conformance checks could not see this, because they `exec` a shell, which ends every other thread. The child now stops the finalizer thread, waits until the kernel lists one thread, runs its plan, checks again, and starts the thread afterwards, so the new thread inherits the sandbox (step `SingleThread` reports a failure). The fork into a new pid namespace is a plain `fork(2)`, because a thread cannot be started across that boundary: the intermediate process used to die on it, which left workers parented to pid 1. The mother lowers its capabilities with the thread stopped, for the same reason. The real-Maxima test checks that every thread of a forked worker has the filter, and fails without this fix.
- **Workers are cloned straight into their cgroups (2026-12-08).** The mother passes `:cgroup` (the worker cgroup's directory) and creates the child with `clone3(CLONE_INTO_CGROUP)`; the child then skips the plan's join. Startup metrics from a busy 6-core pool showed that the join, a write to `cgroup.procs`, was the largest single part of the startup tail: 16 ms on average, p99 300 ms, up to 2 s. Moving a running process takes the cgroup threadgroup lock for writing, which waits for an RCU grace period and holds back every fork meanwhile, the mother's included. A raw `clone3` bypasses glibc's `fork`, which also stores the child's kernel thread id in glibc's thread structure. Without that, signalling the main thread from another thread fails, and SBCL's GC dies with "cannot suspend thread: No such process" (measured). The clone therefore passes `CLONE_CHILD_SETTID` with the address of that field, as glibc's fork does. Its offset is glibc's own (720 on x86-64 glibc 2.41), so the mother finds the single offset that holds the thread id in both the main and the finalizer thread at startup. Otherwise it repeats `sb-posix:fork`: it stops the finalizer thread, disposes of dead thread structures, checks for other threads and calls `sb_posix_after_fork` in the child. Unlike `sb-posix:fork`, it does not restart the finalizer thread in the child, which would stop it again at once; that saves the child about 4 ms. If anything it needs is missing, or `clone3` fails once (for example before Linux 5.7), the mother forks as before and the child joins the cgroup itself. The first reply names the method, and the server logs it; a later fallback is logged as a warning. On the same 4-CPU machine with 6 request streams, ready time went from 24 to 11 ms on average (p99 200 to 75 ms).
- **Several mothers per endpoint** (`fork/mothers.rs`). With cloning into cgroups, the startup time on a busy 6-core pool (26 requests/s) was about 66 ms on average. 14 ms of that was waiting for the mother, and 18 ms was the fork itself (`mother_queue` and `fork` in `maximapool_worker_startup_phase_seconds`). The mother already answers right after the fork, and the child's sandbox steps and setup run while it forks the next one. The wait is therefore the forks themselves, one at a time, and doing more inside one mother would not remove it. Several mothers would: each has its own address space, so their forks do not contend for page tables or the mmap lock. Only the brief global `cgroup_mutex` of `CLONE_INTO_CGROUP` is shared. The cost is a mother per extra fork in flight: about 45–55 MB RSS, but about 9 MB PSS, since most of its pages are shared with the image. It is counted as image memory already. An installation at 70+ requests/s is unlikely to be short of that. It would not help with time spent waiting for a CPU.
  - **How it works.**
    - Every 5 s, the time the mothers spent forking is divided by the time they had: their busy share (`maximapool_mother_busy_ratio`, with `maximapool_mothers`).
    - Above 50 %, another mother starts. It starts in the background, one at a time, and takes forks only once it is ready.
    - A fork goes to the mother with the fewest requests in hand.
    - There are at most as many mothers as the calibrated parallel startup limit, and only one until the limit is calibrated.
    - When one fewer would have been busy less than 25 % of the time for 3 minutes, the newest is retired. Its workers live on: they are in their own session, and the kernel clears the death signal on fork. There is always one.
  - **Only if it helps.** On a machine whose CPUs are busy, forks of more mothers do not overlap; each just takes longer, and the busy share stays high. Locally (4 CPUs, 8 streams of cheap requests), the busy share alone added mothers up to the limit of 8. Throughput peaked at 3 (about 370 forks/s), and a fork took 8 ms with 4 mothers instead of 5. So the first full window after a mother joins is a trial. The mothers' capacity (their number divided by the mean fork time) must have grown by 10 %, or the new mother is retired again and none is added for 2 minutes. With the trial, the same run settled at 3 mothers: the 4th went from 526 to 500 forks/s of capacity. The wait for a mother fell from 17 ms to about 4 ms. When demand rather than the CPUs sets the load, the fork time stays flat and a mother passes.
  - **Measured with one endpoint (2026-12-09, cheap requests).**
    - **32-CPU bare metal (limit 18):** 6 mothers within 30 s, after which their busy share settled at 0.45. Throughput went from 412 to 760–816 startups/s, at 16 to 128 streams alike. The wait for a mother fell from 35 ms to 0.6 ms (p99 6 ms). The limit is now the CPUs (load average 35–42) together with the parallel limit. A startup takes about 20 ms, and 18 of them at once allow about 900/s. After the load ended, a mother was retired every 3 minutes.
    - **6-CPU VM (limit 4):** 4 mothers (the cap), 159–169 startups/s (76–83 with one mother, before the uid fix). Here, too, the CPUs and the limit are what bound it.
    - **The next tail:** creating the child's namespaces (`child_unshare`). On bare metal its p50 is 1.8 ms, but p90 is 17 ms and p99 25 ms, which makes up most of the tail of `ready`. On the VM, at a fifth of the rate, p90 is 5 ms. A likely cause is the kernel's global locks for namespace setup and teardown (network namespaces especially), contended at hundreds of namespaces a second.
- **One network namespace per mother (2026-12-09).** Timed one namespace at a time, the network namespace was 88–96 % of the child's namespace setup. On a 32-CPU machine at 800 startups/s it took 5.3 ms on average, with p50 1.4 ms but p90 16 ms and p99 24 ms. On a 6-CPU VM at 160/s it took 2.6 ms, p99 39 ms. The mount, UTS, IPC and PID namespaces took about 0.25 ms together. The likely cause is the kernel's global pernet lock: every new network namespace takes it, and so does cleanup, which runs in batches on a kernel worker. When the network namespace and seccomp layers are both active, the mother now creates one empty network namespace for itself when it starts (`Isolation::fork_mother_namespaces`), and its workers' plans leave `CLONE_NEWNET` out.
  - **Isolation from the host is unchanged:** the namespace has no interface, not even an active loopback, and a worker cannot add one.
  - **What one mother's workers share is the abstract Unix socket namespace,** so the seccomp filter now denies `socket()`. This was measured before relying on it:
    - Maxima 5.45 on SBCL, GCL and CLISP, 5.49 on SBCL, and Debian's 5.49 on GCL ran algebra, `system` and a `plot2d` to SVG through gnuplot under a filter that denied only `socket()`. All gave the same output as without it.
    - Without the filter, only CLISP created a socket: glibc asking nscd about a user, which falls back to the files.
    - GCL 5.49 uses `socketpair`, whose sockets have no address; it stays allowed.
    - The real-Maxima server tests now run with seccomp on, plot included.
  - **Measured after the change** (cheap requests, one endpoint):
    - **32-CPU machine:** 1037–1045 startups/s, up from 803–808. `child_unshare` went from 5.6 to 0.25 ms (p99 24 to 1.0 ms). `ready` went from 10 to 4.6 ms (p90 21 to 8.5, p99 29 to 9.9 ms). The pool now runs 8 mothers. The server uses 4.4 cores and the mothers 2.3.
    - **6-CPU VM:** 173–186/s, up from 156–161. `child_unshare` went from 3.0 to 0.35 ms (p99 41 to 4 ms), and `ready` from 12 to 9.5 ms (p99 85 to 66). The VM's CPUs remain the limit (load average 13–15).
  - **Fallbacks:** without seccomp, each worker keeps a namespace of its own. A mother that cannot create the namespace answers with an error instead of `:ready`, and the endpoint uses the exec spawner, whose workers create their own. `Mother::new` takes the sandbox, so a mother cannot be started without the namespaces its children's plans leave to it.
- **Exploratory startup metrics behind a build feature.** The startup phases split by CPU use (`on_cpu`, `waiting_for_cpu`, `blocked` and the mother's `fork_mother_*`) and the forked child's own steps (`child_*`, with `child_unshare_<namespace>`) are kept only when built with `--features startup-detail`. They help develop the spawner, but an operator can act on little of them, and they multiply the series a monitoring system has to store. Every build keeps `directory`, `confine`, `mother_queue`, `fork`, `exec` and `ready`, the mothers' count, busy share and CPU time, and the server's CPU time. Those show whether startups wait for a mother, for the CPUs or for the parallel limit. The mother does the same work in both builds: it always creates the namespaces one `unshare` call at a time and reports each step's time, and only the server's use of the report differs.
  - **Measured, 2026-12-09 (32-CPU bare metal, full isolation, cheap requests).** The first runs stopped at about 280 startups/s, with one mother or two. The cause was not the mothers: the server spent 7–10 cores, 90 % of it in the kernel. A perf profile put 74 % of that in the uid check after each worker, a scan of `/proc/<pid>/status` for all 981 processes on the machine. A worker whose cgroup is confirmed empty now skips that check and the helper fork (2d4fd66). With that fixed, the server uses 1.4 cores at 412 startups/s.
    - **One mother:** 412 startups/s at 16, 32 and 64 streams alike. A fork takes 2.4 ms, so the mother is busy 99 % of the time, and a startup waits 35 ms for it.
    - **Two mothers (two endpoints sharing the load):** 696–710 startups/s, +70 %. A fork took 2.6 ms, the wait for a mother fell to 13 ms, and the server used 2.8 cores.
    - **Conclusion:** forks of different mothers overlap almost perfectly up to at least 700/s. A single mother is the limit at about 400/s on bare metal (VMs: 55–80/s). This led to the mechanism above.
- **A small GC nursery in the mother.** SBCL collects every ~50 MB by default, so even small per-request allocations would spread over fresh pages. The mother collects every 2 MB; a child restores the image's value before it becomes a worker.
- **Measured** (real Maxima 5.49 on SBCL 2.6, no isolation, a pool of 3): 4.7 ms per startup instead of 28 ms; 0.7 MB private memory per worker instead of 13 MB; the mother about 54 MB resident.
- **Verified as root** (`sandbox-test/fork-check.sh`, 2026-12-06), under the packaged unit:
  - all 14 conformance checks pass through the mother, in the unit's own environment;
  - every thread of every worker, the finalizer threads included, has seccomp, no_new_privs and the worker's namespaces;
  - the mother holds exactly `CAP_SETUID`, `CAP_SETGID` and `CAP_SYS_ADMIN`, and the intermediate process stays the workers' parent;
  - GCL and CLISP endpoints fall back to exec; a timeout gives 416 and leaves no zombies; the stop is clean;
  - a forked worker uses about 8 MB PSS and 0.7–1.7 MB private memory.
- **The mother's memory is pooled memory.** `Spawner::image_memory` reports what an image holds apart from its workers, and for a forked image that is the mother's PSS. The pool samples it with the workers' memory and counts it in `pooled_memory` and in the capacity. Each worker's PSS already includes its share of the pages it has in common with the mother, so the sum counts every page once. With a pool of 3 on real Maxima, the fork pool held 56.6 MB, the mother's 15.4 MB included, against 68.9 MB for exec.

## 13. Workspace layout and testing (Q38)

```
stack_util_maximapool_rust/
  Cargo.toml              workspace
  crates/
    mp-config/            global/endpoint config, discovery, content hashing
    mp-maxima/            binary probing, settings.php parsing, .mac rewriting, image build + smoke test
    mp-sandbox/           isolation layers + conformance tests
    mp-pool/              Spawner trait, exec spawner, controller, calibration
    mp-server/            axum HTTP, admin socket, CLI (binary: maximapool)
  packaging/              systemd unit (Delegate=yes, capabilities), Dockerfile
```

- The minimum Rust is 1.85 (`rust-version`), the `rustc` of Debian 13. Clippy
  flags newer library items but not newer syntax (let-chains need 1.88), so
  check with `cargo +1.85 test --workspace`. The Docker image builds with
  Debian's own `rustc`.
- Controller unit tests use a fake `Spawner` under simulated time (deterministic).
- Integration tests in CI (Docker) run against real Maxima on SBCL, GCL and CLISP.
- Sandbox conformance (`mp_sandbox::conformance`) checks each active layer from
  inside: uid/gid and ownership hand-back, read-only mounts with a writable
  directory and working `/dev/null`, namespace identities (pid 1, hostname,
  only `lo`), `Seccomp: 2`, `NoNewPrivs: 1`, rlimit values, a file-size limit
  that is enforced, the cgroup path, an OOM kill that is noticed, and `kill()`
  reaching background processes. The same checks run in the test suite, in
  `maximapool sandbox-check`, and later against the SBCL fork spawner.
- Protocol compatibility: `mp-server/tests/protocol.rs` sends STACK-encoded
  requests to the real router with a fake spawner. It checks statuses, content
  types, the zip layout, timeouts, authentication and queueing.
  `tests/real_server.rs` (ignored) runs the `maximapool serve` binary against a
  real Maxima with raw HTTP requests. Manually checked as well: `curl --anyauth`
  as STACK uses it, and TLS with a self-signed certificate.

## 14. Packaging (Q37)

- Primary target: a systemd unit with `Delegate=yes` and the capability set from §9.
- A Debian-based Docker image with SBCL/GCL/CLISP Maxima builds. Its docs list
  exactly which `--cap-add` / `--security-opt` each isolation layer needs, and
  what is lost without them.

Implementation (M7), in `packaging/` (installation steps in its README):

- `systemd/maximapool.service`:
  - `Type=notify`: `READY=1` comes once the port and the admin socket are open, and `STATUS=` shows the endpoint states.
  - `ExecReload=maximapool reload`, so `systemctl reload` fails if an endpoint fails.
  - `Delegate=yes`, `TasksMax=infinity`, and a bounding set of the 7 capabilities.
  - `StateDirectory` and `RuntimeDirectory` with mode 0711.
  - Hardening that leaves the server's own sandboxing working: `ProtectSystem=strict`, `PrivateDevices`, `PrivateTmp` and others. The options it must not set (`RestrictNamespaces`, `SystemCallFilter`, `ProtectControlGroups`, `ProtectKernelTunables`, `ProtectHostname`, `LockPersonality`, `MemoryDenyWriteExecute`) are listed in the unit with the reasons.
  - `systemd/maximapool.sysusers` creates the `maximapool-admin` group.
- `docker/Dockerfile`, multi-stage on Debian 13:
  - The server is built with Debian's `rustc`, which keeps the 1.85 minimum honest.
  - Maxima is built from source for each version in `MAXIMA_VERSIONS` and each Lisp in `MAXIMA_LISPS` (default 5.49.0 on SBCL and CLISP). Debian 13 packages only a GCL Maxima, 5.47.0. GCL is not a default: it calls `personality()` with `ADDR_NO_RANDOMIZE` and `READ_IMPLIES_EXEC`, which Docker's default seccomp profile refuses, so it segfaults both in `docker build` and at run time unless seccomp is relaxed.
  - The runtime stage has the Lisps and `gnuplot-nox`. The server is the entrypoint and PID 1 (no `--init`).
  - The image appends a `[[maxima]]` entry for each version to its configuration.
  - Full isolation needs `--cap-add SYS_ADMIN --security-opt apparmor=unconfined`. Docker's default privileges need the namespace and cgroup layers turned off. The README has the table.
- `docker/smoke-test.sh` builds the image and checks both modes: `sandbox-check`, a request, a timeout with no zombies left, `status`, `reload` and a graceful stop.

## 15. Milestones (Q41)

1. Workspace skeleton, config loading, endpoint discovery.
2. Maxima probing, `settings.php` parsing, `.mac` rewriting, image build and
   smoke test. Usable standalone via `maximapool build`.
3. Sandbox layers and conformance tests.
4. Exec spawner and pool controller, with simulated-time tests.
5. axum server, protocol compatibility tests, status/health/metrics.
6. Admin socket, reload, CLI.
7. systemd and Docker packaging.
8. v1.1: SBCL fork spawner.

Milestone 7 verification (2026-12-06):
- **Docker image:** `packaging/docker/smoke-test.sh` passes in both modes. It checks the PID 1 init, the cgroup remount, every isolation layer with `--cap-add SYS_ADMIN --security-opt apparmor=unconfined`, the reduced mode, `status`, `reload`, a timeout with no zombies left, and a graceful stop.
- **systemd unit:**
  - With `User=root` and `NoNewPrivileges=yes` together, the server lost `CAP_SETUID`. `User=` is gone from the unit.
  - `ProtectHostname=yes` made every worker fail with EPERM (`sandbox-test/sandbox-diag.sh` bisected it). It is gone too.
  - Verified end to end with `sandbox-test/systemd-check.sh`: `Type=notify` readiness and status text, the 7 capabilities with no_new_privs and seccomp, the delegated cgroup with `supervisor/` and `workers/`, the admin socket for the admin group, `systemctl reload` (a broken endpoint fails the reload and leaves the service and other endpoints up), and a clean stop.
- **Failure reports:** a sandbox failure now names its step. `pre_exec` can only return an errno, so the child first writes the failing step's code to a close-on-exec report pipe. `Confinement::spawn_error` turns it into, for example, "sandbox step failed: setting the hostname (sethostname): Operation not permitted". This costs one descriptor per confinement.
