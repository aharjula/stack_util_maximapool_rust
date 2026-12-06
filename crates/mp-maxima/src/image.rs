// SPDX-License-Identifier: GPL-3.0-or-later
//! Building and smoke-testing saved Lisp images, following what STACK's own
//! `connectorhelper.class.php` does for its "optimised" Maxima.
//!
//! # Building
//!
//! The build loads `maximalocal-build.mac` into the selected Maxima: the
//! directory functions, the rewritten `maximalocal.mac`,
//! `load("stackmaxima.mac")` (found through the search path that points at
//! the endpoint's STACK sources), the Maxima libraries, and a final print of
//! a marker. A missing marker means loading failed. (The file name avoids a
//! second dot, because Maxima's `load` would otherwise choose its Lisp
//! loader.) Then the Lisp saves its state:
//!
//! * SBCL: `sb-ext:save-lisp-and-die` into an executable; workers run it
//!   directly.
//! * GCL: `si::save-system`; workers run the saved image with
//!   `-eval '(cl-user::run)'`.
//! * CLISP: `ext:saveinitmem` into a memory image; workers run the CLISP
//!   runtime (`lisp.run`) with `-M <image>`.
//!
//! The build runs under the same sandbox as workers, with more generous
//! limits, and with a time limit (`limits.build_timeout`, default five
//! minutes).
//!
//! # The smoke test
//!
//! A new image must pass all of these before it serves:
//!
//! * it starts, and runs STACK's per-process setup;
//! * `MAXIMA_VERSION_STR` is the version that was selected;
//! * `stackmaximaversion` matches the endpoint's `stackmaxima.mac`;
//! * a trivial `plot(...)` produces an SVG file in the output directory,
//!   which proves that gnuplot works inside the sandbox.
//!
//! # State on disk
//!
//! Under `<state_dir>/<endpoint>/`:
//!
//! ```text
//! .lock                      held while building, so two builds never collide
//! logs/                      the "logs" search path of maximalocal.mac
//! images/<fp>-<time>/        one image directory per build
//!     maximalocal-build.mac  what was loaded before saving
//!     build.log, smoke.log
//!     userdir/               empty MAXIMA_USERDIR for runs
//!     maxima-image[.mem]
//!     manifest.json          written last; its presence marks success
//! images/failed/             the most recent failed build, for inspection
//! current -> images/<...>    switched atomically after success
//! ```
//!
//! `<fp>` is the start of the image's fingerprint
//! ([`image_fingerprint`]). An image with the right fingerprint and a
//! manifest is reused without building. After `current` has been switched to
//! a new image, older ones are deleted; processes still running from them
//! keep their files until they exit. The [`Manifest`] records how to run the
//! image: its command line, environment, the Maxima and Lisp versions and the
//! fingerprint.

use crate::MaximaVersion;
use crate::probe::{Probe, binary_identity};
use crate::process::{Confine, maxima_string, run_with_input, tail};
use crate::rewrite::{
    REWRITE_VERSION, RewriteParams, build_phase_script, libraries_to_load, process_setup,
    rewrite_maximalocal,
};
use crate::stack_sources::stack_library_version;
use mp_config::discovery::Maximalocal;
use mp_config::fingerprint::fingerprint_endpoint_sources;
use mp_config::{EndpointSource, Lisp};
use mp_sandbox::{Isolation, Profile};
use serde::{Deserialize, Serialize};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::process::Command;

pub const MANIFEST_FORMAT: u32 = 1;
const LOADED_MARKER: &str = "MAXIMAPOOL-LOADED";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Manifest {
    pub format: u32,
    pub endpoint: String,
    pub fingerprint: String,
    pub built_at_unix: u64,
    pub maxima_binary: PathBuf,
    pub maxima_version: MaximaVersion,
    pub lisp: Lisp,
    pub lisp_version: String,
    pub stack_library_version: String,
    pub libraries: Vec<String>,
    pub image_dir: PathBuf,
    /// Command line that starts a ready-to-use Maxima from the image.
    pub run_argv: Vec<String>,
    pub run_env: Vec<(String, String)>,
    pub build_seconds: f64,
    pub smoke_test_seconds: f64,
}

impl Manifest {
    /// The text a freshly started process must receive before use.
    pub fn process_setup(work_dir: &Path, output_dir: &Path) -> String {
        process_setup(work_dir, output_dir)
    }
}

