//! Semver-ish version and version range validation for the manifest (plan 45
//! §3.1/§3.2/§7.6).
//!
//! [`Version`] accepts `MAJOR.MINOR.PATCH` with optional `-prerrelease` and
//! `+build` suffixes. [`VersionRange`] accepts a whitespace-separated list of
//! comparators: `>=1.0`, `<2`, `=1.2.3`, `^0.2`, `~1.2.3`; bare versions mean
//! equality. Comparator versions may be partial (`1`, `1.0`).

use std::cmp::Ordering;
use std::fmt;
use std::str::FromStr;

/// Error of version / range parsing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionError {
    input: String,
    reason: &'static str,
}

impl VersionError {
    /// The rejected input.
    pub fn input(&self) -> &str {
        &self.input
    }

    /// Short reason.
    pub fn reason(&self) -> &'static str {
        self.reason
    }
}

impl fmt::Display for VersionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "invalid version '{}': {}", self.input, self.reason)
    }
}

impl std::error::Error for VersionError {}

/// Semantic version `MAJOR.MINOR.PATCH[-pre][+build]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Version {
    /// Major number.
    pub major: u32,
    /// Minor number.
    pub minor: u32,
    /// Patch number.
    pub patch: u32,
    /// Optional pre-release identifiers (without the leading `-`).
    pub pre: Option<String>,
    /// Optional build metadata (without the leading `+`).
    pub build: Option<String>,
}

impl Version {
    /// Build a plain `major.minor.patch` version.
    pub fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
            pre: None,
            build: None,
        }
    }

    /// Validate and parse a full semver version.
    pub fn parse(s: &str) -> Result<Self, VersionError> {
        let err = |reason: &'static str| VersionError {
            input: s.to_string(),
            reason,
        };
        if s.is_empty() {
            return Err(err("version must not be empty"));
        }
        let (core_pre, build) = match s.split_once('+') {
            Some((before, build)) => {
                validate_identifiers(build).map_err(err)?;
                (before, Some(build.to_string()))
            }
            None => (s, None),
        };
        let (core, pre) = match core_pre.split_once('-') {
            Some((core, pre)) => {
                validate_identifiers(pre).map_err(err)?;
                (core, Some(pre.to_string()))
            }
            None => (core_pre, None),
        };
        let (major, minor, patch) = parse_core(core).map_err(err)?;
        Ok(Self {
            major,
            minor,
            patch,
            pre,
            build,
        })
    }

    /// True when the version carries a pre-release suffix.
    pub fn is_prerelease(&self) -> bool {
        self.pre.is_some()
    }

    /// Parse a full or partial (`1`, `1.2`) version for a range comparator;
    /// returns the version and the number of specified components.
    pub fn parse_partial(s: &str) -> Result<(Self, u8), VersionError> {
        let err = |reason: &'static str| VersionError {
            input: s.to_string(),
            reason,
        };
        if s.is_empty() {
            return Err(err("version must not be empty"));
        }
        let suffix_pos = s.find(|c| c == '-' || c == '+');
        let has_suffix = suffix_pos.is_some();
        let core = match suffix_pos {
            Some(pos) => &s[..pos],
            None => s,
        };
        let parts: Vec<&str> = core.split('.').collect();
        if parts.is_empty() || parts.len() > 3 {
            return Err(err("expected 1 to 3 numeric components"));
        }
        if has_suffix && parts.len() != 3 {
            return Err(err("pre-release/build suffix requires MAJOR.MINOR.PATCH"));
        }
        if has_suffix {
            let full = Self::parse(s).map_err(|e| VersionError {
                input: s.to_string(),
                reason: e.reason,
            })?;
            return Ok((full, 3));
        }
        let mut nums = [0u32; 3];
        for (i, part) in parts.iter().enumerate() {
            nums[i] = parse_number(part).map_err(err)?;
        }
        Ok((Self::new(nums[0], nums[1], nums[2]), parts.len() as u8))
    }
}

fn parse_number(part: &str) -> Result<u32, &'static str> {
    if part.is_empty() {
        return Err("empty numeric component");
    }
    if !part.bytes().all(|b| b.is_ascii_digit()) {
        return Err("numeric components must be digits only");
    }
    if part.len() > 1 && part.starts_with('0') {
        return Err("numeric components must not have leading zeros");
    }
    part.parse::<u32>().map_err(|_| "numeric component overflows u32")
}

fn parse_core(core: &str) -> Result<(u32, u32, u32), &'static str> {
    let parts: Vec<&str> = core.split('.').collect();
    if parts.len() != 3 {
        return Err("expected MAJOR.MINOR.PATCH");
    }
    Ok((
        parse_number(parts[0])?,
        parse_number(parts[1])?,
        parse_number(parts[2])?,
    ))
}

