// SPDX-License-Identifier: GPL-3.0-or-later
//! `maximapool status` and `maximapool reload`: the command-line clients of
//! the admin socket (see [`crate::admin`]).
//!
//! `reload` prints the server's events as they arrive, one line each, or as
//! raw JSON with `--json`, and exits with status 0 only if every affected
//! endpoint ended up ready; `systemctl reload` relies on that. `status` prints
//! the server's version, active isolation layers and memory budget, and a
//! table of the endpoints with their pool sizes, request rates and Maxima
//! versions. Both accept `--socket` for a server with a non-default socket.

use crate::reload::Event;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::process::ExitCode;

/// Sends one request and hands each event to `on_event`. Returns the `ok`
/// of the final `done` event.
fn exchange(
    socket: &Path,
    request: &serde_json::Value,
    mut on_event: impl FnMut(&str, Option<&Event>),
) -> Result<bool, String> {
    let mut stream = UnixStream::connect(socket).map_err(|e| {
        format!(
            "cannot connect to {}: {e} (is the server running, and are you in its admin group?)",
            socket.display()
        )
    })?;
    let mut line = serde_json::to_vec(request).expect("request serialises");
    line.push(b'\n');
    stream
        .write_all(&line)
        .map_err(|e| format!("cannot send the request: {e}"))?;
    for l in BufReader::new(stream).lines() {
        let l = l.map_err(|e| format!("lost the connection: {e}"))?;
        let event = serde_json::from_str::<Event>(&l).ok();
        on_event(&l, event.as_ref());
        if let Some(Event::Done { ok, .. }) = event {
            return Ok(ok);
        }
    }
    Err("the server closed the connection before finishing".into())
}

fn finish(result: Result<bool, String>) -> ExitCode {
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::FAILURE,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

pub fn reload(socket: &Path, endpoints: &[String], json: bool) -> ExitCode {
    let request = serde_json::json!({"cmd": "reload", "endpoints": endpoints});
    finish(exchange(socket, &request, |raw, event| {
        if json {
            println!("{raw}");
        } else if let Some(e) = event {
            print_event(e);
        }
    }))
}

fn print_event(e: &Event) {
    let prefix = |ep: &Option<String>| ep.as_ref().map(|n| format!("/{n}/: ")).unwrap_or_default();
    match e {
        Event::Started { endpoints } if endpoints.is_empty() => {
            println!("reloading the configuration and all endpoints")
        }
        Event::Started { endpoints } => println!(
            "reloading the configuration and {}",
            endpoints
                .iter()
                .map(|n| format!("/{n}/"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        Event::Waiting => println!("waiting for another reload to finish ..."),
        Event::Warning { endpoint, message } => println!("warning: {}{message}", prefix(endpoint)),
        Event::Error { endpoint, message } => println!("error: {}{message}", prefix(endpoint)),
        Event::Endpoint { name, action } => match action.as_str() {
            "added" | "building" | "rebuilding" => println!("/{name}/: {action} ..."),
            _ => println!("/{name}/: {action}"),
        },
        Event::Ready {
            name,
            status,
            maxima_version,
            lisp,
        } => println!("/{name}/: ready ({status}, Maxima {maxima_version} on {lisp})"),
        Event::Failed { name, error, log } => {
            for (i, line) in error.lines().enumerate() {
                if i == 0 {
                    println!("/{name}/: FAILED: {line}");
                } else {
                    println!("    {line}");
                }
            }
            if let Some(l) = log {
                println!("  log: {l}");
            }
        }
        Event::Status { .. } => {}
        Event::Done { ok, ready, failed } => {
            if *ok {
                println!("reload complete: {} endpoint(s) ready", ready.len());
            } else if failed.is_empty() {
                println!("reload finished with errors");
            } else {
                println!(
                    "reload FAILED for {}",
                    failed
                        .iter()
                        .map(|n| format!("/{n}/"))
                        .collect::<Vec<_>>()
                        .join(", ")
                );
            }
        }
    }
}

pub fn status(socket: &Path, json: bool) -> ExitCode {
    let request = serde_json::json!({"cmd": "status"});
    finish(exchange(socket, &request, |raw, event| match event {
        Some(Event::Status { status }) => {
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(status).expect("serialises")
                );
            } else {
                print_status(status);
            }
        }
        Some(Event::Error { message, .. }) => eprintln!("error: {message}"),
        Some(_) => {}
        None => eprintln!("unexpected answer: {raw}"),
    }))
}

fn print_status(s: &serde_json::Value) {
    let srv = &s["server"];
    println!("maximapool {}", srv["version"].as_str().unwrap_or("?"));
    let layers: Vec<&str> = srv["isolation"]
        .as_object()
        .map(|m| {
            m.iter()
                .filter(|(_, v)| v.as_bool() == Some(true))
                .map(|(k, _)| k.as_str())
                .collect()
        })
        .unwrap_or_default();
    println!(
        "isolation: {}",
        if layers.is_empty() {
            "none".into()
        } else {
            layers.join(", ")
        }
    );
    for w in srv["warnings"].as_array().into_iter().flatten() {
        println!("warning: {}", w.as_str().unwrap_or_default());
    }
    let p = &s["pool"];
    let mib = |v: &serde_json::Value| v.as_u64().unwrap_or(0) / (1 << 20);
    println!(
        "pool: {} MiB of {} MiB budget in use, {} MiB available, {} parallel startups{}{}",
        mib(&p["pooled_memory"]),
        mib(&p["pooled_budget"]),
        mib(&p["available_memory"]),
        p["parallel_startup_limit"],
        if p["calibrating"].as_bool() == Some(true) {
            " (calibrating)"
        } else {
            ""
        },
        if p["floors_unmet"].as_bool() == Some(true) {
            "; WARNING: the floors do not fit in memory"
        } else {
            ""
        }
    );
    println!();
    println!(
        "{:<20} {:<9} {:>5} {:>6} {:>7} {:>7}  maxima",
        "endpoint", "state", "ready", "in use", "waiting", "req/s"
    );
    for e in s["endpoints"].as_array().into_iter().flatten() {
        let n = |k: &str| {
            e[k].as_u64()
                .map(|v| v.to_string())
                .unwrap_or_else(|| "-".into())
        };
        println!(
            "{:<20} {:<9} {:>5} {:>6} {:>7} {:>7}  {}",
            format!("/{}/", e["name"].as_str().unwrap_or("?")),
            e["state"].as_str().unwrap_or("?"),
            n("ready"),
            n("in_use"),
            n("waiting"),
            e["requests_per_second"]
                .as_f64()
                .map(|r| format!("{r:.2}"))
                .unwrap_or_else(|| "-".into()),
            match (e["maxima"].as_str(), e["spawner"].as_str()) {
                (Some(m), Some("fork")) => match e["pool"]["mothers"][0].as_u64() {
                    Some(k) if k > 1 => format!("{m}, forked ({k} mothers)"),
                    _ => format!("{m}, forked"),
                },
                (Some(m), _) => m.to_string(),
                (None, _) => "-".into(),
            },
        );
        if let Some(err) = e["error"].as_str() {
            println!("    error: {}", err.lines().next().unwrap_or_default());
        }
    }
}
