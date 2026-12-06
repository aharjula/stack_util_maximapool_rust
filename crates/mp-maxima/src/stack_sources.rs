// SPDX-License-Identifier: GPL-3.0-or-later
//! Facts read from the STACK source tree of an endpoint, without running PHP.
//!
//! * [`supported_maxima_versions`]: STACK's admin settings
//!   (`stack/settings.php`) offer a select of Maxima versions,
//!   `qtype_stack/maximaversion`, whose option list names every version that
//!   STACK release supports. The list is read as PHP string literals; the
//!   `default` option is ignored.
//! * [`stack_library_version`]: `stackmaxima.mac` assigns
//!   `stackmaximaversion:<date>`. The smoke test compares it with what the
//!   built image reports, which proves the image loaded this endpoint's
//!   library and not another.

use crate::MaximaVersion;

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum StackSourceError {
    #[error("settings.php: no 'qtype_stack/maximaversion' setting found")]
    NoVersionSetting,
    #[error("settings.php: the 'qtype_stack/maximaversion' option list could not be read")]
    BadVersionList,
    #[error("settings.php: the 'qtype_stack/maximaversion' option list names no versions")]
    NoVersions,
    #[error("stackmaxima.mac: no 'stackmaximaversion:<number>' assignment found")]
    NoLibraryVersion,
}

/// The Maxima versions STACK supports, from the options of the
/// `qtype_stack/maximaversion` select in `settings.php`, sorted ascending.
/// The `default` option is ignored.
pub fn supported_maxima_versions(
    settings_php: &str,
) -> Result<Vec<MaximaVersion>, StackSourceError> {
    let start = settings_php
        .find("'qtype_stack/maximaversion'")
        .or_else(|| settings_php.find("\"qtype_stack/maximaversion\""))
        .ok_or(StackSourceError::NoVersionSetting)?;
    let rest = &settings_php[start..];
    let list = option_list(rest).ok_or(StackSourceError::BadVersionList)?;

    let mut versions: Vec<MaximaVersion> = php_strings(list)
        .iter()
        .filter_map(|s| s.parse().ok())
        .collect();
    versions.sort();
    versions.dedup();
    if versions.is_empty() {
        return Err(StackSourceError::NoVersions);
    }
    Ok(versions)
}

/// Finds the first `[ ... ]` or `array( ... )` in `text`, skipping strings and
/// comments, and returns its inside.
fn option_list(text: &str) -> Option<&str> {
    let b = text.as_bytes();
    let mut i = 0;
    let mut open: Option<(usize, u8, u8)> = None; // start, open, close
    let mut depth = 0;
    while i < b.len() {
        match b[i] {
            b'\'' | b'"' => {
                i = skip_php_string(b, i)?;
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'/') => {
                while i < b.len() && b[i] != b'\n' {
                    i += 1;
                }
                continue;
            }
            b'/' if b.get(i + 1) == Some(&b'*') => {
                i = text[i + 2..].find("*/").map(|p| i + 2 + p + 2)?;
                continue;
            }
            c => match open {
                None => {
                    if c == b'[' {
                        open = Some((i + 1, b'[', b']'));
                        depth = 1;
                    } else if text[i..].len() >= 6 && text[i..i + 6].eq_ignore_ascii_case("array(")
                    {
                        open = Some((i + 6, b'(', b')'));
                        depth = 1;
                        i += 6;
                        continue;
                    } else if c == b';' {
                        return None; // end of the statement without a list
                    }
                }
                Some((s, o, cl)) => {
                    if c == o {
                        depth += 1;
                    } else if c == cl {
                        depth -= 1;
                        if depth == 0 {
                            return Some(&text[s..i]);
                        }
                    }
                }
            },
        }
        i += 1;
    }
    None
}

/// Returns the index just after the PHP string literal starting at `i`.
fn skip_php_string(b: &[u8], i: usize) -> Option<usize> {
    let q = b[i];
    let mut j = i + 1;
    while j < b.len() {
        match b[j] {
            b'\\' => j += 2,
            c if c == q => return Some(j + 1),
            _ => j += 1,
        }
    }
    None
}

/// The contents of all simple (escape-free) string literals in `text`.
fn php_strings(text: &str) -> Vec<String> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'\'' || b[i] == b'"' {
            match skip_php_string(b, i) {
                Some(end) => {
                    out.push(text[i + 1..end - 1].to_string());
                    i = end;
                }
                None => break,
            }
        } else {
            i += 1;
        }
    }
    out
}

/// The `stackmaximaversion:<digits>` value from `stackmaxima.mac`.
pub fn stack_library_version(stackmaxima_mac: &str) -> Result<String, StackSourceError> {
    let mut found = None;
    for line in stackmaxima_mac.lines() {
        let t = line.trim_start();
        if let Some(rest) = t.strip_prefix("stackmaximaversion") {
            if let Some(rest) = rest.trim_start().strip_prefix(':') {
                let digits: String = rest
                    .trim_start()
                    .chars()
                    .take_while(|c| c.is_ascii_digit())
                    .collect();
                if !digits.is_empty() {
                    found = Some(digits); // the last assignment wins, as in Maxima
                }
            }
        }
    }
    found.ok_or(StackSourceError::NoLibraryVersion)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn real_settings_php() {
        let text = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../moodle-qtype_stack/settings.php"
        ));
        let Ok(text) = text else {
            eprintln!("skipped: moodle-qtype_stack not next to the workspace");
            return;
        };
        let v = supported_maxima_versions(&text).unwrap();
        assert_eq!(v.first().unwrap().as_str(), "5.40.0");
        assert!(v.iter().any(|v| v.as_str() == "5.49.0"));
    }

    #[test]
    fn modern_and_legacy_syntax() {
        let modern = r#"
            $settings->add(new admin_setting_configselect('qtype_stack/maximaversion',
                get_string('x', 'qtype_stack'), get_string('y', 'qtype_stack'), null,
                [ /* ] */ '5.41.0' => '5.41.0', // ]
                  '5.40.0' => '5.40.0', 'default' => 'default', ]));
            $settings->add(new admin_setting_configtext('qtype_stack/castimeout', ['9.9.9']));
        "#;
        let v = supported_maxima_versions(modern).unwrap();
        let v: Vec<_> = v.iter().map(|v| v.as_str()).collect();
        assert_eq!(v, ["5.40.0", "5.41.0"]);

        let legacy = r#"new admin_setting_configselect('qtype_stack/maximaversion', 'a', 'b', null,
              array('5.25.1' => '5.25.1', 'default' => 'default'));"#;
        assert_eq!(
            supported_maxima_versions(legacy).unwrap()[0].as_str(),
            "5.25.1"
        );
    }

    #[test]
    fn missing() {
        assert_eq!(
            supported_maxima_versions("<?php"),
            Err(StackSourceError::NoVersionSetting)
        );
        assert_eq!(
            supported_maxima_versions("'qtype_stack/maximaversion', ['default' => 'default']"),
            Err(StackSourceError::NoVersions)
        );
    }

    #[test]
    fn library_version() {
        let text = "/* stackmaximaversion:1 */\nstackmaximaversion:2026111800$\n";
        assert_eq!(stack_library_version(text).unwrap(), "2026111800");
        assert!(stack_library_version("x:1$").is_err());
    }
}