pub struct BuildRequest<'a> {
    pub source: &'a EndpointSource,
    pub install: &'a Probe,
    /// The global state directory; the endpoint's state lives below it.
    pub state_dir: &'a Path,
    /// gnuplot command, already resolved to a path where possible.
    pub gnuplot: &'a str,
    pub build_timeout: Duration,
    pub smoke_timeout: Duration,
    /// Rebuild even if the fingerprint matches.
    pub force: bool,
    pub isolation: &'a dyn Isolation,
}

#[derive(Debug)]
pub enum BuildOutcome {
    UpToDate(Manifest),
    Built(Manifest),
}

impl BuildOutcome {
    pub fn manifest(&self) -> &Manifest {
        match self {
            BuildOutcome::UpToDate(m) | BuildOutcome::Built(m) => m,
        }
    }
}

#[derive(Debug)]
pub struct BuildReport {
    pub outcome: Result<BuildOutcome, BuildError>,
    pub warnings: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
#[error("{message}")]
pub struct BuildError {
    pub message: String,
    /// Log of the failed step, if it got that far.
    pub log: Option<PathBuf>,
}

impl BuildError {
    fn new(message: impl Into<String>) -> Self {
        BuildError {
            message: message.into(),
            log: None,
        }
    }
}

fn io_err(what: &str, path: &Path) -> impl FnOnce(std::io::Error) -> BuildError {
    let msg = format!("{what} {}", path.display());
    move |e| BuildError::new(format!("{msg}: {e}"))
}

/// The part of `lisp-implementation-version` that identifies the Lisp.
/// CLISP appends build details that vary with the host name and between
/// runs, e.g. "2.49.95+ (2024-11-03) (built 3970883155) (memory 4005542616)";
/// only the text before the first " (" is kept.
pub fn stable_lisp_version(v: &str) -> &str {
    v.split(" (").next().unwrap_or(v).trim()
}

/// The endpoint's state directory.
pub fn endpoint_state_dir(state_dir: &Path, endpoint: &str) -> PathBuf {
    state_dir.join(endpoint)
}

/// The manifest of the image currently in use, if any.
pub fn current_manifest(state_dir: &Path, endpoint: &str) -> Option<Manifest> {
    let p = endpoint_state_dir(state_dir, endpoint).join("current/manifest.json");
    let m: Manifest = serde_json::from_slice(&std::fs::read(p).ok()?).ok()?;
    (m.format == MANIFEST_FORMAT && m.image_dir.join(image_file_name(m.lisp)).exists()).then_some(m)
}

fn image_file_name(lisp: Lisp) -> &'static str {
    match lisp {
        Lisp::Clisp => "maxima-image.mem",
        Lisp::Sbcl | Lisp::Gcl => "maxima-image",
    }
}

/// Makes sure the endpoint has an up-to-date, smoke-tested image.
pub async fn ensure_image(req: &BuildRequest<'_>) -> BuildReport {
    let mut warnings = Vec::new();
    let outcome = ensure_image_inner(req, &mut warnings).await;
    BuildReport { outcome, warnings }
}

/// What an image would be built from, and its fingerprint.
struct Plan {
    rewritten: crate::rewrite::Rewritten,
    libraries: Vec<String>,
    library_version: String,
    fingerprint: String,
}

