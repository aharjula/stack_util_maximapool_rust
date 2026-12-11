# MaximaPool metrics

`GET /metrics` returns the server's metrics in the Prometheus text format.
This page describes each one, gives the values seen on the test machines
below, and suggests what a value outside those ranges may mean.

The ranges are observations, not limits. They come from a few machines and
a synthetic load, so read them as orders of magnitude. A value outside them
is a reason to look closer, not proof of a fault. The theories are what
fitted the evidence when it was collected. Check them against your own
system before acting on them.

## The test machines and loads

| Machine | Description |
|---|---|
| **Large** | Bare metal: 32 CPUs, 128 GB, a desktop kernel, some unrelated load. All isolation layers. Parallel startup limit 18 (calibrated), later 24 (set by hand). |
| **VM** | A nested virtual machine on the large machine: 6 CPUs, all isolation layers, limit 4. |
| **Starved VM** | The same VM while its intermediate host had too few cores for it and the load generator together (8 cores for 10–12 virtual CPUs): a deliberately CPU-starved virtual machine. |
| **Small** | 4 CPUs, run unprivileged under `systemd-run --user`: cgroups only, limit 8. |

All of them used the fork spawner with SBCL images.

- **Cheap load:** closed-loop clients sending `1+1;` as fast as they get
  answers, 8–128 at a time. Each request uses a fresh worker, so this load
  measures worker startup: evaluation takes 1–3 ms.
- **Real load:** a set of real STACK questions on the starved VM.
  Evaluation then dominates, and the VM's CPUs were saturated (load average
  12–16 on 6 CPUs).

The best rates seen with the cheap load:

| Machine | Requests (= worker startups) per second |
|---|---|
| Large, limit 24 | 1100–1140 |
| Large, limit 18 | 1040 |
| VM | 418–435 (at its limit of 4: 4 / ~9 ms) |
| Starved VM | 160–186 |
| Small | 335–370 |

## Reading the metrics

- **Labels.** Per-endpoint metrics have an `endpoint` label: the
  endpoint's directory name.
- **Counters** (`_total`) only grow while the server runs. Use `rate()`.
- **Histograms** (`_bucket`, `_sum`, `_count`) are cumulative since the
  server started. Use `rate()` on them, and `histogram_quantile()` for
  percentiles. Time buckets start at 0.25 ms (0.25, 0.5, 1, 2, 3, 5,
  10 ms, …), so percentiles are meaningful down to about a millisecond.
  `_sum / _count` gives the mean.