fn validate_identifiers(s: &str) -> Result<(), &'static str> {
    if s.is_empty() {
        return Err("empty pre-release/build suffix");
    }
    for part in s.split('.') {
        if part.is_empty() {
            return Err("empty identifier in pre-release/build suffix");
        }
        if !part
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            return Err("forbidden character in pre-release/build suffix");
        }
    }
    Ok(())
}

fn cmp_versions(a: &Version, b: &Version) -> Ordering {
    a.major
        .cmp(&b.major)
        .then(a.minor.cmp(&b.minor))
        .then(a.patch.cmp(&b.patch))
        .then(match (&a.pre, &b.pre) {
            (None, None) => Ordering::Equal,
            (None, Some(_)) => Ordering::Greater,
            (Some(_), None) => Ordering::Less,
            (Some(x), Some(y)) => x.cmp(y),
        })
}

impl Ord for Version {
    fn cmp(&self, other: &Self) -> Ordering {
        cmp_versions(self, other)
    }
}

impl PartialOrd for Version {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}.{}.{}", self.major, self.minor, self.patch)?;
        if let Some(pre) = &self.pre {
            write!(f, "-{pre}")?;
        }
        if let Some(build) = &self.build {
            write!(f, "+{build}")?;
        }
        Ok(())
    }
}

impl FromStr for Version {
    type Err = VersionError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

/// Comparator operator of a [`VersionRange`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ComparatorOp {
    /// `=1.2.3` or a bare version.
    Eq,
    /// `<1.2.3`.
    Lt,
    /// `<=1.2.3`.
    Le,
    /// `>1.2.3`.
    Gt,
    /// `>=1.2.3`.
    Ge,
    /// `^1.2.3` (compatible with, Cargo semantics).
    Caret,
    /// `~1.2.3` (approximately equivalent, Cargo semantics).
    Tilde,
}

impl ComparatorOp {
    /// Operator symbol.
    pub fn symbol(&self) -> &'static str {
        match self {
            ComparatorOp::Eq => "=",
            ComparatorOp::Lt => "<",
            ComparatorOp::Le => "<=",
            ComparatorOp::Gt => ">",
            ComparatorOp::Ge => ">=",
            ComparatorOp::Caret => "^",
            ComparatorOp::Tilde => "~",
        }
    }
}

/// One comparator of a range: operator, version and how many components of
/// the version were specified (`1` for `^1`, `3` for `>=1.2.3`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Comparator {
    /// Operator.
    pub op: ComparatorOp,
    /// Boundary version (partial components default to zero).
    pub version: Version,
    /// Number of specified numeric components (1..=3).
    pub precision: u8,
}

impl Comparator {
    /// True when `version` satisfies this comparator.
    pub fn matches(&self, version: &Version) -> bool {
        let v = &self.version;
        match self.op {
            ComparatorOp::Eq => cmp_versions(version, v) == Ordering::Equal,
            ComparatorOp::Lt => cmp_versions(version, v) == Ordering::Less,
            ComparatorOp::Le => cmp_versions(version, v) != Ordering::Greater,
            ComparatorOp::Gt => cmp_versions(version, v) == Ordering::Greater,
            ComparatorOp::Ge => cmp_versions(version, v) != Ordering::Less,
            ComparatorOp::Caret => {
                let upper = if v.major > 0 {
                    Version::new(v.major + 1, 0, 0)
                } else if v.minor > 0 || self.precision >= 2 {
                    if v.minor == 0 && self.precision >= 3 {
                        Version::new(0, 0, v.patch + 1)
                    } else {
                        Version::new(0, v.minor + 1, 0)
                    }
                } else {
                    Version::new(0, 1, 0)
                };
                cmp_versions(version, v) != Ordering::Less
                    && cmp_versions(version, &upper) == Ordering::Less
            }
            ComparatorOp::Tilde => {
                let upper = if self.precision <= 1 {
                    Version::new(v.major + 1, 0, 0)
                } else {
                    Version::new(v.major, v.minor + 1, 0)
                };
                cmp_versions(version, v) != Ordering::Less
                    && cmp_versions(version, &upper) == Ordering::Less
            }
        }
    }
}

impl fmt::Display for Comparator {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.op.symbol(), self.version)
    }
}

/// Semver range: all comparators must match (logical AND).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionRange {
    raw: String,
    comparators: Vec<Comparator>,
}