/// Reads the sources and derives everything the image depends on; nothing is
/// written.
fn plan(req: &BuildRequest<'_>, warnings: &mut Vec<String>) -> Result<Plan, BuildError> {
    let src = req.source;
    let install = req.install;
    let logs_dir = endpoint_state_dir(req.state_dir, &src.name).join("logs");

    // Inputs.
    let maximalocal = match &src.maximalocal {
        Maximalocal::File(p) => {
            let text = std::fs::read_to_string(p).map_err(io_err("cannot read", p))?;
            warnings.extend(crate::maximalocal::supplied_units_warning(&text, &src.dir));
            text
        }
        Maximalocal::Generated {
            installhelper,
            units,
        } => {
            // Paths, platform, version, gnuplot and libraries are replaced
            // by the rewrite below; what matters is the rest.
            let libraries = crate::rewrite::DEFAULT_LIBRARIES.map(String::from);
            let version = install.version.to_string();
            let stack_maxima_dir = src.stack_maxima_dir.display().to_string();
            let logs = logs_dir.display().to_string();
            crate::maximalocal::generate_for(
                installhelper,
                units,
                &crate::maximalocal::SiteSettings {
                    stack_maxima_dir: &stack_maxima_dir,
                    logs_dir: &logs,
                    tmp_dir: "/tmp/",
                    plots_dir: "/tmp/",
                    platform: "server",
                    maxima_version: &version,
                    gnuplot: req.gnuplot,
                    libraries: &libraries,
                    generated: "by MaximaPool from the endpoint's STACK sources",
                },
            )
            .map_err(|e| BuildError::new(e.to_string()))?
        }
    };
    let stackmaxima_path = src.stack_maxima_dir.join("stackmaxima.mac");
    let stackmaxima = std::fs::read_to_string(&stackmaxima_path)
        .map_err(io_err("cannot read", &stackmaxima_path))?;
    let library_version =
        stack_library_version(&stackmaxima).map_err(|e| BuildError::new(e.to_string()))?;

    let rewritten = rewrite_maximalocal(
        &maximalocal,
        &RewriteParams {
            stack_maxima_dir: &src.stack_maxima_dir,
            logs_dir: &logs_dir,
            version: &install.version,
            gnuplot: req.gnuplot,
        },
    )
    .map_err(|e| BuildError::new(e.to_string()))?;
    warnings.extend(rewritten.warnings.iter().cloned());
    if rewritten.optimised_style {
        warnings.push(
            "maximalocal.mac comes from an optimised STACK install (it calls STACK_SETUP(true) instead of loading \
             stackmaxima.mac); it was adapted, but prefer the file from a non-optimised install"
                .into(),
        );
    }
    let (libraries, library_warning) =
        libraries_to_load(src.config.maxima_libraries.as_deref(), &rewritten.libraries);
    warnings.extend(library_warning);

    // Fingerprint: user sources plus everything we derived from them.
    let identity =
        binary_identity(&install.binary).map_err(io_err("cannot stat", &install.binary))?;
    let mut fp = fingerprint_endpoint_sources(src)
        .map_err(|e| BuildError::new(format!("cannot read sources: {e}")))?;
    fp.component("rewrite-version", REWRITE_VERSION.to_string().as_bytes())
        .component("manifest-format", MANIFEST_FORMAT.to_string().as_bytes())
        .component("binary", install.binary.as_os_str().as_encoded_bytes())
        .component("binary-identity", identity.as_bytes())
        .component("maxima-version", install.version.as_str().as_bytes())
        .component("lisp", install.lisp.maxima_name().as_bytes())
        .component(
            "lisp-version",
            stable_lisp_version(&install.lisp_version).as_bytes(),
        )
        .component("core", rewritten.core.as_bytes())
        .component("libraries", libraries.join(",").as_bytes());
    Ok(Plan {
        rewritten,
        libraries,
        library_version,
        fingerprint: fp.finish().to_hex(),
    })
}

/// The fingerprint the endpoint's image would have, without building it.
/// Equal to the served image's fingerprint exactly when nothing changed.
pub fn image_fingerprint(req: &BuildRequest<'_>) -> Result<String, BuildError> {
    plan(req, &mut Vec::new()).map(|p| p.fingerprint)
}

