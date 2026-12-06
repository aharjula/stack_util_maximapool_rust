// SPDX-License-Identifier: GPL-3.0-or-later
//! Generating an endpoint's `maximalocal.mac` from its STACK source code,
//! without running PHP.
//!
//! STACK writes `maximalocal.mac` from PHP, in
//! `stack/cas/installhelper.class.php`, and shows it on its healthcheck
//! page. The file has three parts:
//!
//! * the Maxima search paths for STACK's library and its log directory;
//! * `STACK_SETUP(ex):=block(...)`, which sets STACK's configuration
//!   variables (platform, directories, plot options, gnuplot, the expected
//!   Maxima version, the plot URL placeholder) and the unit definitions;
//! * the loads of `stackmaxima.mac` and the Maxima libraries, and a
//!   start-up message.
//!
//! Everything in it that depends on the site (paths, platform, Maxima
//! version, gnuplot command, libraries) is replaced by MaximaPool's own
//! values anyway, when the file is rewritten for server use
//! ([`crate::rewrite`]). What remains comes from the code of that STACK
//! version: the plot options, and the unit lists, which are three PHP
//! arrays in `stack/cas/casstring.units.class.php` (`$supportedprefix`,
//! `$supportedunits`, `$nonprefixunits`, spelt `$nonpreficunits` until
//! STACK 4.2). The shape of the file has been
//! the same since STACK 4.1; between releases only the units and,
//! rarely, the plot options change.
//!
//! So the file can be built from the sources: the unit arrays and the
//! literal plot options are read from the two PHP files, and the rest is
//! the template that the PHP code fills in. For every STACK release from
//! 3.5 on, the result is identical to what STACK's own PHP generates with
//! the same settings, apart from the line with the generation date.
//!
//! The generator refuses a STACK version whose `installhelper.class.php`
//! sets a configuration variable it does not know, or does not follow the
//! known template, because then the result could silently differ from
//! STACK's. Such an endpoint needs its `maximalocal.mac` supplied.

use std::path::Path;

/// The STACK source that writes the file, named in errors.
const INSTALLHELPER_PHP: &str = "installhelper.class.php";
/// The unit definitions, named in errors.
const UNITS_PHP: &str = "casstring.units.class.php";

/// The variables `STACK_SETUP` sets, in the order STACK writes them.
/// `PLOT_SIZE` is a Maxima list; the others are strings.
const BLOCK_SETTINGS: [&str; 10] = [
    "MAXIMA_PLATFORM",
    "maxima_tempdir",
    "IMAGE_DIR",
    "PLOT_SIZE",
    "PLOT_TERMINAL",
    "PLOT_TERM_OPT",
    "DEL_CMD",
    "GNUPLOT_CMD",
    "MAXIMA_VERSION_EXPECTED",
    "URL_BASE",
];

/// Settings whose value comes from the STACK code itself, read as the last
/// literal assignment in `installhelper.class.php`. They are assigned
/// unconditionally in every STACK version.
const FROM_SOURCE: [&str; 3] = ["PLOT_SIZE", "PLOT_TERMINAL", "PLOT_TERM_OPT"];

/// The site-dependent values, which a real STACK site takes from its
/// configuration. MaximaPool's rewrite replaces most of them.
#[derive(Debug, Clone)]
pub struct SiteSettings<'a> {
    /// STACK's Maxima library, `<qtype_stack>/stack/maxima`.
    pub stack_maxima_dir: &'a str,
    /// The log directory, also a search path.
    pub logs_dir: &'a str,
    /// `maxima_tempdir`, with a trailing slash.
    pub tmp_dir: &'a str,
    /// `IMAGE_DIR`, with a trailing slash.
    pub plots_dir: &'a str,
    /// `MAXIMA_PLATFORM`: "server" for a Maxima server.
    pub platform: &'a str,
    /// The Maxima version, as in STACK's setting (e.g. "5.47.0").
    pub maxima_version: &'a str,
    /// `GNUPLOT_CMD`.
    pub gnuplot: &'a str,
    /// The libraries loaded after `stackmaxima.mac`.
    pub libraries: &'a [String],
    /// What the "File generated on ..." comment says after "generated".
    pub generated: &'a str,
}

