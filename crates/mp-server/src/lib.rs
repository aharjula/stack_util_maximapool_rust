// SPDX-License-Identifier: GPL-3.0-or-later
//! The MaximaPool server and the commands of the `maximapool` binary.
//!
//! MaximaPool evaluates Maxima code for the STACK question type of Moodle and
//! other learning platforms. STACK sends each piece of computer-algebra work
//! (validating or grading a student's answer, rendering a question) as an HTTP
//! `POST` to a Maxima server. MaximaPool answers those requests from a pool of
//! Maxima processes that were started in advance and have already loaded
//! STACK's Maxima library, so a request costs only the evaluation itself and
//! not the seconds it takes to start Maxima and load STACK.
//!
//! Every process serves exactly one request and is destroyed afterwards. Each
//! runs in its own sandbox: its own user id, its own namespaces without
//! network access, a read-only view of the file system apart from its own
//! directory, resource limits, a system call filter and a cgroup with a hard
//! memory limit. Nothing one request does, whether by accident or on purpose,
//! is visible to the next.
//!
//! # How the workspace is divided
//!
//! * `mp-config` reads `maximapool.toml`, the per-endpoint `endpoint.toml`
//!   files and the endpoints directory. It never starts a process.
//! * `mp-maxima` does everything that happens before there is a pool: it asks
//!   the configured Maxima binaries which versions and Lisps they offer,
//!   chooses an installation for each endpoint, rewrites the endpoint's
//!   `maximalocal.mac` for server use and builds and smoke-tests a saved Lisp
//!   image with STACK loaded.
//! * `mp-sandbox` confines every Maxima process the server starts, and can
//!   prove from inside a sandbox that each isolation layer holds.
//! * `mp-pool` starts workers from an endpoint's image, either by executing it
//!   or by forking an SBCL "mother" process, and decides how many workers each
//!   endpoint keeps ready.
//! * `mp-server`, this crate, ties them together: the HTTP server, the admin
//!   socket, startup and reload, and the command line.
//!
//! # Endpoints
//!
//! An endpoint is one directory below the configured endpoints directory and
//! is served at `/<name>/`. It holds a `maximalocal.mac` from a STACK
//! installation, a copy of that STACK version's source tree and an optional
//! `endpoint.toml`. Several endpoints let one server serve several STACK
//! versions, each with the Maxima version it supports. Each endpoint has its
//! own image, its own pool of ready workers and its own request statistics;
//! they share the memory budget and the limit on parallel worker startups.
//!
//! # What happens to an evaluation request
//!
//! The [`http`] module describes this in detail. In short:
//!
//! 1. The request arrives on the listening socket that [`serve`] bound before
//!    it gave up its privileges, optionally through [`tls`], and the router of
//!    [`http`] dispatches `POST /<name>` to the evaluation handler.
//! 2. The handler looks the endpoint up in the shared [`app::App`] state,
//!    checks HTTP Basic authentication if the endpoint requires it
//!    ([`auth`]), and reads the form fields STACK sends: the Maxima code, the
//!    timeout and the base URL for plots.
//! 3. It takes a ready worker from the endpoint's pool
//!    ([`mp_pool::Pool::acquire`]). If none is ready the request waits in the
//!    endpoint's queue, which makes the pool controller start workers for it,
//!    for at most the queue wait limit.
//! 4. The worker evaluates the code, with the request's timeout, and is then
//!    destroyed: its processes are killed and its directory, cgroup and user
//!    id are released, in the background.
//! 5. The output, together with any plot files, becomes the response: plain
//!    text, a zip archive when there are plots, `416` with the partial output
//!    after a timeout, or `500` when the evaluation failed. The outcome is
//!    counted for [`metrics`] and logged, without the input.
//!
//! The pool controller meanwhile notices that the endpoint has one ready
//! worker less and starts a replacement when the memory budget allows.
//!
//! # Startup, reload and shutdown
//!
//! `maximapool serve` ([`serve`]) does its privileged setup while the process
//! is still single-threaded, drops every capability the active isolation
//! layers do not need, and only then starts the async runtime. The HTTP port
//! and the admin socket answer at once; the endpoints are registered as
//! "building" so that their requests queue, and their images are built or
//! confirmed in the background ([`reload`]). A reload, started through the
//! admin socket ([`admin`], [`client`]), runs the same reconciliation again
//! and rebuilds only the endpoints whose image would change. On `SIGTERM` or
//! `SIGINT` the server stops accepting connections and gives in-flight
//! requests up to 60 seconds before the ready workers are killed.
//!
//! # Modules
//!
//! * [`http`]: the STACK protocol, the read-only status pages, the health
//!   check, `/metrics`, `/healthz` and `/readyz`. Generic over the spawner, so
//!   the protocol tests run it with a fake one.
//! * [`app`]: the state the HTTP handlers share: the pool, the endpoint
//!   table, request settings, metrics, the authentication cache.
//! * [`serve`]: `maximapool serve`, from privileged setup to graceful stop.
//! * [`reload`]: startup and reload: deciding per endpoint what has to happen
//!   and building images.
//! * [`admin`], [`client`]: the admin socket and the `status` and `reload`
//!   commands that talk to it.
//! * [`build`], [`sandbox_check`]: the offline commands `maximapool build` and
//!   `maximapool sandbox-check`.
//! * [`auth`], [`metrics`], [`dumps`], [`tls`]: authentication, request
//!   statistics, opt-in debug dumps of failed requests, optional HTTPS.
//! * [`init`], [`notify`]: running as PID 1 in a container, and systemd's
//!   `Type=notify` protocol.

pub mod admin;
pub mod app;
pub mod auth;
pub mod build;
pub mod client;
pub mod dumps;
pub mod http;
pub mod init;
pub mod metrics;
pub mod notify;
pub mod reload;
pub mod sandbox_check;
pub mod serve;
pub mod tls;