async fn ensure_image_inner(
    req: &BuildRequest<'_>,
    warnings: &mut Vec<String>,
) -> Result<BuildOutcome, BuildError> {
    let src = req.source;
    let ep_dir = endpoint_state_dir(req.state_dir, &src.name);
    let logs_dir = ep_dir.join("logs");
    let images_dir = ep_dir.join("images");
    for d in [&ep_dir, &logs_dir, &images_dir] {
        std::fs::create_dir_all(d).map_err(io_err("cannot create", d))?;
    }
    let _lock = BuildLock::acquire(&ep_dir.join(".lock"))?;
    let Plan {
        rewritten,
        libraries,
        library_version,
        fingerprint,
    } = plan(req, warnings)?;

    if !req.force {
        if let Some(m) =
            current_manifest(req.state_dir, &src.name).filter(|m| m.fingerprint == fingerprint)
        {
            return Ok(BuildOutcome::UpToDate(m));
        }
    }

    // Build.
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let image_dir = images_dir.join(format!("{}-{}", &fingerprint[..16], now.as_millis()));
    let result = build_in(
        req,
        &image_dir,
        &rewritten.core,
        &libraries,
        &library_version,
        &fingerprint,
        now.as_secs(),
    )
    .await;

    match result {
        Ok(manifest) => {
            switch_current(&ep_dir, &image_dir)?;
            remove_other_images(&images_dir, &image_dir);
            Ok(BuildOutcome::Built(manifest))
        }
        Err(mut e) => {
            let failed = images_dir.join("failed");
            let _ = std::fs::remove_dir_all(&failed);
            if std::fs::rename(&image_dir, &failed).is_ok() {
                if let Some(log) = &e.log {
                    e.log = log.file_name().map(|n| failed.join(n));
                }
                for img in ["maxima-image", "maxima-image.mem"] {
                    let _ = std::fs::remove_file(failed.join(img));
                }
            }
            Err(e)
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn build_in(
    req: &BuildRequest<'_>,
    image_dir: &Path,
    core: &str,
    libraries: &[String],
    library_version: &str,
    fingerprint: &str,
    built_at: u64,
) -> Result<Manifest, BuildError> {
    let install = req.install;
    let userdir = image_dir.join("userdir");
    let build_work = image_dir.join("build-tmp/work");
    let build_output = image_dir.join("build-tmp/output");
    for d in [&userdir, &build_work, &build_output] {
        std::fs::create_dir_all(d).map_err(io_err("cannot create", d))?;
    }

    let mut build_mac = build_phase_script(core, libraries, &build_work, &build_output);
    build_mac.push_str(&format!(
        "print(sconcat(\"{}\", \"{}\"))$\n",
        &LOADED_MARKER[..10],
        &LOADED_MARKER[10..]
    ));
    let build_mac_path = image_dir.join("maximalocal-build.mac");
    std::fs::write(&build_mac_path, &build_mac).map_err(io_err("cannot write", &build_mac_path))?;

    let image = image_dir.join(image_file_name(install.lisp));
    let image_str = image
        .to_str()
        .ok_or_else(|| BuildError::new("state_dir path is not valid UTF-8"))?;
    let lisp_path = maxima_string(image_str); // same escaping rules as Lisp strings
    let save = match install.lisp {
        Lisp::Sbcl => format!(
            ":lisp (sb-ext:save-lisp-and-die {lisp_path} :toplevel #'cl-user::run :executable t)\n"
        ),
        Lisp::Gcl => format!(":lisp (si::save-system {lisp_path})\nquit();\n"),
        Lisp::Clisp => {
            format!(":lisp (ext:saveinitmem {lisp_path} :init-function #'user::run)\nquit();\n")
        }
    };
    let script = format!(
        "load({})$\n{save}",
        maxima_string(build_mac_path.to_str().expect("utf-8 checked above"))
    );

    let mut cmd = Command::new(&install.binary);
    crate::process::maxima_env(&mut cmd)
        .arg(format!("--use-version={}", install.version))
        .arg(format!("--lisp={}", install.lisp.maxima_name()))
        .env("MAXIMA_USERDIR", &userdir)
        .current_dir(image_dir);
    let started = Instant::now();
    let confine = Confine {
        isolation: req.isolation,
        profile: Profile::Build,
        writable: vec![image_dir.to_path_buf()],
    };
    let out = run_with_input(cmd, &script, req.build_timeout, &confine)
        .await
        .map_err(|e| BuildError::new(format!("cannot start {}: {e}", install.binary.display())))?;
    let build_seconds = started.elapsed().as_secs_f64();
    let build_log = image_dir.join("build.log");
    let _ = std::fs::write(&build_log, &out.output);
    let fail = |msg: String| BuildError {
        message: msg,
        log: Some(build_log.clone()),
    };
    if out.timed_out {
        return Err(fail(format!(
            "image build timed out after {:?}",
            req.build_timeout
        )));
    }
    if out.oom_killed {
        return Err(fail("image build hit its memory limit".into()));
    }
    if !out.output.contains(LOADED_MARKER) {
        return Err(fail(format!(
            "loading STACK failed while building the image:\n{}",
            tail(&out.output, 15)
        )));
    }
    if !image.is_file() {
        return Err(fail(format!(
            "Maxima did not save an image:\n{}",
            tail(&out.output, 15)
        )));
    }
    let _ = std::fs::remove_dir_all(image_dir.join("build-tmp"));

    let run_argv: Vec<String> = match install.lisp {
        Lisp::Sbcl => vec![image_str.to_string()],
        Lisp::Gcl => vec![
            image_str.to_string(),
            "-eval".into(),
            "(cl-user::run)".into(),
        ],
        Lisp::Clisp => {
            let rt = install
                .clisp_runtime
                .as_ref()
                .ok_or_else(|| BuildError::new("CLISP runtime unknown; re-probe the binary"))?;
            vec![
                rt.display().to_string(),
                "-q".into(),
                "-M".into(),
                image_str.to_string(),
            ]
        }
    };
    let run_env = vec![("MAXIMA_USERDIR".to_string(), userdir.display().to_string())];

    let smoke_started = Instant::now();
    smoke_test(req, image_dir, &run_argv, &run_env, library_version).await?;
    let smoke_test_seconds = smoke_started.elapsed().as_secs_f64();

    let manifest = Manifest {
        format: MANIFEST_FORMAT,
        endpoint: req.source.name.clone(),
        fingerprint: fingerprint.to_string(),
        built_at_unix: built_at,
        maxima_binary: install.binary.clone(),
        maxima_version: install.version.clone(),
        lisp: install.lisp,
        lisp_version: install.lisp_version.clone(),
        stack_library_version: library_version.to_string(),
        libraries: libraries.to_vec(),
        image_dir: image_dir.to_path_buf(),
        run_argv,
        run_env,
        build_seconds,
        smoke_test_seconds,
    };
    let path = image_dir.join("manifest.json");
    let json = serde_json::to_vec_pretty(&manifest).expect("manifest serialises");
    std::fs::write(&path, json).map_err(io_err("cannot write", &path))?;
    Ok(manifest)
}

/// Starts the image like a pool worker would and checks that it is the
/// expected Maxima and STACK, and that plotting works.
/// What the smoke test's Unicode line must print: the length (5
/// characters, one of them outside Latin-1) and the text as it went in.
const UNICODE_EXPECTED: &str = "5 äöũé∀";

async fn smoke_test(
    req: &BuildRequest<'_>,
    image_dir: &Path,
    run_argv: &[String],
    run_env: &[(String, String)],
    library_version: &str,
) -> Result<(), BuildError> {
    let tmp = image_dir.join("smoke-tmp");
    let work = tmp.join("work");
    let output = tmp.join("output");
    for d in [&work, &output] {
        std::fs::create_dir_all(d).map_err(io_err("cannot create", d))?;
    }
    let script = format!(
        "{}linel:100000$\nprint(sconcat(\"MPSMOKE|VERSION|\", MAXIMA_VERSION_STR))$\n\
         print(sconcat(\"MPSMOKE|STACK|\", stackmaximaversion))$\n\
         MPSMOKE_PLOT:plot(x^2, [x,-1,1])$\n\
         MPSMOKE_U:sconcat(\"äöũé\", unicode(8704))$\n\
         print(sconcat(\"MPSMOKE|UNICODE|\", slength(MPSMOKE_U), \" \", MPSMOKE_U))$\n\
         print(sconcat(\"MPSMOKE|DONE|\", \"ok\"))$\n\
         quit();\n",
        process_setup(&work, &output)
    );
    let mut cmd = Command::new(&run_argv[0]);
    crate::process::maxima_env(&mut cmd)
        .args(&run_argv[1..])
        .current_dir(&tmp);
    for (k, v) in run_env {
        cmd.env(k, v);
    }
    let confine = Confine {
        isolation: req.isolation,
        profile: Profile::Worker,
        writable: vec![tmp.clone()],
    };
    let out = run_with_input(cmd, &script, req.smoke_timeout, &confine)
        .await
        .map_err(|e| BuildError::new(format!("cannot start the image: {e}")))?;
    let log = image_dir.join("smoke.log");
    let _ = std::fs::write(&log, &out.output);
    let fail = |msg: String| BuildError {
        message: format!("smoke test failed: {msg}"),
        log: Some(log.clone()),
    };
    if out.timed_out {
        return Err(fail(format!("no answer within {:?}", req.smoke_timeout)));
    }
    if out.oom_killed {
        return Err(fail("the image hit the worker memory limit".into()));
    }
    let field = |key: &str| {
        out.output.lines().find_map(|l| {
            let rest = l.trim().trim_matches('"').strip_prefix("MPSMOKE|")?;
            rest.strip_prefix(key)?
                .strip_prefix('|')
                .map(|v| v.trim().to_string())
        })
    };
    let Some(_) = field("DONE") else {
        return Err(fail(format!(
            "the image did not finish the test:\n{}",
            tail(&out.output, 15)
        )));
    };
    let version = field("VERSION").unwrap_or_default();
    if version.parse::<MaximaVersion>().ok().as_ref() != Some(&req.install.version) {
        return Err(fail(format!(
            "image reports Maxima '{version}', expected {}",
            req.install.version
        )));
    }
    let stack = field("STACK").unwrap_or_default();
    if stack != library_version {
        return Err(fail(format!(
            "image reports STACK library version '{stack}', expected {library_version}"
        )));
    }
    let unicode = field("UNICODE").unwrap_or_default();
    if unicode != UNICODE_EXPECTED {
        return Err(fail(format!(
            "the image does not keep Unicode text intact: the length and text of \
             \"äöũé\" followed by unicode(8704) came back as '{unicode}', expected \
             '{UNICODE_EXPECTED}'. STACK needs Unicode strings with UTF-8 input and output. \
             Maxima runs with LANG={}; with CLISP, check that this locale is installed \
             ('locale -a'), or use another Lisp",
            crate::process::MAXIMA_LANG
        )));
    }
    let has_svg = std::fs::read_dir(&output)
        .map(|rd| {
            rd.flatten()
                .any(|e| e.path().extension().is_some_and(|x| x == "svg"))
        })
        .unwrap_or(false);
    if !has_svg {
        return Err(fail(format!(
            "plot() produced no SVG; check that gnuplot ('{}') works:\n{}",
            req.gnuplot,
            tail(&out.output, 15)
        )));
    }
    let _ = std::fs::remove_dir_all(&tmp);
    Ok(())
}

/// Points `current` at `image_dir` by renaming a new symlink over it.
fn switch_current(ep_dir: &Path, image_dir: &Path) -> Result<(), BuildError> {
    let link = ep_dir.join("current");
    let tmp = ep_dir.join("current.new");
    let _ = std::fs::remove_file(&tmp);
    let rel = image_dir.strip_prefix(ep_dir).unwrap_or(image_dir);
    std::os::unix::fs::symlink(rel, &tmp).map_err(io_err("cannot create", &tmp))?;
    std::fs::rename(&tmp, &link).map_err(io_err("cannot replace", &link))
}

/// Removes old images. Processes started from them keep working: Linux
/// keeps unlinked files alive while they are open or mapped.
fn remove_other_images(images_dir: &Path, keep: &Path) {
    let Ok(rd) = std::fs::read_dir(images_dir) else {
        return;
    };
    for e in rd.flatten() {
        let p = e.path();
        if p != keep && p.file_name().is_some_and(|n| n != "failed") {
            if let Err(err) = std::fs::remove_dir_all(&p) {
                tracing::warn!("cannot remove old image {}: {err}", p.display());
            }
        }
    }
    let _ = std::fs::remove_dir_all(images_dir.join("failed"));
}

/// An exclusive, non-blocking `flock` on the endpoint's lock file.
struct BuildLock(#[allow(dead_code)] std::fs::File);

impl BuildLock {
    fn acquire(path: &Path) -> Result<Self, BuildError> {
        let f = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .map_err(io_err("cannot open", path))?;
        // SAFETY: flock on a valid, owned descriptor.
        let r = unsafe { libc::flock(f.as_raw_fd(), libc::LOCK_EX | libc::LOCK_NB) };
        if r != 0 {
            return Err(BuildError::new(format!(
                "another build of this endpoint is in progress (lock {})",
                path.display()
            )));
        }
        Ok(BuildLock(f))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lisp_versions() {
        assert_eq!(
            stable_lisp_version("2.49.95+ (2024-11-03) (built 3970883155) (memory 4005542616)"),
            "2.49.95+"
        );
        assert_eq!(
            stable_lisp_version("2.49.95+ (2024-11-03) (built on aisandbox0 [127.0.1.1])"),
            "2.49.95+"
        );
        assert_eq!(stable_lisp_version("2.6.0.debian"), "2.6.0.debian");
        assert_eq!(
            stable_lisp_version("GCL 2.6.14 git tag Version_2_6_15pre18"),
            "GCL 2.6.14 git tag Version_2_6_15pre18"
        );
    }

    #[test]
    fn lock_is_exclusive() {
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join(".lock");
        let a = BuildLock::acquire(&p).unwrap();
        assert!(BuildLock::acquire(&p).is_err());
        drop(a);
        assert!(BuildLock::acquire(&p).is_ok());
    }

    #[test]
    fn current_switch_is_relative_and_replaces() {
        let d = tempfile::tempdir().unwrap();
        let a = d.path().join("images/a");
        let b = d.path().join("images/b");
        std::fs::create_dir_all(&a).unwrap();
        std::fs::create_dir_all(&b).unwrap();
        switch_current(d.path(), &a).unwrap();
        switch_current(d.path(), &b).unwrap();
        assert_eq!(
            std::fs::read_link(d.path().join("current")).unwrap(),
            Path::new("images/b")
        );
        remove_other_images(&d.path().join("images"), &b);
        assert!(!a.exists() && b.exists());
    }
}