/// Why the file could not be generated.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum GenerateError {
    /// A source file is missing or unreadable.
    #[error("cannot read {0}: {1}")]
    Read(String, String),
    /// The sources do not match the template this generator knows.
    #[error(
        "{0}: {1}; this STACK version's maximalocal.mac cannot be generated, supply it \
         (copy it from STACK's healthcheck page)"
    )]
    Unsupported(&'static str, String),
}

/// Generates `maximalocal.mac` from STACK's `installhelper.class.php` and
/// `casstring.units.class.php` (both in `stack/cas/` of `qtype_stack`).
pub fn generate_for(
    installhelper: &Path,
    units: &Path,
    site: &SiteSettings,
) -> Result<String, GenerateError> {
    let read = |p: &Path| {
        std::fs::read_to_string(p)
            .map_err(|e| GenerateError::Read(p.display().to_string(), e.to_string()))
    };
    generate(&read(installhelper)?, &read(units)?, site)
}

/// Compares the unit definitions of a supplied `maximalocal.mac` with those
/// of the endpoint's STACK sources (`casstring.units.class.php`).
///
/// STACK writes its unit lists into `maximalocal.mac` when the file is
/// generated, so a file copied from a site's healthcheck page carries the
/// units of the STACK version that site ran at the time. When an endpoint's
/// STACK sources are later moved to another version and the file is kept,
/// the questions run with the old units, which shows up only as odd unit
/// answers. Returns a warning describing the difference, or `None` when the
/// units agree or cannot be compared (no unit lists in the file, or sources
/// older than STACK 3.5 or not understood).
pub fn units_differ(supplied: &str, units_php: &str) -> Option<String> {
    let expected = units_block(units_php).ok()?;
    let found = unit_lists(supplied);
    if found.is_empty() {
        return None;
    }
    let expected = unit_lists(&expected);
    let mut differences = Vec::new();
    for (name, want) in &expected {
        let Some((_, have)) = found.iter().find(|(n, _)| n == name) else {
            differences.push(format!("{name} is missing"));
            continue;
        };
        if squash(have) == squash(want) {
            continue;
        }
        if name.ends_with("_code") {
            let (have, want) = (list_items(have), list_items(want));
            let only = |a: &[String], b: &[String]| -> Vec<String> {
                a.iter().filter(|x| !b.contains(x)).cloned().collect()
            };
            let (missing, extra) = (only(&want, &have), only(&have, &want));
            let mut what = Vec::new();
            if !missing.is_empty() {
                what.push(format!("lacks {}", missing.join(" ")));
            }
            if !extra.is_empty() {
                what.push(format!("has {} not in the sources", extra.join(" ")));
            }
            if what.is_empty() {
                what.push("has them in another order".into());
            }
            differences.push(format!("{name} {}", what.join(" and ")));
        } else {
            differences.push(format!("{name} differs"));
        }
    }
    if differences.is_empty() {
        return None;
    }
    Some(format!(
        "the units in the supplied maximalocal.mac differ from those of the endpoint's STACK \
         sources ({}); the file is probably from another STACK version. Remove it to have it \
         generated from the sources, or replace it with the one from this STACK version's \
         healthcheck page",
        differences.join("; ")
    ))
}

/// [`units_differ`] for an endpoint directory: compares with the endpoint's
/// `stack/stack/cas/casstring.units.class.php`, if it has one.
pub fn supplied_units_warning(supplied: &str, endpoint_dir: &Path) -> Option<String> {
    let php =
        std::fs::read_to_string(endpoint_dir.join(mp_config::discovery::STACK_UNITS_PHP)).ok()?;
    units_differ(supplied, &php)
}

/// The `stack_unit_*:[...]` assignments of a `maximalocal.mac`, as name and
/// list text.
fn unit_lists(mac: &str) -> Vec<(String, String)> {
    mac.lines()
        .filter_map(|l| {
            let (name, rest) = l.trim().split_once(':')?;
            if !name.starts_with("stack_unit_") {
                return None;
            }
            Some((
                name.to_string(),
                rest.trim().trim_end_matches(',').to_string(),
            ))
        })
        .collect()
}

/// A list without whitespace, for comparing.
fn squash(list: &str) -> String {
    list.chars().filter(|c| !c.is_whitespace()).collect()
}

