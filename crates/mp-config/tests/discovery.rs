// SPDX-License-Identifier: GPL-3.0-or-later
use mp_config::discovery::Maximalocal;
use mp_config::{Lisp, discover_endpoints, fingerprint_endpoint_sources};
use std::fs;
use std::path::Path;

fn make_endpoint(root: &Path, name: &str) -> std::path::PathBuf {
    let dir = root.join(name);
    fs::create_dir_all(dir.join("stack/stack/maxima")).unwrap();
    fs::write(dir.join("maximalocal.mac"), "/* local */\n").unwrap();
    fs::write(dir.join("stack/settings.php"), "<?php\n").unwrap();
    fs::write(
        dir.join("stack/stack/maxima/stackmaxima.mac"),
        "stackmaximaversion:1$\n",
    )
    .unwrap();
    dir
}

#[test]
fn discovers_good_and_broken_endpoints() {
    let root = tempfile::tempdir().unwrap();
    let r = root.path();

    make_endpoint(r, "production");
    let staging = make_endpoint(r, "staging");
    fs::write(staging.join("endpoint.toml"), "lisp = \"gcl\"\nfloor = 2\n").unwrap();

    let legacy = make_endpoint(r, "legacy");
    fs::rename(
        legacy.join("maximalocal.mac"),
        legacy.join("stackmaxima.mac"),
    )
    .unwrap();

    let broken = r.join("broken");
    fs::create_dir(&broken).unwrap();
    fs::write(broken.join("endpoint.toml"), "floor = 0").unwrap();

    fs::create_dir(r.join("metrics")).unwrap();
    fs::create_dir(r.join("bad name")).unwrap();
    fs::create_dir(r.join(".git")).unwrap();
    fs::write(r.join("README"), "not an endpoint").unwrap();

    let d = discover_endpoints(r).unwrap();
    let names: Vec<_> = d.endpoints.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["broken", "legacy", "production", "staging"]);
    assert_eq!(d.skipped.len(), 2, "{:?}", d.skipped);

    let prod = d.get("production").unwrap();
    assert!(prod.outcome.is_ok() && prod.warnings.is_empty());

    let staging = d.get("staging").unwrap().outcome.as_ref().unwrap();
    assert_eq!(staging.config.lisp, Some(Lisp::Gcl));

    let legacy = d.get("legacy").unwrap();
    assert!(matches!(
        &legacy.outcome.as_ref().unwrap().maximalocal,
        Maximalocal::File(p) if p.ends_with("stackmaxima.mac")
    ));
    assert_eq!(legacy.warnings.len(), 1);

    let problems = d.get("broken").unwrap().outcome.as_ref().unwrap_err();
    // maximalocal, settings.php, stack/stack/maxima, endpoint.toml
    assert_eq!(problems.len(), 4, "{problems:?}");
    assert!(problems[0].contains("cannot be generated"), "{problems:?}");
}

#[test]
fn maximalocal_is_generated_from_the_stack_sources_when_missing() {
    let root = tempfile::tempdir().unwrap();
    let dir = make_endpoint(root.path(), "p");
    fs::remove_file(dir.join("maximalocal.mac")).unwrap();
    fs::create_dir_all(dir.join("stack/stack/cas")).unwrap();
    for f in ["installhelper.class.php", "casstring.units.class.php"] {
        fs::write(dir.join("stack/stack/cas").join(f), "<?php\n").unwrap();
    }
    let fp = || {
        let d = discover_endpoints(root.path()).unwrap();
        let src = d.get("p").unwrap().outcome.clone().unwrap();
        assert!(matches!(src.maximalocal, Maximalocal::Generated { .. }));
        fingerprint_endpoint_sources(&src).unwrap().finish()
    };
    let a = fp();
    fs::write(
        dir.join("stack/stack/cas/casstring.units.class.php"),
        "<?php //\n",
    )
    .unwrap();
    assert_ne!(a, fp());
}

#[test]
fn missing_endpoints_dir_is_an_error() {
    let root = tempfile::tempdir().unwrap();
    assert!(discover_endpoints(&root.path().join("nope")).is_err());
}

#[test]
fn source_fingerprint_tracks_all_inputs() {
    let root = tempfile::tempdir().unwrap();
    let dir = make_endpoint(root.path(), "p");
    let fp = |dir: &Path| {
        let d = discover_endpoints(dir.parent().unwrap()).unwrap();
        let src = d.get("p").unwrap().outcome.clone().unwrap();
        fingerprint_endpoint_sources(&src).unwrap().finish()
    };
    let a = fp(&dir);
    assert_eq!(a, fp(&dir));

    // endpoint.toml is not a build input by itself.
    fs::write(dir.join("endpoint.toml"), "floor = 3").unwrap();
    assert_eq!(a, fp(&dir));

    fs::write(dir.join("maximalocal.mac"), "/* changed */\n").unwrap();
    let b = fp(&dir);
    assert_ne!(a, b);

    fs::write(dir.join("stack/settings.php"), "<?php //\n").unwrap();
    let c = fp(&dir);
    assert_ne!(b, c);

    fs::write(dir.join("stack/stack/maxima/new.lisp"), "").unwrap();
    assert_ne!(c, fp(&dir));
}

#[test]
fn example_config_matches_defaults() {
    let p = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../packaging/maximapool.example.toml");
    let cfg = mp_config::GlobalConfig::load(&p).unwrap();
    assert_eq!(cfg, mp_config::GlobalConfig::default());
}
