// SPDX-License-Identifier: GPL-3.0-or-later
//! Endpoint names.

/// Path segments used by the server itself. Directories with these names are
/// not turned into endpoints.
pub const RESERVED_NAMES: [&str; 4] = ["metrics", "healthz", "readyz", "static"];

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InvalidName {
    #[error("endpoint name is empty")]
    Empty,
    #[error("endpoint name '{0}' may only contain A-Z, a-z, 0-9, '.', '_' and '-'")]
    BadCharacters(String),
    #[error("endpoint name '{0}' is not allowed ('.' and '..' are path components)")]
    Dots(String),
    #[error("endpoint name '{0}' is reserved by the server")]
    Reserved(String),
}

/// Checks that `name` can be used as the URL path segment of an endpoint.
pub fn validate_endpoint_name(name: &str) -> Result<(), InvalidName> {
    if name.is_empty() {
        return Err(InvalidName::Empty);
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
    {
        return Err(InvalidName::BadCharacters(name.to_string()));
    }
    if name == "." || name == ".." {
        return Err(InvalidName::Dots(name.to_string()));
    }
    if RESERVED_NAMES.contains(&name) {
        return Err(InvalidName::Reserved(name.to_string()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names() {
        assert!(validate_endpoint_name("production").is_ok());
        assert!(validate_endpoint_name("stack-4.6_test.1").is_ok());
        assert!(matches!(
            validate_endpoint_name(""),
            Err(InvalidName::Empty)
        ));
        assert!(matches!(
            validate_endpoint_name("a b"),
            Err(InvalidName::BadCharacters(_))
        ));
        assert!(matches!(
            validate_endpoint_name("ä"),
            Err(InvalidName::BadCharacters(_))
        ));
        assert!(matches!(
            validate_endpoint_name(".."),
            Err(InvalidName::Dots(_))
        ));
        assert!(matches!(
            validate_endpoint_name("metrics"),
            Err(InvalidName::Reserved(_))
        ));
    }
}
