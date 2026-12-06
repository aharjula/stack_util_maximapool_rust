// SPDX-License-Identifier: GPL-3.0-or-later
//! Everything about Maxima that happens before a pool exists: finding
//! suitable Maxima installations, adapting STACK's configuration file for
//! server use, and building a saved Lisp image with STACK loaded.
//!
//! STACK expects a Maxima that has loaded its library, `stackmaxima.mac`,
//! configured by a `maximalocal.mac` that STACK generates for each
//! installation (it is shown on STACK's healthcheck page). Loading takes
//! seconds, so, as STACK's own `connectorhelper.class.php` does for its
//! "optimised" mode, the loaded state is saved as a Lisp image, which starts
//! in milliseconds. Building an endpoint's image goes through these modules
//! in order:
//!
//! 1. [`probe`]: ask each configured Maxima binary which (version, Lisp)
//!    pairs it offers (`maxima --list-avail`), and start each pair once to
//!    confirm the version and read the Lisp's own name and version.
//! 2. [`stack_sources`]: read the Maxima versions the endpoint's STACK
//!    supports from its `settings.php`, and the library version from its
//!    `stackmaxima.mac`, without running PHP.
//! 3. [`select`]: choose the highest version that is both installed and
//!    supported, preferring SBCL, then CLISP, then GCL.
//! 4. [`maximalocal`]: unless the endpoint supplies STACK's
//!    `maximalocal.mac`, generate it from the STACK sources, without PHP.
//! 5. [`rewrite`]: turn the endpoint's `maximalocal.mac` into the one the
//!    image is built from: paths pointing at the endpoint's STACK sources,
//!    the selected version, gnuplot, and per-worker directories.
//! 6. [`image`]: load it all into Maxima, save the image, and smoke-test the
//!    result (versions, a plot, and Unicode text in and out); keep it under
//!    the state directory, named by its fingerprint.
//!
//! Every Maxima process, from probes to workers, runs with the same clean
//! environment ([`process::maxima_env`]): a fixed `PATH` and
//! `LANG=C.UTF-8`, nothing from the service's own environment.
//!
//! [`process`] runs these short-lived Maxima processes and [`version`]
//! compares Maxima version numbers. Every process started here is confined
//! through an [`mp_sandbox::Isolation`] supplied by the caller, exactly like
//! a worker, because the STACK sources and the Maxima binaries are run with
//! the same privileges as student code.

pub mod image;
pub mod maximalocal;
pub mod probe;
pub mod process;
pub mod rewrite;
pub mod select;
pub mod stack_sources;
pub mod version;

pub use version::MaximaVersion;
