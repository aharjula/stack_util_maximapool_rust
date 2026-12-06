# MaximaPool (Rust) — Design

Status: agreed design, pre-implementation. Licence: GPL-3.0-or-later (all crates, SPDX headers).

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
    maximalocal.mac                  copied from STACK healthcheck page (alias: stackmaxima.mac, warns)
    stack/stack/maxima/...           STACK source of the supported version
    stack/settings.php               source of supported Maxima versions
    endpoint.toml                    optional: version/lisp pin, libraries, gnuplot, auth, overrides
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

## 9. Isolation (Q4, Q20, Q21)

All layers are on by default and each can be toggled (e.g. for unprivileged
Docker). The status page and log report which layers are actually active.

- A dedicated uid per live worker from a configured range (default
  61000-61999). Cleanup kills everything owned by that uid. Uids are handed out
  in rotation (a FIFO free queue, not lowest-free-first), so the same uid does
  not reappear in logs too soon. A uid whose cleanup failed is quarantined
  rather than reused.
- Namespaces:
  - mount: read-only system view plus a writable private temp dir.
  - pid, ipc and uts.
  - net: empty, so there is no network.
- seccomp deny-list (`ptrace`, `mount`, `bpf`, `keyctl`, …). `execve` stays
  allowed for gnuplot.
- `no_new_privs`.
- rlimits: `NPROC`, `FSIZE`, `NOFILE` and `CPU`. No `RLIMIT_AS`, because SBCL
  reserves a large dynamic space.
- One cgroup v2 child per worker: `memory.max` (default 1 GiB) and `pids.max`.
  An OOM is detected via `memory.events` and reported as 500 "memory limit".
  This needs a delegated subtree (`Delegate=yes`). Without one: a warning and no
  hard memory cap.
- The server starts as root or with `CAP_SETUID/SETGID/SYS_ADMIN/KILL`. All other
  capabilities are dropped.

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
- **Runtime adaptation (AIMD):** if the EWMA of startup time is more than 15%
  above the baseline, cut the limit by about 25%. If it stays near the baseline
  for about 60 s, raise it by 1.

## 11. Logging (Q36)

- Structured logging via `tracing` (text or JSON).
- Maxima inputs and outputs are never logged by default. They are personal data
  (student answers).
- Opt-in debug: dump failed or timed-out requests to the state dir, with
  count/age retention.

## 12. SBCL fork spawner — v1.1 (Q26)

- A pure SBCL implementation: a mother image with a forking loop using
  `sb-posix:fork`. In the child, `unshare` / `setuid` / seccomp / rlimits are
  applied via `sb-alien`. No goemaxima C shim.
- The same isolation conformance test suite runs against both spawners.
- Parallel-startup calibration is effectively moot in this mode. The mother's
  memory is accounted once.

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

- Controller unit tests use a fake `Spawner` under simulated time (deterministic).
- Integration tests in CI (Docker) run against real Maxima on SBCL, GCL and CLISP.
- Protocol compatibility: run STACK's `connector.server.class.php` response
  parsing against our responses.

## 14. Packaging (Q37)

- Primary target: a systemd unit with `Delegate=yes` and the capability set from §9.
- A Debian-based Docker image with SBCL/GCL/CLISP Maxima builds. Its docs list
  exactly which `--cap-add` / `--security-opt` each isolation layer needs, and
  what is lost without them.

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