/// The items of a list of unit codes, `[m, l, L]`.
fn list_items(list: &str) -> Vec<String> {
    list.trim()
        .trim_start_matches('[')
        .trim_end_matches(']')
        .split(',')
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty())
        .collect()
}

/// Generates `maximalocal.mac` from the texts of `installhelper.class.php`
/// and `casstring.units.class.php`.
pub fn generate(
    installhelper: &str,
    units: &str,
    site: &SiteSettings,
) -> Result<String, GenerateError> {
    let unsupported = |why: String| GenerateError::Unsupported(INSTALLHELPER_PHP, why);
    for marker in [
        "STACK_SETUP(ex):=block(",
        "MAXIMA_VERSION_NUM_EXPECTED:",
        "maximalocal_units()",
        "load(\"stackmaxima.mac\")",
    ] {
        if !installhelper.contains(marker) {
            return Err(unsupported(format!("'{marker}' not found")));
        }
    }
    let assignments = block_assignments(installhelper);
    let mut keys: Vec<&str> = Vec::new();
    for (key, _) in &assignments {
        if !BLOCK_SETTINGS.contains(&key.as_str()) {
            return Err(unsupported(format!("unknown setting {key}")));
        }
        if !keys.contains(&key.as_str()) {
            keys.push(key);
        }
    }
    if !BLOCK_SETTINGS
        .iter()
        .filter(|k| keys.contains(k))
        .eq(keys.iter())
    {
        return Err(unsupported(format!(
            "settings in an unknown order: {}",
            keys.join(", ")
        )));
    }
    for k in ["MAXIMA_PLATFORM", "MAXIMA_VERSION_EXPECTED", "URL_BASE"] {
        if !keys.contains(&k) {
            return Err(unsupported(format!("{k} is not set")));
        }
    }
    let literal = |key: &str| {
        assignments
            .iter()
            .rev()
            .find(|(k, v)| k == key && v.is_some())
            .and_then(|(_, v)| v.clone())
    };

    let mut out = String::new();
    out.push_str(HEADER);
    out.push_str(&format!("/* File generated {} */\n\n", site.generated));
    out.push_str("/* Add the location to Maxima's search path */\n");
    for (dir, list, ext) in [
        (site.stack_maxima_dir, "file_search_maxima", "{mac,mc}"),
        (site.stack_maxima_dir, "file_search_lisp", "{lisp}"),
        (site.logs_dir, "file_search_maxima", "{mac,mc}"),
        (site.logs_dir, "file_search_lisp", "{lisp}"),
    ] {
        out.push_str(&format!(
            "{list}:append( [sconcat(\"{dir}/###.{ext}\")] , {list})$\n"
        ));
    }
    out.push_str("\nSTACK_SETUP(ex):=block(\n");
    out.push_str(&format!(
        "    MAXIMA_VERSION_NUM_EXPECTED:{},\n",
        version_num(site.maxima_version)
    ));
    for key in &keys {
        let value = match *key {
            "MAXIMA_PLATFORM" => site.platform.to_string(),
            "maxima_tempdir" => site.tmp_dir.to_string(),
            "IMAGE_DIR" => site.plots_dir.to_string(),
            "DEL_CMD" => "rm".to_string(),
            "GNUPLOT_CMD" => site.gnuplot.to_string(),
            "MAXIMA_VERSION_EXPECTED" => site.maxima_version.to_string(),
            "URL_BASE" => "!ploturl!".to_string(),
            k if FROM_SOURCE.contains(&k) => {
                literal(k).ok_or_else(|| unsupported(format!("{k} is not a literal")))?
            }
            k => return Err(unsupported(format!("no value known for {k}"))),
        };
        if *key == "PLOT_SIZE" {
            out.push_str(&format!("    {key}:{value},\n"));
        } else {
            out.push_str(&format!("    {key}:\"{value}\",\n"));
        }
    }
    out.push_str(&units_block(units)?);
    out.push_str("    true)$\n");
    out.push_str("/* Load the main libraries. */\nload(\"stackmaxima.mac\")$\n");
    for lib in site.libraries {
        out.push_str(&format!("load(\"{lib}\")$\n"));
    }
    out.push_str(
        "print(sconcat(\"[ STACK-Maxima started, library version \", stackmaximaversion, \" ]\"))$\n",
    );
    Ok(out)
}

