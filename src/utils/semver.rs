use crate::error::{ApiForgeError, Result};
use once_cell::sync::Lazy;
use regex::Regex;
use semver::Version;
use std::str::FromStr;

/// Matches an embedded `MAJOR.MINOR.PATCH` (with optional pre-release/build)
/// anywhere inside a larger string, so we can recover the version from tags
/// that use a non-`v` prefix such as `release-1.2.3`.
static SEMVER_IN_TEXT: Lazy<Regex> =
    Lazy::new(|| Regex::new(r"\d+\.\d+\.\d+(?:[-+][0-9A-Za-z.-]+)?").unwrap());

/// Parse a semver out of a git tag, tolerating a surrounding prefix/suffix.
///
/// Apiforge tags are `tag_format`-shaped (`v{version}`, `release-{version}`,
/// …). The fast path handles the common `v`-prefixed / bare form; otherwise
/// the first embedded semver substring is extracted. Returns `None` when no
/// semantic version can be found, so non-release tags sort last instead of
/// being mis-ordered lexicographically.
pub fn parse_tag_version(tag: &str) -> Option<Version> {
    if let Ok(version) = Version::parse(tag.trim_start_matches('v')) {
        return Some(version);
    }
    SEMVER_IN_TEXT
        .find(tag)
        .and_then(|m| Version::parse(m.as_str()).ok())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BumpType {
    Major,
    Minor,
    Patch,
}

impl FromStr for BumpType {
    type Err = ApiForgeError;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "major" => Ok(BumpType::Major),
            "minor" => Ok(BumpType::Minor),
            "patch" => Ok(BumpType::Patch),
            _ => Err(ApiForgeError::InvalidVersion(format!(
                "Invalid bump type: {}. Must be one of: major, minor, patch",
                s
            ))),
        }
    }
}

impl std::fmt::Display for BumpType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            BumpType::Major => write!(f, "major"),
            BumpType::Minor => write!(f, "minor"),
            BumpType::Patch => write!(f, "patch"),
        }
    }
}

pub fn parse_version(version: &str) -> Result<Version> {
    let clean_version = version.trim_start_matches('v');
    Version::parse(clean_version).map_err(|e| {
        ApiForgeError::InvalidVersion(format!("Failed to parse version '{}': {}", version, e))
    })
}

pub fn bump_version(version: &str, bump_type: BumpType) -> Result<Version> {
    let mut ver = parse_version(version)?;

    match bump_type {
        BumpType::Major => {
            ver.major += 1;
            ver.minor = 0;
            ver.patch = 0;
        }
        BumpType::Minor => {
            ver.minor += 1;
            ver.patch = 0;
        }
        BumpType::Patch => {
            ver.patch += 1;
        }
    }

    Ok(ver)
}

pub fn format_version(version: &Version, format: &str) -> String {
    format.replace("{version}", &version.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_parse_version() {
        assert_eq!(parse_version("1.2.3").unwrap().to_string(), "1.2.3");
        assert_eq!(parse_version("v1.2.3").unwrap().to_string(), "1.2.3");
    }

    #[test]
    fn test_bump_patch() {
        let result = bump_version("1.2.3", BumpType::Patch).unwrap();
        assert_eq!(result.to_string(), "1.2.4");
    }

    #[test]
    fn test_bump_minor() {
        let result = bump_version("1.2.3", BumpType::Minor).unwrap();
        assert_eq!(result.to_string(), "1.3.0");
    }

    #[test]
    fn test_bump_major() {
        let result = bump_version("1.2.3", BumpType::Major).unwrap();
        assert_eq!(result.to_string(), "2.0.0");
    }

    #[test]
    fn test_format_version() {
        let version = Version::new(1, 2, 3);
        assert_eq!(format_version(&version, "v{version}"), "v1.2.3");
        assert_eq!(format_version(&version, "{version}"), "1.2.3");
    }

    #[test]
    fn test_parse_tag_version_common_forms() {
        assert_eq!(parse_tag_version("v1.2.3"), Some(Version::new(1, 2, 3)));
        assert_eq!(parse_tag_version("1.2.3"), Some(Version::new(1, 2, 3)));
    }

    #[test]
    fn test_parse_tag_version_custom_prefix() {
        assert_eq!(
            parse_tag_version("release-1.2.3"),
            Some(Version::new(1, 2, 3))
        );
        assert_eq!(parse_tag_version("app/2.0.1"), Some(Version::new(2, 0, 1)));
        assert_eq!(
            parse_tag_version("v1.2.3-rc.1"),
            Some(Version::parse("1.2.3-rc.1").unwrap())
        );
    }

    #[test]
    fn test_parse_tag_version_rejects_non_version() {
        assert_eq!(parse_tag_version("nightly"), None);
        assert_eq!(parse_tag_version("latest"), None);
    }
}
