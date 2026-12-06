// SPDX-License-Identifier: GPL-3.0-or-later
//! The MaximaPool server and the commands of the `maximapool` binary.
//!
//! * [`http`]: the STACK protocol and the read-only pages, generic over the
//!   spawner so that it can be tested with a fake one.
//! * [`serve`]: `maximapool serve`: privileged setup, capability dropping,
//!   endpoint builds and the HTTP server.
//! * [`build`], [`sandbox_check`]: the offline commands.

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