const HEADER: &str = "\
/* ***********************************************************************/
/* This file is automatically generated at installation time.            */
/* The purpose is to transfer configuration settings to Maxima.          */
/* Hence, you should not edit this file.  Edit your configuration.       */
/* This file is regularly overwritten, so your changes will be lost.     */
/* ***********************************************************************/

";

/// `MAXIMA_VERSION_NUM_EXPECTED` as STACK computes it: the version without
/// its first two characters, as a PHP float ("5.47.0" gives 47).
fn version_num(version: &str) -> String {
    let rest = version.get(2..).unwrap_or("");
    // PHP's (float) takes the longest numeric prefix.
    let mut end = 0;
    let mut dot = false;
    for (i, c) in rest.char_indices() {
        if c.is_ascii_digit() {
            end = i + 1;
        } else if c == '.' && !dot {
            dot = true;
        } else {
            break;
        }
    }
    let n: f64 = rest[..end].parse().unwrap_or(0.0);
    format!("{n}")
}

/// Every `$this->blocksettings['KEY'] = VALUE;` in source order, with the
/// value if it is a single string literal.
fn block_assignments(php: &str) -> Vec<(String, Option<String>)> {
    let code = strip_php_comments(php);
    let mut out = Vec::new();
    let needle = "$this->blocksettings[";
    let mut rest = code.as_str();
    while let Some(i) = rest.find(needle) {
        rest = &rest[i + needle.len()..];
        let mut lexer = Lexer::new(rest);
        let Some(Token::Str(key)) = lexer.next() else {
            continue;
        };
        if lexer.next() != Some(Token::Punct(']')) || lexer.next() != Some(Token::Punct('=')) {
            continue;
        }
        let value = match (lexer.next(), lexer.next()) {
            (Some(Token::Str(v)), Some(Token::Punct(';'))) => Some(v),
            _ => None,
        };
        out.push((key, value));
    }
    out
}

/// The units part of `STACK_SETUP`, as `maximalocal_units()` writes it.
fn units_block(php: &str) -> Result<String, GenerateError> {
    let unsupported = |why: String| GenerateError::Unsupported(UNITS_PHP, why);
    if !php.contains("function maximalocal_units") {
        return Err(unsupported("no maximalocal_units()".into()));
    }
    let mut out = String::from("    /* Define units available in STACK. */\n");
    for (array, prefix, second) in [
        ("supportedprefix", "stack_unit_si_prefix", "multiplier"),
        ("supportedunits", "stack_unit_si_unit", "conversions"),
        ("nonprefixunits", "stack_unit_other_unit", "conversions"),
    ] {
        // Until STACK 4.2 the last array was spelt $nonpreficunits.
        let rows = static_array(php, array)
            .or_else(|e| match array {
                "nonprefixunits" => static_array(php, "nonpreficunits").map_err(|_| e),
                _ => Err(e),
            })
            .map_err(|e| unsupported(format!("${array}: {e}")))?;
        let column = |i: usize| -> Result<Vec<&str>, GenerateError> {
            rows.iter()
                .map(|r| {
                    r.get(i).map(String::as_str).ok_or_else(|| {
                        unsupported(format!("${array}: an entry has fewer than 3 fields"))
                    })
                })
                .collect()
        };
        let tex: Vec<String> = column(2)?.into_iter().map(unit_tex).collect();
        out.push_str(&format!("    {prefix}_code:[{}],\n", column(0)?.join(", ")));
        out.push_str(&format!(
            "    {prefix}_{second}:[{}],\n",
            column(1)?.join(", ")
        ));
        out.push_str(&format!("    {prefix}_tex:[{}],\n", tex.join(", ")));
    }
    Ok(out)
}

/// `maximalocal_units_tex()`: TeX that starts with a backslash is used as
/// it is, anything else is set upright; as a Maxima string.
fn unit_tex(tex: &str) -> String {
    if tex.starts_with('\\') {
        format!("\"\\{tex}\"")
    } else {
        format!("\"\\\\mathrm{{{tex}}}\"")
    }
}