- **Gauges** are the value at the moment of the scrape. A gauge that
  changes many times a second (workers starting, mothers' busy share) is
  only a sample. The status page of each endpoint (`/<name>/` in a browser)
  shows the same figures.

## The quick checklist

When something looks wrong, these questions usually locate it:

1. Are requests failing? `maximapool_requests_total` by `outcome`.
2. Are they waiting for workers? `maximapool_queue_wait_seconds` and
   `maximapool_requests_waiting`.
3. If they wait: is the startup limit, the CPU or the memory the bottleneck?
   - `maximapool_workers_starting` stuck at
     `maximapool_parallel_startup_limit`: startups are limited.
   - `maximapool_load_average_1m` well above `maximapool_cpus`: the CPU.
   - `maximapool_pool_allowed` below `maximapool_pool_target`, or
     `maximapool_floors_unmet` = 1: memory.
4. Which startup step is slow? `maximapool_worker_startup_phase_seconds`.

## Requests

### `maximapool_requests_total{endpoint, outcome}` (counter)

Evaluation requests by result:

| `outcome` | HTTP status | Meaning |
|---|---|---|
| `ok` | 200 | Evaluated; the output, or a zip with plots. |
| `timeout` | 416 | The evaluation ran out of its time (STACK's usual timeout reply). |
| `memory_limit` | 500 | The worker exceeded `worker_memory_max`. |
| `error` | 500 or 404 | The worker failed, the response could not be built, or the endpoint was removed while the request waited. |
| `unavailable` | 500 | The endpoint's image failed to build. |
| `queue_timeout` | 503 | No worker became ready within `queue_wait_limit`. |
| `bad_request` | 400 | No `input`, or an invalid `timeout`. |
| `unauthorized` | 401 | Missing or wrong credentials. |

**Seen:** only `ok` in every test run, at up to 1140/s on the large
machine.

**Outside the range:**

- **`timeout`**: usually the question itself (a hard simplification, a
  large plot). Many at once, on many questions, suggest a CPU shortage:
  evaluations then take longer than STACK's timeout allows. Compare
  `maximapool_execution_seconds` and the load average.
- **`memory_limit`**: a question that needs more than `worker_memory_max`
  (1 GiB by default), or a runaway evaluation.
- **`error`**: see the server log, which names the cause. With
  `logging.dump_failed_requests`, the failing input is saved.
- **`unavailable`**: the build failed: see the endpoint's status page, or
  `maximapool status`.
- **`queue_timeout`**: workers could not be started fast enough for a
  whole minute; see the queue section below. Occasional ones right after a
  reload are the rebuild.
- **`bad_request`**: a client other than STACK, or a misconfigured one.
- **`unauthorized`**: a wrong password in STACK's *Server
  username:password*, or someone probing.

### `maximapool_health_checks_total{endpoint, result}` (counter)

`GET /<name>/?health=1` checks, with `result` `ok` or `failed`. Each runs a
real evaluation through the pool, as in goemaxima.

**Seen:** none in the tests. A monitor calling it would see one per check
interval. **Outside:** `failed` means the endpoint could not evaluate:
compare `maximapool_endpoint_ready` and the request outcomes.

### `maximapool_queue_wait_seconds{endpoint}` (histogram)

Time from a request's arrival to holding a worker. This is MaximaPool's
own contribution to the response time. In a healthy pool it is near zero,
because a ready worker is waiting.

**Seen:**

- At an ordinary load, below a millisecond: a ready worker was waiting.
- With the cheap load, every request takes a worker that must be replaced,
  so this load measures how fast replacements can be made. The wait grows
  with the number of clients once startups are at their maximum rate:
  - large machine, limit 24: means of 9 / 51 / 106 ms at 16 / 64 / 128
    clients (p99 25 / 99 / 248 ms);
  - large machine, limit 18: 8 / 48 ms at 16 / 64 clients;
  - VM: 16 / 34 / 72 / 144 ms at 8 / 16 / 32 / 64 clients;
  - starved VM: 24 / 71 / 152 ms at 8 / 16 / 32 clients; 320–354 ms under
    the real load.

**Outside:** a wait of more than a few milliseconds outside a load test
means requests arrive faster than workers start. That can be a burst the
pool has not yet grown for (it sizes itself on the last 30 s of requests),
a parallel startup limit that is too low, a CPU shortage, or a memory
budget that does not allow enough ready workers. The startup metrics below
tell these apart.

### `maximapool_execution_seconds{endpoint}` (histogram)

Time the worker spent evaluating, from handing over the request to
receiving the result.

**Seen:** 1.0–3.0 ms mean for `1+1;` (p50 1.2, p99 10 ms on the large
machine). Real STACK questions take far longer, typically tens to hundreds
of milliseconds, depending on the question.

**Outside:**

- Growing on unchanged questions: a CPU shortage, since evaluation competes
  with everything else (compare the load average).
- Long tails on some questions: those questions (plots, `ev` loops).
- A sudden change after a reload: a different Maxima version or Lisp, or
  different libraries.

### `maximapool_request_size_bytes{endpoint}`, `maximapool_response_size_bytes{endpoint}` (histograms)

Request bodies, and responses (the output, or the zip with plots).

**Seen:** a few hundred bytes with the cheap load. Real STACK requests are
usually kilobytes to tens of kilobytes. The largest seen in production are
about 1.5 MB, which is why `max_request_body` defaults to 2 MiB.

**Outside:** requests near the body limit are worth a look at the question
behind them. Large responses are usually plots.

### `maximapool_request_rate{endpoint}` (gauge)

Requests per second, averaged over 30 s. The pool sizes itself from this.

**Seen:** 0 when idle, up to about 1100 in the load tests.

## The pool

### `maximapool_endpoint_ready{endpoint}` (gauge)

1 when the endpoint has a ready image. 0 while building or after a failed
build.

**Outside:** 0 for longer than a build takes (a minute or two, at most
`build_timeout`) means the build failed: see the status page.

### `maximapool_workers_ready`, `maximapool_workers_starting`, `maximapool_workers_in_use` (gauges, per endpoint)

Workers waiting for a request, being started, and evaluating.

**Seen:**

- Idle: `ready` equals the floor (10 by default, 30 on the test
  machines), with 0 starting and 0 in use.
- Under the cheap load: `ready` 0, `starting` at the parallel limit (24 or
  18 on the large machine, 4 on the VM), and `in_use` a few.

**Outside:**

- `ready` at 0 with requests waiting means the pool is short of workers.
- `starting` stuck at the limit for long means startups are the
  bottleneck.
- `starting` near 0 while requests wait points to memory or failing
  startups: check `maximapool_pool_allowed` and the server log.
- `in_use` that stays high with a low request rate means long evaluations.

### `maximapool_requests_waiting{endpoint}` (gauge)

Requests waiting for a worker. **Seen:** 0 except in load tests, where it
approaches the number of clients. **Outside:** see `queue_wait`.

### `maximapool_pool_target{endpoint}`, `maximapool_pool_allowed{endpoint}` (gauges)

The ready workers the controller wants, and how many the memory budget
allows. The target is the larger of the floor, `rate × startup time × 1.5`,
and the waiting requests.

**Seen:** both 30 (the floor) on the test machines, even under load,
because startups were fast enough (1100/s × 13 ms × 1.5 ≈ 21).

**Outside:** `allowed` below `target` means memory is short: see the memory
section.

### `maximapool_startup_seconds{endpoint}` (gauge)

A moving average of the endpoint's worker startup times, the "startup time"
in the target above.

**Seen:** 13 ms on the busy endpoint under load on the large machine, 48 ms
on an idle one. Idle and occasional startups look slower because they
include the CPU's and caches' wake-up. With the exec spawner, a single
startup took 25–65 ms on an idle test machine, depending on the Lisp.

**Outside:** see the startup section.

### `maximapool_workers_spawned_total{endpoint}` (counter)

Workers started. Every request uses up one worker, so its rate follows the
request rate plus the replacements for workers retired by age
(`ready_max_age`), by memory pressure and at reloads.

**Outside:** a rate well above the request rate means workers are being
thrown away: frequent reloads, or memory pressure (compare the memory
metrics).

### `maximapool_worker_memory_bytes{endpoint}` (gauge)

A moving average of the actual memory (PSS: shared pages divided among
their sharers) of the endpoint's ready workers.

**Seen (fork spawner):** 2.5 MB per worker on an idle endpoint with 30
ready workers; 8–12 MB on a busy one. A forked worker shares most of its
pages with its mother, so the figure falls as more workers share them.

**Outside:** with the exec spawner (non-SBCL images, or
`spawner = "exec"`) most of each worker's memory is its own: 17–40 MB
per worker was measured, depending on the Lisp. Much larger forked workers mean that
workers write to more of their memory before evaluating, which would be
worth reporting.

## Worker startup

How fast the pool can replace workers bounds the request rate it sustains:
roughly the parallel startup limit divided by the startup time (Little's
law). With a limit of 24 and 20 ms per startup, about 1200/s.

### `maximapool_parallel_startup_limit`, `maximapool_parallel_startup_limit_calibrated`, `maximapool_calibrating` (gauges)

How many workers may start at once, the value the calibration found, and
1 while calibrating (once, at the first ready image; the result is saved in
`state_dir`).

**Seen:** large machine 18 (raised to 24 by hand), VM 4, small machine 8.
Calibration takes a few seconds.

The calibration tries at most 0.8 parallel startups per CPU (5 on 6 CPUs,
26 on 32): beyond that, the test machines got no more throughput, only
slower evaluations. A limit set by hand in `calibration.json` may be higher.

**Outside:** a limit of 1 or 2 on a large machine means the calibration
ran while the machine was busy. The result is saved in
`state_dir/calibration.json`; delete that file and restart to calibrate
again, or edit the number in it. With the cheap load on the large machine, raising
the limit from 18 to 24 gave 6–9 % more startups per second, and doubled
the time to set up each worker's sandbox, so further increases give
little.

### `maximapool_worker_startup_seconds{endpoint, parallel}` (histogram)

Whole startup times, by how many startups were running when this one began
(itself included). `parallel="8"` means 8 or more. Calibration startups are
left out.

**Seen:** on the large machine under load, nearly all startups are `"8"`,
mostly 10–25 ms.

**Outside:** if the times grow steeply with `parallel`, the machine cannot
run that many startups at once, and the limit is too high.

### `maximapool_worker_startup_phase_seconds{phase}` (histogram)

Where startups spent their time, step by step, over all endpoints. The
standard build has six phases:

| Phase | What it covers |
|---|---|
| `directory` | Creating the worker's temporary directory. |
| `confine` | The server's part of the sandbox: the cgroup, a uid, ownership. |
| `mother_queue` | Waiting for a free fork spawner mother. |
| `fork` | The mother's fork, as the server sees it. |
| `exec` | Starting a fresh process (exec spawner only). |
| `ready` | From the fork to the worker reporting ready: the child's sandbox steps and Lisp's resumption. |

**Seen (means, p99 in brackets, in ms):**

| Phase | Large, limit 24 | Large, limit 18 | VM | Starved VM | Starved VM, real load |
|---|---|---|---|---|---|
| `directory` | 0.1 | 0.1 | 0.0 (0.6) | 0.1 | — |
| `confine` | 8.4 (21) | 4.5 (15) | 0.4 (3–3.6) | 1.3 (17–21) | — |
| `mother_queue` | 0.4–0.9 (5–9) | 0.2 | 0.1 (1.9) | 0.0–0.3 (0.2–7) | 42–49 (640–700) |
| `fork` | 4.0 (13) | 3.7 (10–11) | 3.0–3.2 (9.4) | 7.6–8.2 (60–65) | 37–50 (450–560) |
| `ready` | 4.9 (10) | 4.7 (10) | 3.9–4.1 (9.9) | 9.2–9.8 (61–69) | 66–81 (700+) |

The real-load column was measured before later improvements (several
mothers, one network namespace per mother); it shows the shape of a
CPU-starved machine rather than current values. The starved VM's long
tails, against the same VM's p99 of 10 ms once its host had enough cores,
show what a host short of CPUs does: look for steal time (`st` in `top` or
`vmstat`) inside a virtual machine whose startups have tails like these.

**Outside:**

- **`mother_queue`** over a few milliseconds: all mothers busy. Normally
  another mother starts (see `maximapool_mothers`). If the mothers are
  already at the parallel limit, or the CPUs are full, more forking
  capacity is not available.
- **`fork`** over about 10 ms: the mothers wait for a CPU. Check the load
  average and `maximapool_mother_cpu_seconds_total{state="waiting"}`.
  Very long forks (100 ms and up) can also come from a mother with a large
  heap, which is why mothers keep their memory small.
- **`confine`** growing with the rate while the CPUs have room: kernel
  contention on creating and removing cgroups. On the large machine it
  doubled from limit 18 to 24 and is now the largest step.
- **`ready`** long while `fork` is short: the child's own steps, which the
  detail build splits further (below). On virtual machines, the namespace
  steps grow most under load.
- **`exec`**: 25–65 ms is normal for the exec spawner on an idle machine.

#### Detail phases (`startup-detail` builds)

A server built with `--features startup-detail` adds 19 phases for
development. They split `fork` and `ready` by CPU use, and the child's
sandbox steps by namespace. Most installations do not need them; they are
described in `DESIGN.md`. Seen on the large machine at limit 24 (means,
p99, in ms):

| Phase | Mean | p99 | |
|---|---|---|---|
| `fork_mother_on_cpu` | 2.2 | 4.5 | The mother on a CPU during the fork. |
| `fork_mother_waiting_for_cpu` | 0.4 | 3.4 | The mother runnable but waiting for a CPU. |
| `on_cpu`, `waiting_for_cpu`, `blocked` | 2.4, 0.3, 2.2 | 4.8, 2.8, 8.5 | The child, from fork to ready. |
| `child_unshare` (`_mnt`, `_uts`, `_ipc`, `_net`, `_pid`, `_cgroup`, `_other`) | 0.3 | 1.5 | Creating the namespaces. |
| `child_pid_namespace` | 2.1 | 4.8 | The fork into the new pid namespace. |
| `child_threads`, `child_mounts`, `child_other`, `child_to_ready` | 0.4, 0.15, 0.3, 1.8 | 1.8, —, —, 7.6 | The rest of the child's steps. |

A `waiting_for_cpu` share above a few tenths of a millisecond means the
CPUs are full. A network namespace per worker cost 5 ms on average, with a
24 ms p99, because the kernel serialises their creation and cleanup. That
is why a mother's workers now share one network namespace, in which they
cannot open sockets.

## Fork spawner mothers

An SBCL endpoint forks its workers from "mother" processes running its
image. One mother forks one worker at a time. More start when they are busy
and retire when they are idle.

### `maximapool_mothers{endpoint}` (gauge)

How many mothers the endpoint has. A mother is added while they are busy
more than half the time, at most up to the parallel startup limit. A mother
that does not raise the forks per second is removed again. The newest is
retired once one fewer would still be under a quarter busy for three
minutes.

**Seen:** 1 when idle. Under the cheap load, 8–10 on the large machine
(limit 24) and 3–4 on the VM.

**Outside:**

- Many mothers on an endpoint with little traffic: they will retire within
  minutes.
- Mothers stuck at 1 under load: either the load is light, or the endpoint
  does not use the fork spawner (exec, or a non-SBCL Lisp; the status page
  says so).

### `maximapool_mother_busy_ratio{endpoint}` (gauge)

The share of the last 5 seconds the endpoint's mothers spent forking,
between 0 and 1.

**Seen:** 0 when idle. 0.42–0.55 under a sustained load: the adding
threshold keeps it near one half. Briefly 0.8–1.0 while a load starts,
before more mothers have started.

**Outside:** staying near 1 means forking is the bottleneck and no more
mothers can be added, either because of the limit or because adding them
did not help (the CPUs are full).

### `maximapool_mother_cpu_seconds_total{endpoint, state}` (counter)

The CPU time of the endpoint's mothers, retired ones included.
`state="running"` is time on a CPU, and `state="waiting"` is time runnable
but waiting for one.

**Seen (as `rate()`, in cores):** large machine at 1100/s, 2.5 running and
0.5 waiting; about 2.2 ms of mother CPU per fork. VM at 430/s: 0.66
running and 0.4 waiting. Starved VM at 170/s: 0.55 running and 0.4 waiting.

**Outside:** `waiting` approaching `running` means the CPUs are saturated,
and startups will be slower than the machine could manage otherwise.

## The server process

### `maximapool_server_cpu_seconds_total{mode}` (counter)

CPU time of the server process itself, not of its workers or mothers, in
`user` and `system` (kernel) mode.

**Seen (as `rate()`):** 2.5–5 ms of CPU per startup, 85–92 % of it in
the kernel (creating cgroups and directories, process handling): 4.6 cores
at 1100/s on the large machine, 1.05 cores at 430/s on the VM, and 0.8–0.9
cores at 170/s on the starved VM. Near
zero when idle.

**Outside:** much more per startup than 5 ms, especially in `system` mode,
suggests kernel work that grows with the machine's size (an earlier
version scanned `/proc` at every worker teardown and spent 20–30 ms per
startup). Much `user` time would be the server's own code: worth
reporting.

### `maximapool_server_threads` (gauge)

Threads of the server process.

**Seen:** about 30 when idle. 18–40 under load on the VM, and 60–200 on
the large machine, where blocking work (cgroup and file operations) runs
on extra threads.

**Outside:** thousands, or steady growth without load, would be a leak:
worth reporting.

## The machine

### `maximapool_load_average_1m`, `maximapool_load_average_5m`, `maximapool_cpus` (gauges)

The system's load average, and the CPUs available to the server (the CPUs
it may run on, reduced to its cgroup's CPU quota if it has one).

**Seen:** under the cheap load, 46–56 on the large machine's 32 CPUs (with
the load generator on the same hardware), 11–13 on the VM's 6, and 12–17
on the starved VM's. Under the real load, 12–16 on the starved VM.

