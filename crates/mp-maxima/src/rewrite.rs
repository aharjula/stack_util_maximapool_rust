// SPDX-License-Identifier: GPL-3.0-or-later
//! Turning a user-supplied `maximalocal.mac` into the one we build with.
//!
//! The file is parsed with `stack_maxima_parser` and edited by splicing new
//! text over byte ranges of parse-tree nodes, so everything we do not touch
//! (most importantly the units block inside `STACK_SETUP`) stays exactly as
//! STACK generated it.
//!
//! Top level statements are handled as follows:
//!
//! * `file_search_maxima:...` / `file_search_lisp:...`: removed; we emit our
//!   own pointing to the endpoint's `stack/stack/maxima` and logs directory.
//! * `STACK_SETUP(ex):=block(...)`: kept, with these assignments rewritten:
//!   `MAXIMA_PLATFORM` → `"server"`, `MAXIMA_VERSION_NUM_EXPECTED` and
//!   `MAXIMA_VERSION_EXPECTED` → the selected version, `GNUPLOT_CMD` → the
//!   configured gnuplot, `URL_BASE` → `"!ploturl!"`, and `maxima_tempdir` /
//!   `IMAGE_DIR` → calls of the functions [`WORK_DIR_FN`] / [`OUTPUT_DIR_FN`],
//!   which are redefined per process before `STACK_SETUP(true)` is called.
//!   Functions rather than variables, because `stack_reset` in
//!   `stackmaxima.mac` runs `kill(allbut [functions])`.
//! * `load("stackmaxima.mac")`: removed; the build phase adds it.
//! * `load("<library>")`: removed and collected, but only for reporting:
//!   which libraries are loaded is decided by [`libraries_to_load`].
//! * `STACK_SETUP(true)` and the "STACK-Maxima started" print: removed.
//! * Anything else: kept, with a warning.
//!
//! `:lisp` lines are not Maxima syntax, cannot be used in a loaded file, and
//! are dropped with a warning.

use crate::MaximaVersion;
use crate::process::maxima_string;
use stack_maxima_parser::parser::{MPNode, MPNodeType, StackMaximaParser};
use std::path::Path;

/// Bump whenever the produced text changes; part of the image fingerprint.
pub const REWRITE_VERSION: u32 = 1;

/// The libraries every endpoint loads unless `endpoint.toml` sets
/// `maxima_libraries`. STACK is moving towards a fixed set for all
/// installations; these are its defaults (see `db/install.php`).
pub const DEFAULT_LIBRARIES: [&str; 4] = ["stats", "distrib", "descriptive", "simplex"];

pub const WORK_DIR_FN: &str = "MAXIMAPOOL_WORK_DIR";
pub const OUTPUT_DIR_FN: &str = "MAXIMAPOOL_OUTPUT_DIR";

pub struct RewriteParams<'a> {
    pub stack_maxima_dir: &'a Path,
    pub logs_dir: &'a Path,
    pub version: &'a MaximaVersion,
    pub gnuplot: &'a str,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Rewritten {
    /// The rewritten file, without any loading of STACK or libraries.
    pub core: String,
    /// Libraries the file loaded, in order (e.g. `stats`).
    pub libraries: Vec<String>,
    /// True if the file came from an optimised-platform STACK install, which
    /// does not list its libraries.
    pub optimised_style: bool,
    pub warnings: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum RewriteError {
    #[error("maximalocal.mac could not be parsed: {0}")]
    Parse(String),
    #[error(
        "maximalocal.mac does not define STACK_SETUP(ex):=block(...); is this the file from STACK's healthcheck page?"
    )]
    NoStackSetup,
    #[error("maximalocal.mac: STACK_SETUP does not set {0}")]
    MissingSetting(&'static str),
}

struct Splice {
    start: usize,
    end: usize,
    text: String,
}