impl VersionRange {
    /// Parse a whitespace-separated list of comparators (`>=1.0 <2`, `^0.2`).
    pub fn parse(s: &str) -> Result<Self, VersionError> {
        let err = |reason: &'static str| VersionError {
            input: s.to_string(),
            reason,
        };
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(err("version range must not be empty"));
        }
        let mut comparators = Vec::new();
        for token in trimmed.split_whitespace() {
            comparators.push(parse_comparator(token).map_err(|reason| VersionError {
                input: token.to_string(),
                reason,
            })?);
        }
        Ok(Self {
            raw: trimmed.to_string(),
            comparators,
        })
    }

    /// Original normalized range text.
    pub fn raw(&self) -> &str {
        &self.raw
    }

    /// Parsed comparators.
    pub fn comparators(&self) -> &[Comparator] {
        &self.comparators
    }

    /// True when `version` satisfies every comparator of the range.
    pub fn matches(&self, version: &Version) -> bool {
        self.comparators.iter().all(|c| c.matches(version))
    }
}

impl fmt::Display for VersionRange {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

fn parse_comparator(token: &str) -> Result<Comparator, &'static str> {
    let (op, rest) = if let Some(rest) = token.strip_prefix(">=") {
        (ComparatorOp::Ge, rest)
    } else if let Some(rest) = token.strip_prefix("<=") {
        (ComparatorOp::Le, rest)
    } else if let Some(rest) = token.strip_prefix('^') {
        (ComparatorOp::Caret, rest)
    } else if let Some(rest) = token.strip_prefix('~') {
        (ComparatorOp::Tilde, rest)
    } else if let Some(rest) = token.strip_prefix('>') {
        (ComparatorOp::Gt, rest)
    } else if let Some(rest) = token.strip_prefix('<') {
        (ComparatorOp::Lt, rest)
    } else if let Some(rest) = token.strip_prefix('=') {
        (ComparatorOp::Eq, rest)
    } else {
        (ComparatorOp::Eq, token)
    };
    if rest.is_empty() {
        return Err("comparator is missing a version");
    }
    let (version, precision) =
        Version::parse_partial(rest).map_err(|_| "invalid version in comparator")?;
    Ok(Comparator {
        op,
        version,
        precision,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_version_parses() {
        let v = Version::parse("1.2.3").unwrap();
        assert_eq!((v.major, v.minor, v.patch), (1, 2, 3));
        assert!(!v.is_prerelease());
        assert_eq!(v.to_string(), "1.2.3");
        let pre = Version::parse("1.2.3-beta.1+build.7").unwrap();
        assert!(pre.is_prerelease());
        assert_eq!(pre.pre.as_deref(), Some("beta.1"));
        assert_eq!(pre.build.as_deref(), Some("build.7"));
        assert_eq!(pre.to_string(), "1.2.3-beta.1+build.7");
        assert_eq!("0.1.0".parse::<Version>().unwrap(), Version::new(0, 1, 0));
    }

    #[test]
    fn version_rejects_malformed() {
        for bad in [
            "",
            "1",
            "1.2",
            "1.2.3.4",
            "1.2.x",
            "01.2.3",
            "1.02.3",
            "1.2.03",
            "1.-2.3",
            "1.2.3-",
            "1.2.3+",
            "1.2.3-alpha..1",
            "1.2.3-+b",
            "1.2.3 bad",
            "-1.2.3",
        ] {
            assert!(Version::parse(bad).is_err(), "expected error for {bad:?}");
        }
        let err = Version::parse("1.2").unwrap_err();
        assert_eq!(err.input(), "1.2");
        assert!(err.reason().contains("MAJOR.MINOR.PATCH"));
        assert!(err.to_string().contains("1.2"));
    }

    #[test]
    fn version_ordering_ignores_build() {
        let a = Version::parse("1.2.3+abc").unwrap();
        let b = Version::parse("1.2.3+xyz").unwrap();
        assert_eq!(a.cmp(&b), Ordering::Equal);
        assert!(Version::new(1, 2, 4) > Version::new(1, 2, 3));
        assert!(Version::new(2, 0, 0) > Version::new(1, 9, 9));
        let release = Version::parse("1.0.0").unwrap();
        let pre = Version::parse("1.0.0-alpha").unwrap();
        assert!(release > pre);
        assert!(pre < release);
    }

    #[test]
    fn partial_versions_parse() {
        assert_eq!(Version::parse_partial("2").unwrap(), (Version::new(2, 0, 0), 1));
        assert_eq!(Version::parse_partial("1.0").unwrap(), (Version::new(1, 0, 0), 2));
        assert_eq!(Version::parse_partial("1.2.3").unwrap(), (Version::new(1, 2, 3), 3));
        assert_eq!(
            Version::parse_partial("1.2.3-rc.1").unwrap(),
            (
                Version {
                    major: 1,
                    minor: 2,
                    patch: 3,
                    pre: Some("rc.1".into()),
                    build: None
                },
                3
            )
        );
        assert!(Version::parse_partial("1.2-rc").is_err());
        assert!(Version::parse_partial("").is_err());
        assert!(Version::parse_partial("1.2.3.4").is_err());
    }

    #[test]
    fn range_parses_comparators() {
        let r = VersionRange::parse(">=1.0 <2").unwrap();
        assert_eq!(r.raw(), ">=1.0 <2");
        assert_eq!(r.comparators().len(), 2);
        assert_eq!(r.comparators()[0].op, ComparatorOp::Ge);
        assert_eq!(r.comparators()[0].version, Version::new(1, 0, 0));
        assert_eq!(r.comparators()[0].precision, 2);
        assert_eq!(r.comparators()[1].op, ComparatorOp::Lt);
        assert_eq!(r.comparators()[1].version, Version::new(2, 0, 0));
        assert_eq!(r.to_string(), ">=1.0 <2");
        let ops = VersionRange::parse("=1.2.3 >1.0 <=2.0 ~1.1.2 ^0.2.1").unwrap();
        let parsed: Vec<ComparatorOp> = ops.comparators().iter().map(|c| c.op).collect();
        assert_eq!(
            parsed,
            vec![
                ComparatorOp::Eq,
                ComparatorOp::Gt,
                ComparatorOp::Le,
                ComparatorOp::Tilde,
                ComparatorOp::Caret
            ]
        );
        assert_eq!(ComparatorOp::Ge.symbol(), ">=");
        assert_eq!(ComparatorOp::Eq.symbol(), "=");
    }

    #[test]
    fn range_rejects_malformed() {
        for bad in ["", "  ", ">=", "^", "1..2", ">=1.2.3 <", "hello", "1.2.3.4"] {
            assert!(VersionRange::parse(bad).is_err(), "expected error for {bad:?}");
        }
        let err = VersionRange::parse(">=").unwrap_err();
        assert!(err.reason().contains("missing a version")
            || err.reason().contains("comparator"));
    }

    #[test]
    fn plain_range_matches_only_exact_version() {
        let r = VersionRange::parse("1.2.3").unwrap();
        assert!(r.matches(&Version::new(1, 2, 3)));
        assert!(!r.matches(&Version::new(1, 2, 4)));
    }

    #[test]
    fn comparison_range_matches() {
        let r = VersionRange::parse(">=1.0 <2").unwrap();
        assert!(r.matches(&Version::new(1, 0, 0)));
        assert!(r.matches(&Version::new(1, 9, 9)));
        assert!(!r.matches(&Version::new(2, 0, 0)));
        assert!(!r.matches(&Version::new(0, 9, 0)));
        let gt = VersionRange::parse(">1.2.3").unwrap();
        assert!(!gt.matches(&Version::new(1, 2, 3)));
        assert!(gt.matches(&Version::new(1, 2, 4)));
        let le = VersionRange::parse("<=2").unwrap();
        assert!(le.matches(&Version::new(2, 0, 0)));
        assert!(!le.matches(&Version::new(2, 0, 1)));
    }

    #[test]
    fn caret_range_matches_cargo_semantics() {
        let r = VersionRange::parse("^1.2.3").unwrap();
        assert!(r.matches(&Version::new(1, 2, 3)));
        assert!(r.matches(&Version::new(1, 9, 0)));
        assert!(!r.matches(&Version::new(2, 0, 0)));
        assert!(!r.matches(&Version::new(1, 2, 2)));

        let zero_minor = VersionRange::parse("^0.2.3").unwrap();
        assert!(zero_minor.matches(&Version::new(0, 2, 3)));
        assert!(zero_minor.matches(&Version::new(0, 2, 9)));
        assert!(!zero_minor.matches(&Version::new(0, 3, 0)));

        let zero_patch = VersionRange::parse("^0.0.3").unwrap();
        assert!(zero_patch.matches(&Version::new(0, 0, 3)));
        assert!(!zero_patch.matches(&Version::new(0, 0, 4)));

        let partial = VersionRange::parse("^0.2").unwrap();
        assert!(partial.matches(&Version::new(0, 2, 0)));
        assert!(partial.matches(&Version::new(0, 2, 7)));
        assert!(!partial.matches(&Version::new(0, 3, 0)));

        let major_only = VersionRange::parse("^1").unwrap();
        assert!(major_only.matches(&Version::new(1, 5, 0)));
        assert!(!major_only.matches(&Version::new(2, 0, 0)));
    }

    #[test]
    fn tilde_range_matches_cargo_semantics() {
        let r = VersionRange::parse("~1.2.3").unwrap();
        assert!(r.matches(&Version::new(1, 2, 3)));
        assert!(r.matches(&Version::new(1, 2, 9)));
        assert!(!r.matches(&Version::new(1, 3, 0)));
        let partial = VersionRange::parse("~1.2").unwrap();
        assert!(partial.matches(&Version::new(1, 2, 0)));
        assert!(!partial.matches(&Version::new(1, 3, 0)));
        let major = VersionRange::parse("~1").unwrap();
        assert!(major.matches(&Version::new(1, 9, 0)));
        assert!(!major.matches(&Version::new(2, 0, 0)));
    }
}
