// SPDX-License-Identifier: GPL-3.0-or-later
//! Everything about Maxima that happens before a pool exists:
//!
//! * [`version`]: Maxima version numbers.
//! * [`stack_sources`]: reading the supported versions from STACK's
//!   `settings.php` and the library version from `stackmaxima.mac`.
//! * [`probe`]: asking Maxima binaries which versions and Lisps they offer.
//! * [`select`]: choosing the version and Lisp for an endpoint.
//! * [`rewrite`]: turning a user-supplied `maximalocal.mac` into ours.
//! * [`image`]: building and smoke-testing a saved Lisp image.
//!
//! Isolation (milestone 3) is applied to the commands started here through
//! the [`process::CommandHook`] passed in by the caller.

pub mod image;
pub mod probe;
pub mod process;
pub mod rewrite;
pub mod select;
pub mod stack_sources;
pub mod version;

pub use version::MaximaVersion;