pub fn rewrite_maximalocal(source: &str, p: &RewriteParams) -> Result<Rewritten, RewriteError> {
    let mut warnings = Vec::new();
    let masked = mask_lisp_lines(source, &mut warnings);

    let mut parser = StackMaximaParser::new_no_insertions();
    let root = parser.parse(masked.clone());
    if !parser.errors.is_empty() {
        return Err(RewriteError::Parse(parser.errors.join("; ")));
    }
    let Some(MPNode {
        value: MPNodeType::Root(statements, _, _),
        ..
    }) = root
    else {
        return Err(RewriteError::Parse("no statements".into()));
    };

    let mut splices = Vec::new();
    let mut libraries = Vec::new();
    let mut found_setup = false;
    let mut optimised_style = false;

    for stmt in &statements {
        let MPNodeType::Statement(expr, _) = &stmt.value else {
            continue;
        };
        let remove = Splice {
            start: stmt.position.startbyte,
            end: statement_end(&masked, stmt.position.endbyte),
            text: String::new(),
        };
        match &expr.value {
            MPNodeType::Operation(lhs, op, _, _)
                if op == ":" && is_identifier(lhs, &["file_search_maxima", "file_search_lisp"]) =>
            {
                splices.push(remove);
            }
            MPNodeType::Operation(lhs, op, body, _)
                if op == ":=" && is_call_to(lhs, "STACK_SETUP") =>
            {
                found_setup = true;
                rewrite_setup(body, p, &mut splices)?;
            }
            MPNodeType::FunctionCall(name, args) if is_identifier(name, &["load"]) => {
                match args.as_slice() {
                    [
                        MPNode {
                            value: MPNodeType::String(lib),
                            ..
                        },
                    ] => {
                        if lib != "stackmaxima.mac" && lib != "stackmaxima" {
                            libraries.push(lib.clone());
                        }
                        splices.push(remove);
                    }
                    _ => warnings.push(format!(
                        "line {}: kept a load() whose argument is not a plain string",
                        stmt.position.startline
                    )),
                }
            }
            MPNodeType::FunctionCall(name, _) if is_identifier(name, &["STACK_SETUP"]) => {
                optimised_style = true;
                splices.push(remove);
            }
            MPNodeType::FunctionCall(name, _)
                if is_identifier(name, &["print"])
                    && masked[stmt.position.startbyte..stmt.position.endbyte]
                        .contains("STACK-Maxima started") =>
            {
                splices.push(remove);
            }
            _ => warnings.push(format!(
                "line {}: kept unrecognised statement '{}'",
                stmt.position.startline,
                abbreviate(&masked[stmt.position.startbyte..stmt.position.endbyte])
            )),
        }
    }
    if !found_setup {
        return Err(RewriteError::NoStackSetup);
    }

    let mut body = apply_splices(&masked, splices);
    body = collapse_blank_lines(&body);

    let mut core = String::new();
    core.push_str(&format!(
        "/* Rewritten by MaximaPool (rewrite version {REWRITE_VERSION}) from the endpoint's maximalocal.mac. */\n\n"
    ));
    for (var, dir, ext) in [
        ("file_search_maxima", p.stack_maxima_dir, "{mac,mc}"),
        ("file_search_lisp", p.stack_maxima_dir, "{lisp}"),
        ("file_search_maxima", p.logs_dir, "{mac,mc}"),
        ("file_search_lisp", p.logs_dir, "{lisp}"),
    ] {
        let pattern = format!("{}/###.{ext}", dir.display());
        core.push_str(&format!(
            "{var}:append([{}], {var})$\n",
            maxima_string(&pattern)
        ));
    }
    core.push('\n');
    core.push_str(body.trim_start());
    if !core.ends_with('\n') {
        core.push('\n');
    }

    Ok(Rewritten {
        core,
        libraries,
        optimised_style,
        warnings,
    })
}