**Outside:** a load average well above the CPU count means runnable
processes wait for CPUs. Every startup and evaluation then takes longer,
which shows as longer `fork`, `ready` and execution times, and more mother
`waiting` time. Note that the load average counts the whole machine, not
only MaximaPool.

### `maximapool_available_memory_bytes`, `maximapool_pooled_memory_bytes`, `maximapool_pooled_memory_budget_bytes`, `maximapool_floors_unmet` (gauges)

- `available_memory_bytes`: the memory the server could use, the smaller
  of its cgroup's limit and the system's available memory.
- `pooled_memory_bytes`: what the ready and starting workers and the
  mothers hold.
- `pooled_memory_budget_bytes`: what they may hold: `pooled_memory_share`
  (half by default) of the available memory plus what they hold already.
  The rest is for evaluating workers.
- `floors_unmet`: 1 if not even every endpoint's floor fits the budget.

**Seen:** on the large machine, 112 GB available, a 56 GB budget, and
0.45 GB pooled for 2 endpoints with about 60 workers and their mothers.
`floors_unmet` was always 0.

**Outside:**

- Pooled memory near the budget: workers are evicted and the pool cannot
  grow; `pool_allowed` falls below `pool_target`.
- `floors_unmet` = 1: lower the floors, add memory, or (with the exec
  spawner) consider the fork spawner, whose workers are far smaller.

## Server information

### `maximapool_info{version}` (gauge)

Always 1; the `version` label is the server's version.

### `maximapool_isolation_layer{layer}` (gauge)

1 for each isolation layer in use, 0 for each one switched off in the
configuration:
`separate_uids`, `mount_namespace`, `pid_namespace`, `ipc_namespace`,
`uts_namespace`, `net_namespace`, `seccomp`, `no_new_privs`, `rlimits`,
`cgroups`.

**Seen:** all 1 on the large machine and the VM (the packaged systemd
unit, as root). On the small machine, only `cgroups` (run unprivileged).

**Outside:** the server refuses to start if a layer it is configured for
cannot be applied, so a 0 is always a configuration choice. Each 0 weakens
the isolation between evaluations: check it is intended.
`maximapool sandbox-check` proves every active layer from inside a worker,
and the packaging README lists the privileges each layer needs.