/// The rows of `private static $name = [[...], ...];` (or `array(...)`),
/// each a list of string literals.
fn static_array(php: &str, name: &str) -> Result<Vec<Vec<String>>, String> {
    let code = strip_php_comments(php);
    let decl = format!("${name}");
    let start = code
        .match_indices(&decl)
        .map(|(i, _)| i + decl.len())
        .find(|&i| code[i..].trim_start().starts_with('='))
        .ok_or("not found")?;
    let mut lexer = Lexer::new(&code[start..]);
    if lexer.next() != Some(Token::Punct('=')) {
        return Err("not an assignment".into());
    }
    let mut rows = Vec::new();
    expect_open(&mut lexer)?;
    loop {
        match lexer.next() {
            Some(Token::Open) => {
                let mut row = Vec::new();
                loop {
                    match lexer.next() {
                        Some(Token::Str(s)) => row.push(s),
                        Some(Token::Punct(',')) => {}
                        Some(Token::Close) => break,
                        other => return Err(format!("unexpected {other:?} in an entry")),
                    }
                }
                rows.push(row);
            }
            Some(Token::Punct(',')) => {}
            Some(Token::Close) => break,
            other => return Err(format!("unexpected {other:?}")),
        }
    }
    if rows.is_empty() {
        return Err("empty".into());
    }
    Ok(rows)
}

fn expect_open(lexer: &mut Lexer) -> Result<(), String> {
    match lexer.next() {
        Some(Token::Open) => Ok(()),
        other => Err(format!("expected an array, found {other:?}")),
    }
}

/// PHP code with its comments blanked out (strings are kept intact).
fn strip_php_comments(php: &str) -> String {
    let b = php.as_bytes();
    let mut out = String::with_capacity(php.len());
    let mut i = 0;
    let mut start = 0;
    while i < b.len() {
        match b[i] {
            q @ (b'\'' | b'"') => {
                i += 1;
                while i < b.len() && b[i] != q {
                    if b[i] == b'\\' {
                        i += 1;
                    }
                    i += 1;
                }
                i += 1;
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                out.push_str(&php[start..i]);
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                start = i;
            }
            b'#' => {
                out.push_str(&php[start..i]);
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                start = i;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                out.push_str(&php[start..i]);
                i += 2;
                while i + 1 < b.len() && !(b[i] == b'*' && b[i + 1] == b'/') {
                    i += 1;
                }
                i = (i + 2).min(b.len());
                out.push(' ');
                start = i;
            }
            _ => i += 1,
        }
    }
    out.push_str(&php[start.min(php.len())..]);
    out
}

#[derive(Debug, PartialEq)]
enum Token {
    /// `[` or `array(`.
    Open,
    /// `]` or `)`.
    Close,
    Str(String),
    Punct(char),
    Other,
}

/// Just enough of a PHP lexer for array literals of strings.
struct Lexer<'a> {
    s: &'a str,
}

impl<'a> Lexer<'a> {
    fn new(s: &'a str) -> Self {
        Lexer { s }
    }

    fn next(&mut self) -> Option<Token> {
        self.s = self.s.trim_start();
        let c = self.s.chars().next()?;
        if let Some(rest) = self.s.strip_prefix("array") {
            if let Some(rest) = rest.trim_start().strip_prefix('(') {
                self.s = rest;
                return Some(Token::Open);
            }
        }
        let (tok, len) = match c {
            '[' => (Token::Open, 1),
            ']' | ')' => (Token::Close, 1),
            '\'' => return self.single_quoted(),
            '"' => return self.double_quoted(),
            ',' | ';' | '=' => (Token::Punct(c), 1),
            _ => (Token::Other, c.len_utf8()),
        };
        // `]` closes an array but also a key (`[...]`): callers tell them
        // apart by context, so report it as both.
        let tok = if c == ']' { Token::Punct(']') } else { tok };
        self.s = &self.s[len..];
        Some(match tok {
            Token::Punct(']') if self.closing_array() => Token::Close,
            t => t,
        })
    }

    /// After a `]`: whether it closed an array rather than a key. A key's
    /// `]` is followed by `=` or `[`.
    fn closing_array(&self) -> bool {
        let t = self.s.trim_start();
        !(t.starts_with('=') && !t.starts_with("=>")) && !t.starts_with('[')
    }

