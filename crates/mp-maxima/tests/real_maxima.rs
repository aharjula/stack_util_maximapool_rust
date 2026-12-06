// SPDX-License-Identifier: GPL-3.0-or-later
//! End-to-end image build against a real Maxima and STACK checkout.
//!
//! Ignored by default because a build takes minutes. Run with
//! `cargo test -p mp-maxima --test real_maxima -- --ignored`.
//! `MP_TEST_MAXIMA` selects the binary (default: `maxima` from PATH) and
//! `MP_TEST_STACK` the STACK source tree (default: ../moodle-qtype_stack).

use mp_config::binaries::find_in_path;
use mp_config::discover_endpoints;
use mp_maxima::image::{BuildOutcome, BuildRequest, ensure_image};
use mp_maxima::probe::probe_binary;
use mp_maxima::select::select_installation;
use mp_maxima::stack_sources::supported_maxima_versions;
use std::path::PathBuf;
use std::time::Duration;

#[tokio::test(flavor = "multi_thread")]
#[ignore = "needs a real Maxima and takes minutes"]
async fn builds_and_reuses_an_image() {
    let maxima = std::env::var_os("MP_TEST_MAXIMA")
        .map(PathBuf::from)
        .or_else(|| find_in_path("maxima", std::env::var_os("PATH").as_deref()))
        .expect("no maxima");
    let stack = std::env::var_os("MP_TEST_STACK")
        .map(PathBuf::from)
        .unwrap_or_else(|| {
            PathBuf::from(concat!(
                env!("CARGO_MANIFEST_DIR"),
                "/../../../moodle-qtype_stack"
            ))
        });

    let root = tempfile::tempdir().unwrap();
    let ep = root.path().join("endpoints/test");
    std::fs::create_dir_all(&ep).unwrap();
    std::os::unix::fs::symlink(&stack, ep.join("stack")).unwrap();
    std::fs::copy(
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/tests/fixtures/maximalocal-optimised.mac"
        ),
        ep.join("maximalocal.mac"),
    )
    .unwrap();
    let state = root.path().join("state");
    let scratch = root.path().join("scratch");
    std::fs::create_dir_all(&scratch).unwrap();

    let probe = probe_binary(
        &maxima,
        &scratch,
        Duration::from_secs(60),
        &mp_sandbox::NoIsolation,
    )
    .await;
    assert!(probe.errors.is_empty(), "{:?}", probe.errors);
    let d = discover_endpoints(&root.path().join("endpoints")).unwrap();
    let src = d.get("test").unwrap().outcome.clone().unwrap();
    let supported =
        supported_maxima_versions(&std::fs::read_to_string(&src.settings_php).unwrap()).unwrap();
    let probes = [probe];
    let install = select_installation(&probes, &supported, &src.config).unwrap();

    let req = BuildRequest {
        source: &src,
        install,
        state_dir: &state,
        gnuplot: "gnuplot",
        build_timeout: Duration::from_secs(600),
        smoke_timeout: Duration::from_secs(60),
        force: false,
        isolation: &mp_sandbox::NoIsolation,
    };
    let first = ensure_image(&req).await;
    assert_eq!(
        first.warnings.len(),
        1,
        "optimised-style warning: {:?}",
        first.warnings
    );
    let first = first
        .outcome
        .unwrap_or_else(|e| panic!("{e} (log: {:?})", e.log));
    assert!(matches!(first, BuildOutcome::Built(_)));
    assert_eq!(
        first.manifest().libraries,
        ["stats", "distrib", "descriptive", "simplex"]
    );

    let second = ensure_image(&req).await.outcome.unwrap();
    assert!(matches!(second, BuildOutcome::UpToDate(_)));
    assert_eq!(first.manifest(), second.manifest());
}