fn rewrite_setup(
    body: &MPNode,
    p: &RewriteParams,
    splices: &mut Vec<Splice>,
) -> Result<(), RewriteError> {
    let wanted: [(&'static str, String, bool); 7] = [
        ("MAXIMA_PLATFORM", maxima_string("server"), false),
        (
            "MAXIMA_VERSION_NUM_EXPECTED",
            p.version.stack_version_num(),
            false,
        ),
        (
            "MAXIMA_VERSION_EXPECTED",
            maxima_string(p.version.as_str()),
            false,
        ),
        ("GNUPLOT_CMD", maxima_string(p.gnuplot), false),
        ("URL_BASE", maxima_string("!ploturl!"), false),
        ("maxima_tempdir", format!("{WORK_DIR_FN}()"), true),
        ("IMAGE_DIR", format!("{OUTPUT_DIR_FN}()"), true),
    ];
    let mut seen = [false; 7];
    for node in body.all_nodes_in_tree() {
        if let MPNodeType::Operation(lhs, op, rhs, _) = &node.value {
            if op != ":" {
                continue;
            }
            let MPNodeType::Identifier(name) = &lhs.value else {
                continue;
            };
            if let Some(i) = wanted.iter().position(|(w, _, _)| w == name) {
                seen[i] = true;
                splices.push(Splice {
                    start: rhs.position.startbyte,
                    end: rhs.position.endbyte,
                    text: wanted[i].1.clone(),
                });
            }
        }
    }
    for (i, (name, _, required)) in wanted.iter().enumerate() {
        if *required && !seen[i] {
            return Err(RewriteError::MissingSetting(name));
        }
    }
    Ok(())
}

fn is_identifier(node: &MPNode, names: &[&str]) -> bool {
    matches!(&node.value, MPNodeType::Identifier(n) if names.contains(&n.as_str()))
}

fn is_call_to(node: &MPNode, name: &str) -> bool {
    matches!(&node.value, MPNodeType::FunctionCall(f, _) if is_identifier(f, &[name]))
}

/// Extends a statement's end over its `$`/`;` terminator and the rest of the
/// line if that is only whitespace.
fn statement_end(src: &str, end: usize) -> usize {
    let b = src.as_bytes();
    let mut i = end;
    while i < b.len() && (b[i] == b' ' || b[i] == b'\t') {
        i += 1;
    }
    if i < b.len() && (b[i] == b'$' || b[i] == b';') {
        i += 1;
        let mut j = i;
        while j < b.len() && (b[j] == b' ' || b[j] == b'\t' || b[j] == b'\r') {
            j += 1;
        }
        if j < b.len() && b[j] == b'\n' {
            return j + 1;
        }
        return i;
    }
    end
}

fn apply_splices(src: &str, mut splices: Vec<Splice>) -> String {
    splices.sort_by_key(|s| s.start);
    let mut out = String::with_capacity(src.len());
    let mut pos = 0;
    for s in splices {
        debug_assert!(s.start >= pos, "overlapping splices");
        out.push_str(&src[pos..s.start]);
        out.push_str(&s.text);
        pos = s.end;
    }
    out.push_str(&src[pos..]);
    out
}

/// Replaces `:lisp` lines with spaces, keeping byte offsets intact.
fn mask_lisp_lines(src: &str, warnings: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(src.len());
    for (n, line) in src.split_inclusive('\n').enumerate() {
        if line.trim_start().starts_with(":lisp") {
            warnings.push(format!(
                "line {}: dropped ':lisp' line; it cannot be used in a loaded file",
                n + 1
            ));
            out.extend(line.chars().map(|c| if c == '\n' { '\n' } else { ' ' }));
        } else {
            out.push_str(line);
        }
    }
    out
}

fn collapse_blank_lines(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut blank_run = 0;
    for line in s.split_inclusive('\n') {
        if line.trim().is_empty() {
            blank_run += 1;
            if blank_run > 1 {
                continue;
            }
            out.push('\n');
        } else {
            blank_run = 0;
            out.push_str(line);
        }
    }
    out
}

fn abbreviate(s: &str) -> String {
    let one_line: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.chars().count() > 60 {
        format!("{}...", one_line.chars().take(57).collect::<String>())
    } else {
        one_line
    }
}

/// Which libraries to load: `maxima_libraries` from `endpoint.toml` if set,
/// otherwise always [`DEFAULT_LIBRARIES`]. Libraries the file loads beyond the
/// defaults are not loaded; the returned warning names them.
pub fn libraries_to_load(
    configured: Option<&[String]>,
    in_file: &[String],
) -> (Vec<String>, Option<String>) {
    if let Some(libs) = configured {
        return (libs.to_vec(), None);
    }
    let extra: Vec<&str> = in_file
        .iter()
        .map(String::as_str)
        .filter(|l| !DEFAULT_LIBRARIES.contains(l))
        .collect();
    let warning = (!extra.is_empty()).then(|| {
        format!(
            "maximalocal.mac loads {} beyond the default libraries ({}); only the defaults are loaded \
             unless maxima_libraries is set in endpoint.toml",
            extra.join(", "),
            DEFAULT_LIBRARIES.join(", ")
        )
    });
    (
        DEFAULT_LIBRARIES.iter().map(|l| l.to_string()).collect(),
        warning,
    )
}

/// The text loaded while building an image: the directory functions for the
/// build, the rewritten core, STACK itself, the libraries and a
/// marker proving everything loaded.
pub fn build_phase_script(
    core: &str,
    libraries: &[String],
    work_dir: &Path,
    output_dir: &Path,
) -> String {
    let mut s = dir_functions(work_dir, output_dir);
    s.push('\n');
    s.push_str(core);
    s.push_str("load(\"stackmaxima.mac\")$\n");
    for lib in libraries {
        s.push_str(&format!("load({})$\n", maxima_string(lib)));
    }
    s
}

/// The per-process setup sent to a freshly started image.
pub fn process_setup(work_dir: &Path, output_dir: &Path) -> String {
    format!(
        "{} STACK_SETUP(true)$\n",
        dir_functions(work_dir, output_dir)
    )
}

fn dir_functions(work_dir: &Path, output_dir: &Path) -> String {
    format!(
        "{WORK_DIR_FN}():={}$ {OUTPUT_DIR_FN}():={}$",
        maxima_string(&format!("{}/", work_dir.display())),
        maxima_string(&format!("{}/", output_dir.display()))
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    const SERVER: &str = include_str!("../tests/fixtures/maximalocal-server.mac");
    const OPTIMISED: &str = include_str!("../tests/fixtures/maximalocal-optimised.mac");

    fn params(v: &MaximaVersion) -> RewriteParams<'_> {
        RewriteParams {
            stack_maxima_dir: Path::new("/etc/maximapool/endpoints/prod/stack/stack/maxima"),
            logs_dir: Path::new("/var/lib/maximapool/prod/logs"),
            version: v,
            gnuplot: "/usr/bin/gnuplot",
        }
    }

    fn reparses(text: &str) {
        let mut p = StackMaximaParser::new_no_insertions();
        assert!(
            p.parse(text.to_string()).is_some() && p.errors.is_empty(),
            "{:?}\n{text}",
            p.errors
        );
    }

    #[test]
    fn server_style() {
        let v: MaximaVersion = "5.49.0".parse().unwrap();
        let r = rewrite_maximalocal(SERVER, &params(&v)).unwrap();
        assert_eq!(r.libraries, ["stats", "distrib"]);
        assert!(!r.optimised_style);
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        let c = &r.core;
        reparses(c);
        assert!(
            !c.contains("/var/www/moodle") && !c.contains("/var/moodledata"),
            "{c}"
        );
        assert!(c.contains("\"/etc/maximapool/endpoints/prod/stack/stack/maxima/###.{mac,mc}\""));
        assert!(c.contains("\"/var/lib/maximapool/prod/logs/###.{lisp}\""));
        assert!(c.contains("MAXIMA_VERSION_NUM_EXPECTED:49.0,"));
        assert!(c.contains("MAXIMA_VERSION_EXPECTED:\"5.49.0\","));
        assert!(c.contains("MAXIMA_PLATFORM:\"server\","));
        assert!(c.contains("maxima_tempdir:MAXIMAPOOL_WORK_DIR(),"));
        assert!(c.contains("IMAGE_DIR:MAXIMAPOOL_OUTPUT_DIR(),"));
        assert!(c.contains("GNUPLOT_CMD:\"/usr/bin/gnuplot\","));
        assert!(
            c.contains("stack_unit_si_prefix_code:["),
            "units block kept"
        );
        assert!(c.contains(r#"PLOT_TERM_OPT:"dynamic font \",11\" linewidth 1.2""#));
        assert!(!c.contains("load(") && !c.contains("STACK-Maxima started"));
    }

    #[test]
    fn optimised_style() {
        let v: MaximaVersion = "5.47.0".parse().unwrap();
        let r = rewrite_maximalocal(OPTIMISED, &params(&v)).unwrap();
        assert!(r.optimised_style);
        assert!(r.libraries.is_empty());
        assert!(r.warnings.is_empty(), "{:?}", r.warnings);
        reparses(&r.core);
        assert!(!r.core.contains("STACK_SETUP(true)"));
        assert!(r.core.contains("MAXIMA_PLATFORM:\"server\","));
    }

    #[test]
    fn both_styles_give_the_same_core() {
        let v: MaximaVersion = "5.47.0".parse().unwrap();
        let a = rewrite_maximalocal(SERVER, &params(&v)).unwrap().core;
        let b = rewrite_maximalocal(OPTIMISED, &params(&v)).unwrap().core;
        // Apart from MAXIMA_PLATFORM, which is rewritten, the files only differ
        // in what follows STACK_SETUP, which is removed.
        let setup =
            |s: &str| s[s.find("STACK_SETUP(ex)").unwrap()..s.find("true)$").unwrap()].to_string();
        assert_eq!(setup(&a), setup(&b));
        let head = |s: &str| s[..s.find("STACK_SETUP(ex)").unwrap()].to_string();
        assert_eq!(head(&a), head(&b));
    }

    #[test]
    fn library_choice() {
        let defaults: Vec<String> = DEFAULT_LIBRARIES.iter().map(|s| s.to_string()).collect();
        let s = |v: &[&str]| v.iter().map(|x| x.to_string()).collect::<Vec<_>>();

        // No configuration: always the defaults, whatever the file loads.
        for file in [s(&[]), s(&["stats"]), defaults.clone()] {
            let (libs, warning) = libraries_to_load(None, &file);
            assert_eq!(libs, defaults);
            assert!(warning.is_none());
        }
        // A library outside the defaults is reported, not loaded.
        let (libs, warning) = libraries_to_load(None, &s(&["stats", "lsquares"]));
        assert_eq!(libs, defaults);
        assert!(warning.unwrap().contains("lsquares"));

        // Configuration wins, even when empty.
        let (libs, warning) = libraries_to_load(Some(&s(&["lsquares"])), &s(&["stats"]));
        assert_eq!(libs, ["lsquares"]);
        assert!(warning.is_none());
        assert!(libraries_to_load(Some(&[]), &defaults).0.is_empty());
    }

    #[test]
    fn lisp_lines_and_unknown_statements() {
        let src = format!("{SERVER}:lisp (setq *foo* 1)\nmy_extra:42$\n");
        let v: MaximaVersion = "5.47.0".parse().unwrap();
        let r = rewrite_maximalocal(&src, &params(&v)).unwrap();
        assert_eq!(r.warnings.len(), 2, "{:?}", r.warnings);
        assert!(r.core.contains("my_extra:42$"));
        assert!(!r.core.contains(":lisp"));
        reparses(&r.core);
    }

    #[test]
    fn errors() {
        let v: MaximaVersion = "5.47.0".parse().unwrap();
        assert_eq!(
            rewrite_maximalocal("x:1$", &params(&v)),
            Err(RewriteError::NoStackSetup)
        );
        assert!(matches!(
            rewrite_maximalocal("x:(1$", &params(&v)),
            Err(RewriteError::Parse(_))
        ));
        let no_tmp = SERVER.replace("maxima_tempdir:", "other_dir:");
        assert_eq!(
            rewrite_maximalocal(&no_tmp, &params(&v)),
            Err(RewriteError::MissingSetting("maxima_tempdir"))
        );
    }

    #[test]
    fn paths_with_quotes_are_escaped() {
        let v: MaximaVersion = "5.47.0".parse().unwrap();
        let mut p = params(&v);
        p.stack_maxima_dir = Path::new("/odd\"dir");
        let r = rewrite_maximalocal(SERVER, &p).unwrap();
        assert!(r.core.contains(r#""/odd\"dir/###.{mac,mc}""#));
        reparses(&r.core);
    }
}