    /// A single-quoted PHP string: only `\\` and `\'` are escapes.
    fn single_quoted(&mut self) -> Option<Token> {
        let mut out = String::new();
        let mut chars = self.s.char_indices().skip(1);
        while let Some((i, c)) = chars.next() {
            match c {
                '\'' => {
                    self.s = &self.s[i + 1..];
                    return Some(Token::Str(out));
                }
                '\\' => match chars.next() {
                    Some((_, e @ ('\\' | '\''))) => out.push(e),
                    Some((_, e)) => {
                        out.push('\\');
                        out.push(e);
                    }
                    None => break,
                },
                c => out.push(c),
            }
        }
        self.s = "";
        None
    }

    /// A double-quoted PHP string with the common escapes; strings that
    /// interpolate variables are not used in these arrays.
    fn double_quoted(&mut self) -> Option<Token> {
        let mut out = String::new();
        let mut chars = self.s.char_indices().skip(1);
        while let Some((i, c)) = chars.next() {
            match c {
                '"' => {
                    self.s = &self.s[i + 1..];
                    return Some(Token::Str(out));
                }
                '\\' => match chars.next() {
                    Some((_, 'n')) => out.push('\n'),
                    Some((_, 't')) => out.push('\t'),
                    Some((_, e @ ('\\' | '"' | '$'))) => out.push(e),
                    Some((_, e)) => {
                        out.push('\\');
                        out.push(e);
                    }
                    None => break,
                },
                c => out.push(c),
            }
        }
        self.s = "";
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn notices_units_from_another_stack_version() {
        let block = units_block(UNITS).unwrap();
        let file = format!("STACK_SETUP(ex):=block(\n{block}    true)$\n");
        assert_eq!(units_differ(&file, UNITS), None);
        // Whitespace does not matter.
        assert_eq!(units_differ(&file.replace(", ", ","), UNITS), None);

        let old = file.replace(
            "stack_unit_si_prefix_code:[k, u]",
            "stack_unit_si_prefix_code:[k, q, Q]",
        );
        let w = units_differ(&old, UNITS).expect("a difference");
        assert!(
            w.contains("stack_unit_si_prefix_code lacks u and has q Q not in the sources"),
            "{w}"
        );
        let old = file.replace(
            "stack_unit_si_prefix_multiplier:[10^3",
            "stack_unit_si_prefix_multiplier:[1000",
        );
        assert!(
            units_differ(&old, UNITS)
                .unwrap()
                .contains("stack_unit_si_prefix_multiplier differs")
        );

        // Nothing to compare: no unit lists in the file, or sources older
        // than STACK 3.5.
        assert_eq!(units_differ("STACK_SETUP(ex):=block(true)$", UNITS), None);
        assert_eq!(units_differ(&old, "<?php class x {}"), None);
    }

    const UNITS: &str = r#"<?php
class stack_cas_casstring_units {
    // A comment with 'quotes'.
    private static $supportedprefix = [
        ['k', '10^3', 'k', 'kilo'],
        ['u', '10^-6', '\mu ', 'micro'], /* trailing */
    ];
    private static $supportedunits = array(
        array('m', 'm', 'm', 'meter'),
        array('ohm', '(kg*m^2)/(s^3*A^2)', '\Omega', 'ohm'),
    );
    private static $nonprefixunits = [
        ['deg', 'pi*rad/180', '{}^{o}', 'degrees'],
    ];
    public static function maximalocal_units() {}
}
"#;

    const HELPER: &str = r#"<?php
        $this->blocksettings['MAXIMA_PLATFORM'] = $this->settings->platform;
        $this->blocksettings['maxima_tempdir'] = x('/stack/tmp/');
        $this->blocksettings['IMAGE_DIR']     = x('/stack/plots/');
        $this->blocksettings['PLOT_SIZE'] = '[450,300]';
        $this->blocksettings['PLOT_TERMINAL'] = 'png';
        $this->blocksettings['PLOT_TERM_OPT'] = 'large transparent';
        $this->blocksettings['PLOT_TERMINAL'] = 'svg';
        // Note, the quotes need to be protected below.
        $this->blocksettings['PLOT_TERM_OPT'] = 'dynamic font \",11\" linewidth 1.2';
        if ($win) {
            $this->blocksettings['DEL_CMD']     = 'del';
        } else {
            $this->blocksettings['DEL_CMD']     = 'rm';
        }
        $this->blocksettings['GNUPLOT_CMD'] = 'gnuplot';
        $this->blocksettings['MAXIMA_VERSION_EXPECTED'] = $this->settings->maximaversion;
        $this->blocksettings['URL_BASE']       = '!ploturl!';
        if ($win) {
            $this->blocksettings['URL_BASE']       = '!ploturl!/';
        }
        STACK_SETUP(ex):=block(  MAXIMA_VERSION_NUM_EXPECTED: maximalocal_units() load("stackmaxima.mac")
"#;

    fn site<'a>(libs: &'a [String]) -> SiteSettings<'a> {
        SiteSettings {
            stack_maxima_dir: "/s/stack/maxima",
            logs_dir: "/l",
            tmp_dir: "/t/",
            plots_dir: "/p/",
            platform: "server",
            maxima_version: "5.47.0",
            gnuplot: "gnuplot",
            libraries: libs,
            generated: "by a test",
        }
    }

    #[test]
    fn generates_the_template() {
        let libs = vec!["stats".to_string()];
        let text = generate(HELPER, UNITS, &site(&libs)).unwrap();
        assert!(
            text.contains("    MAXIMA_VERSION_NUM_EXPECTED:47,\n    MAXIMA_PLATFORM:\"server\",\n")
        );
        assert!(text.contains("    PLOT_SIZE:[450,300],\n    PLOT_TERMINAL:\"svg\",\n"));
        assert!(text.contains("    PLOT_TERM_OPT:\"dynamic font \\\",11\\\" linewidth 1.2\",\n"));
        assert!(text.contains("    DEL_CMD:\"rm\",\n"));
        assert!(text.contains("    URL_BASE:\"!ploturl!\",\n"));
        assert!(text.contains("    stack_unit_si_prefix_code:[k, u],\n"));
        assert!(text.contains("    stack_unit_si_prefix_tex:[\"\\\\mathrm{k}\", \"\\\\mu \"],\n"));
        assert!(text.contains("    stack_unit_si_unit_conversions:[m, (kg*m^2)/(s^3*A^2)],\n"));
        assert!(text.contains("    stack_unit_si_unit_tex:[\"\\\\mathrm{m}\", \"\\\\Omega\"],\n"));
        assert!(text.contains("    stack_unit_other_unit_tex:[\"\\\\mathrm{{}^{o}}\"],\n"));
        assert!(text.ends_with(
            "    true)$\n/* Load the main libraries. */\nload(\"stackmaxima.mac\")$\nload(\"stats\")$\n\
             print(sconcat(\"[ STACK-Maxima started, library version \", stackmaximaversion, \" ]\"))$\n"
        ));
    }

    #[test]
    fn refuses_unknown_templates() {
        let helper = HELPER.replace("'DEL_CMD'", "'NEW_SETTING'");
        let e = generate(&helper, UNITS, &site(&[])).unwrap_err();
        assert!(e.to_string().contains("unknown setting NEW_SETTING"), "{e}");
        let e = generate(
            &HELPER.replace("maximalocal_units()", ""),
            UNITS,
            &site(&[]),
        )
        .unwrap_err();
        assert!(e.to_string().contains("maximalocal_units()"), "{e}");
        let e = generate(HELPER, &UNITS.replace("$nonprefixunits", "$x"), &site(&[])).unwrap_err();
        assert!(e.to_string().contains("$nonprefixunits: not found"), "{e}");
    }

    #[test]
    fn version_numbers_as_php_computes_them() {
        assert_eq!(version_num("5.47.0"), "47");
        assert_eq!(version_num("5.49.1"), "49.1");
        assert_eq!(version_num("5.41"), "41");
    }

    /// Compares with STACK's own PHP output, for every release, when
    /// `MP_TEST_STACK_REFS` names a directory with `orig/<tag>/` (the two
    /// PHP files of each release) and `ref/<tag>.mac` (what STACK's PHP
    /// generated with the settings below), as `tests/stack-refs/make-refs.sh`
    /// builds it from a STACK git checkout.
    #[test]
    #[ignore]
    fn identical_to_stacks_php_output() {
        let Ok(dir) = std::env::var("MP_TEST_STACK_REFS") else {
            return;
        };
        let dir = Path::new(&dir);
        let mut checked = 0;
        let mut refused = Vec::new();
        for entry in std::fs::read_dir(dir.join("orig")).unwrap() {
            let tag = entry.unwrap().file_name().to_string_lossy().into_owned();
            let Ok(expected) = std::fs::read_to_string(dir.join("ref").join(format!("{tag}.mac")))
            else {
                continue;
            };
            let read = |f: &str| std::fs::read_to_string(dir.join("orig").join(&tag).join(f)).ok();
            let (Some(helper), Some(units)) = (
                read("installhelper.class.php"),
                read("casstring.units.class.php"),
            ) else {
                refused.push(format!("{tag}: no units file"));
                continue;
            };
            // STACK only loads the libraries its version supports; which
            // ones does not matter here (MaximaPool chooses its own).
            let libs: Vec<String> = expected
                .lines()
                .filter_map(|l| l.strip_prefix("load(\"")?.strip_suffix("\")$"))
                .filter(|l| *l != "stackmaxima.mac")
                .map(String::from)
                .collect();
            let s = SiteSettings {
                stack_maxima_dir: "/MOODLE/question/type/stack/stack/maxima",
                logs_dir: "/DATA/stack/logs",
                tmp_dir: "/DATA/stack/tmp/",
                plots_dir: "/DATA/stack/plots/",
                platform: "server",
                maxima_version: "5.47.0",
                gnuplot: "gnuplot",
                libraries: &libs,
                generated: "on",
            };
            match generate(&helper, &units, &s) {
                Ok(text) => {
                    let strip = |t: &str| {
                        t.lines()
                            .filter(|l| !l.starts_with("/* File generated"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    };
                    assert_eq!(strip(&text), strip(&expected), "{tag}");
                    assert_eq!(units_differ(&expected, &units), None, "{tag}");
                    checked += 1;
                }
                Err(e) => refused.push(format!("{tag}: {e}")),
            }
        }
        refused.sort();
        eprintln!(
            "identical for {checked} releases; refused:\n{}",
            refused.join("\n")
        );
        assert!(checked > 0);
    }

    /// With the references of `identical_to_stacks_php_output`: a release's
    /// file checked against every other release's sources warns exactly
    /// when their unit definitions differ.
    #[test]
    #[ignore = "needs MP_TEST_STACK_REFS"]
    fn units_warning_across_stack_releases() {
        let Ok(dir) = std::env::var("MP_TEST_STACK_REFS") else {
            return;
        };
        let dir = Path::new(&dir);
        let mut releases = Vec::new();
        for entry in std::fs::read_dir(dir.join("orig")).unwrap() {
            let tag = entry.unwrap().file_name().to_string_lossy().into_owned();
            let file = std::fs::read_to_string(dir.join("ref").join(format!("{tag}.mac")));
            let php = std::fs::read_to_string(
                dir.join("orig")
                    .join(&tag)
                    .join("casstring.units.class.php"),
            );
            if let (Ok(file), Ok(php)) = (file, php) {
                if let Ok(block) = units_block(&php) {
                    releases.push((tag, file, php, block));
                }
            }
        }
        let (mut warned, mut same) = (0, 0);
        for (a, file, _, block_a) in &releases {
            for (b, _, php, block_b) in &releases {
                let w = units_differ(file, php);
                assert_eq!(
                    w.is_some(),
                    block_a != block_b,
                    "{a} file, {b} sources: {w:?}"
                );
                if w.is_some() {
                    warned += 1;
                } else {
                    same += 1;
                }
            }
        }
        let sample = releases
            .iter()
            .find(|(t, ..)| t == "v4.4.0")
            .zip(releases.iter().find(|(t, ..)| t == "HEAD"))
            .and_then(|((_, f, ..), (_, _, p, _))| units_differ(f, p));
        eprintln!(
            "{} releases: {warned} pairs warned, {same} pairs agree; v4.4.0 file with HEAD sources: {sample:?}",
            releases.len()
        );
        assert!(warned > 0 && same > 0);
    }
}
