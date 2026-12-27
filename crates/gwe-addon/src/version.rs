//! Semver-ish version and version range validation for the manifest (plan 45
//! §3.1/§3.2/§7.6).
//!
//! [`Version`] accepts `MAJOR.MINOR.PATCH` with optional `-prerelease` and
//! `+build` suffixes. [`VersionRange`] accepts a whitespace-separated list of
//! comparators: `>=1.0`, `<2`, `=1.2.3`, `^0.2`, `~1.2.3`; bare versions mean
//! equality. Comparator versions may be partial (`1`, `1.0`).
//!
//! Ordering follows SemVer 2.0 §11: pre-release identifiers are compared
//! identifier by identifier (numeric identifiers numerically and below
//! alphanumeric ones), and build metadata never affects precedence
//! ([`Version::precedence_cmp`]). [`Ord`] breaks precedence ties by the exact
//! pre-release and build strings so it stays consistent with the derived
//! [`PartialEq`] (safe `BTreeMap`/`BTreeSet` keys, plan 82 §3 A5). Caret and
//! tilde bounds are computed in `u64` (checked arithmetic, no wrapping), so
//! boundary versions near `u32::MAX` never overflow or panic.
//!
//! Caret ranges follow Cargo semantics, including zero components:
//! `^1.2.3 < 2.0.0`, `^0.2.3 < 0.3.0`, `^0.0.3 < 0.0.4`, `^0.0 < 0.1.0`,
//! `^0 < 1.0.0`.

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
    // Total order consistent with the derived `PartialEq`: build metadata
    // breaks precedence ties so `BTreeMap`/`BTreeSet` keys behave.
    a.precedence_cmp(b)
        .then_with(|| a.pre.cmp(&b.pre))
        .then_with(|| a.build.cmp(&b.build))
}

fn is_numeric_identifier(part: &str) -> bool {
    !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit())
}

/// Compare two numeric pre-release identifiers without integer overflow:
/// leading zeros are stripped and the shorter digit string is smaller.
fn cmp_numeric_identifiers(a: &str, b: &str) -> Ordering {
    let a = a.trim_start_matches('0');
    let b = b.trim_start_matches('0');
    a.len().cmp(&b.len()).then_with(|| a.cmp(b))
}

/// SemVer 2.0 §11 identifier precedence: numeric identifiers compare
/// numerically and have lower precedence than alphanumeric ones; purely
/// alphanumeric identifiers compare in ASCII lexical order.
fn cmp_prerelease_identifier(a: &str, b: &str) -> Ordering {
    match (is_numeric_identifier(a), is_numeric_identifier(b)) {
        (true, true) => cmp_numeric_identifiers(a, b),
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (false, false) => a.cmp(b),
    }
}

/// SemVer 2.0 §11 pre-release precedence: dot-separated identifier lists are
/// compared identifier by identifier; a shorter list is lower when all shared
/// identifiers are equal.
fn cmp_prerelease(a: &str, b: &str) -> Ordering {
    let mut left = a.split('.');
    let mut right = b.split('.');
    loop {
        match (left.next(), right.next()) {
            (None, None) => return Ordering::Equal,
            (None, Some(_)) => return Ordering::Less,
            (Some(_), None) => return Ordering::Greater,
            (Some(x), Some(y)) => {
                let ord = cmp_prerelease_identifier(x, y);
                if ord != Ordering::Equal {
                    return ord;
                }
            }
        }
    }
}

impl Version {
    /// SemVer 2.0 precedence comparison: ignores build metadata and compares
    /// pre-release identifiers by the numeric/lexical rules of the spec
    /// (`1.0.0-beta.10 > 1.0.0-beta.2`, `1.0.0-alpha < 1.0.0-alpha.1`).
    pub fn precedence_cmp(&self, other: &Self) -> Ordering {
        self.major
            .cmp(&other.major)
            .then(self.minor.cmp(&other.minor))
            .then(self.patch.cmp(&other.patch))
            .then(match (&self.pre, &other.pre) {
                (None, None) => Ordering::Equal,
                (None, Some(_)) => Ordering::Greater,
                (Some(_), None) => Ordering::Less,
                (Some(x), Some(y)) => cmp_prerelease(x, y),
            })
    }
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
    /// True when `version` satisfies this comparator (build metadata is
    /// ignored, SemVer 2.0 precedence applies).
    pub fn matches(&self, version: &Version) -> bool {
        let v = &self.version;
        match self.op {
            ComparatorOp::Eq => version.precedence_cmp(v) == Ordering::Equal,
            ComparatorOp::Lt => version.precedence_cmp(v) == Ordering::Less,
            ComparatorOp::Le => version.precedence_cmp(v) != Ordering::Greater,
            ComparatorOp::Gt => version.precedence_cmp(v) == Ordering::Greater,
            ComparatorOp::Ge => version.precedence_cmp(v) != Ordering::Less,
            ComparatorOp::Caret => {
                let upper = caret_upper_bound(v, self.precision);
                version.precedence_cmp(v) != Ordering::Less && below_upper(version, upper)
            }
            ComparatorOp::Tilde => {
                let upper = tilde_upper_bound(v, self.precision);
                version.precedence_cmp(v) != Ordering::Less && below_upper(version, upper)
            }
        }
    }
}

/// Exclusive upper bound of a comparator as `(major, minor, patch)` in `u64`
/// so bumping `u32::MAX` components never overflows (checked arithmetic).
type UpperBound = (u64, u64, u64);

/// True when `version` is strictly below an exclusive upper bound without
/// pre-release (a pre-release of the bound itself is below it).
fn below_upper(version: &Version, upper: UpperBound) -> bool {
    let core = (
        u64::from(version.major),
        u64::from(version.minor),
        u64::from(version.patch),
    );
    match core.cmp(&upper) {
        Ordering::Less => true,
        Ordering::Greater => false,
        Ordering::Equal => version.pre.is_some(),
    }
}

/// Exclusive upper bound of a caret requirement (Cargo semantics):
/// `^1.2.3 < 2.0.0`, `^0.2.3 < 0.3.0`, `^0.0.3 < 0.0.4`, `^0.0 < 0.1.0`,
/// `^0 < 1.0.0`.
fn caret_upper_bound(v: &Version, precision: u8) -> UpperBound {
    if v.major > 0 || precision <= 1 {
        (u64::from(v.major) + 1, 0, 0)
    } else if v.minor > 0 || precision == 2 {
        (0, u64::from(v.minor) + 1, 0)
    } else {
        (0, 0, u64::from(v.patch) + 1)
    }
}

/// Exclusive upper bound of a tilde requirement (Cargo semantics):
/// `~1.2.3 < 1.3.0`, `~1.2 < 1.3.0`, `~1 < 2.0.0`.
fn tilde_upper_bound(v: &Version, precision: u8) -> UpperBound {
    if precision <= 1 {
        (u64::from(v.major) + 1, 0, 0)
    } else {
        (u64::from(v.major), u64::from(v.minor) + 1, 0)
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
    fn version_ordering_breaks_build_ties_and_ignores_build_in_precedence() {
        let a = Version::parse("1.2.3+abc").unwrap();
        let b = Version::parse("1.2.3+xyz").unwrap();
        // Precedence ignores build metadata, the total order does not.
        assert_eq!(a.precedence_cmp(&b), Ordering::Equal);
        assert_ne!(a, b);
        assert_eq!(a.cmp(&b), Ordering::Less);
        assert_eq!(b.cmp(&a), Ordering::Greater);
        assert!(Version::new(1, 2, 4) > Version::new(1, 2, 3));
        assert!(Version::new(2, 0, 0) > Version::new(1, 9, 9));
        let release = Version::parse("1.0.0").unwrap();
        let pre = Version::parse("1.0.0-alpha").unwrap();
        assert!(release > pre);
        assert!(pre < release);
    }

    #[test]
    fn prerelease_identifiers_follow_semver_ordering() {
        let ordered = [
            "1.0.0-alpha",
            "1.0.0-alpha.1",
            "1.0.0-alpha.beta",
            "1.0.0-beta",
            "1.0.0-beta.2",
            "1.0.0-beta.10",
            "1.0.0-beta.11",
            "1.0.0-rc.1",
            "1.0.0",
        ];
        let parsed: Vec<Version> = ordered.iter().map(|s| Version::parse(s).unwrap()).collect();
        for pair in parsed.windows(2) {
            let (low, high) = (&pair[0], &pair[1]);
            assert!(
                low.precedence_cmp(high) == Ordering::Less,
                "{low} must sort before {high}"
            );
            assert!(high.precedence_cmp(low) == Ordering::Greater);
            assert!(low < high, "{low} must sort before {high} in Ord");
        }
        // Numeric identifiers compare numerically and sort before alphanumeric.
        let big = Version::parse("1.0.0-99999999999999999999999999999999999999").unwrap();
        let bigger = Version::parse("1.0.0-100000000000000000000000000000000000000").unwrap();
        assert!(big < bigger);
        let numeric = Version::parse("1.0.0-1").unwrap();
        let alpha = Version::parse("1.0.0-alpha").unwrap();
        assert!(numeric < alpha);
        // Bullet point from plan 82 §3 A5: beta.10 > beta.2.
        let beta10 = Version::parse("1.0.0-beta.10").unwrap();
        let beta2 = Version::parse("1.0.0-beta.2").unwrap();
        assert!(beta10 > beta2);
        // Build metadata and pre-release identifiers of other cores.
        let a = Version::parse("1.0.0-beta.10+build.1").unwrap();
        let b = Version::parse("1.0.0-beta.2+build.2").unwrap();
        assert!(a.precedence_cmp(&b) == Ordering::Greater);
    }

    #[test]
    fn eq_and_ord_agree_for_collections_and_sorting() {
        use std::collections::{BTreeMap, BTreeSet};
        let samples = [
            "1.0.0",
            "1.0.0+a",
            "1.0.0+b",
            "1.0.0-beta.2",
            "1.0.0-beta.10",
            "1.0.0-01",
            "1.0.0-1",
            "1.0.1",
            "0.9.9",
            "2.0.0-rc.1+meta",
        ];
        let versions: Vec<Version> = samples
            .iter()
            .map(|s| Version::parse(s).unwrap())
            .collect();
        for a in &versions {
            for b in &versions {
                let eq = a == b;
                let ord = a.cmp(b);
                assert_eq!(
                    eq,
                    ord == Ordering::Equal,
                    "Eq/Ord mismatch for {a} and {b}"
                );
                assert_eq!(ord, b.cmp(a).reverse(), "antisymmetry for {a}/{b}");
            }
        }
        let mut set = BTreeSet::new();
        for v in &versions {
            set.insert(v.clone());
        }
        assert_eq!(set.len(), versions.len());
        let mut map = BTreeMap::new();
        for (i, v) in versions.iter().enumerate() {
            map.insert(v.clone(), i);
        }
        assert_eq!(map.len(), versions.len());
        for (i, v) in versions.iter().enumerate() {
            assert_eq!(map.get(v), Some(&i));
        }
        let mut sorted = versions.clone();
        sorted.sort();
        for pair in sorted.windows(2) {
            assert!(pair[0] < pair[1], "{} < {}", pair[0], pair[1]);
        }
        // Sorting is deterministic regardless of insertion order.
        let mut reversed = versions.clone();
        reversed.reverse();
        reversed.sort();
        assert_eq!(sorted, reversed);
    }

    #[test]
    fn caret_zero_ranges_follow_cargo_semantics() {
        let only_zero = VersionRange::parse("^0").unwrap();
        assert!(only_zero.matches(&Version::new(0, 0, 0)));
        assert!(only_zero.matches(&Version::new(0, 8, 0)));
        assert!(!only_zero.matches(&Version::new(1, 0, 0)));

        let zero_minor = VersionRange::parse("^0.0").unwrap();
        assert!(zero_minor.matches(&Version::new(0, 0, 0)));
        assert!(zero_minor.matches(&Version::new(0, 0, 9)));
        assert!(!zero_minor.matches(&Version::new(0, 1, 0)));

        let zero_patch = VersionRange::parse("^0.0.0").unwrap();
        assert!(zero_patch.matches(&Version::new(0, 0, 0)));
        assert!(!zero_patch.matches(&Version::new(0, 0, 1)));

        let zero_patch_three = VersionRange::parse("^0.0.3").unwrap();
        assert!(zero_patch_three.matches(&Version::new(0, 0, 3)));
        assert!(!zero_patch_three.matches(&Version::new(0, 0, 4)));
        assert!(!zero_patch_three.matches(&Version::new(0, 0, 2)));
    }

    #[test]
    fn bounds_near_u32_max_do_not_overflow() {
        let max = u32::MAX;
        // Plan 82 §3 A5 reproduction: `^4294967295.0.0` on its own lower bound.
        let caret = VersionRange::parse("^4294967295.0.0").unwrap();
        assert!(caret.matches(&Version::new(max, 0, 0)));
        assert!(caret.matches(&Version::new(max, 5, 5)));
        assert!(!caret.matches(&Version::new(max - 1, 0, 0)));
        assert!(!caret.matches(&Version::parse("4294967295.0.0-rc.1").unwrap()));

        let caret_partial = VersionRange::parse("^4294967295").unwrap();
        assert!(caret_partial.matches(&Version::new(max, 9, 9)));
        assert!(!caret_partial.matches(&Version::new(max - 1, 9, 9)));

        let zero_major = VersionRange::parse("^0.4294967295.0").unwrap();
        assert!(zero_major.matches(&Version::new(0, max, 0)));
        assert!(zero_major.matches(&Version::new(0, max, 7)));
        assert!(!zero_major.matches(&Version::new(0, max - 1, 0)));
        assert!(!zero_major.matches(&Version::new(1, 0, 0)));

        let zero_minor = VersionRange::parse("^0.0.4294967295").unwrap();
        assert!(zero_minor.matches(&Version::new(0, 0, max)));
        assert!(!zero_minor.matches(&Version::new(0, 0, max - 1)));

        let tilde_major = VersionRange::parse("~4294967295").unwrap();
        assert!(tilde_major.matches(&Version::new(max, 5, 0)));
        assert!(!tilde_major.matches(&Version::new(max - 1, 5, 0)));

        let tilde_minor = VersionRange::parse("~4294967295.4294967295").unwrap();
        assert!(tilde_minor.matches(&Version::new(max, max, 0)));
        assert!(tilde_minor.matches(&Version::new(max, max, 9)));
        assert!(!tilde_minor.matches(&Version::new(max, max - 1, 0)));
    }

    #[test]
    fn range_matching_is_table_driven() {
        let cases: &[(&str, &str, bool)] = &[
            (">=1.0 <2", "1.0.0", true),
            (">=1.0 <2", "1.99.0", true),
            (">=1.0 <2", "2.0.0", false),
            (">=1", "1.0.0", true),
            (">=1", "1.0.0-alpha", false),
            (">1", "1.0.0", false),
            (">1", "1.0.1", true),
            ("<=1.2", "1.2.0", true),
            ("<=1.2", "1.2.99", false),
            ("<=1.2", "1.3.0", false),
            ("=1.2.3", "1.2.3", true),
            ("=1.2.3", "1.2.3+build.5", true),
            ("=1.2.3", "1.2.4", false),
            ("=1.2", "1.2.0", true),
            ("=1.2", "1.2.9", false),
            ("^1.2.3", "1.2.3", true),
            ("^1.2.3", "1.9.9", true),
            ("^1.2.3", "2.0.0", false),
            ("^1.2.3", "1.2.2", false),
            ("^0.2.3", "0.2.9", true),
            ("^0.2.3", "0.3.0", false),
            ("^0.0.3", "0.0.4", false),
            ("^0.2", "0.2.7", true),
            ("^0.2", "0.3.0", false),
            ("^1", "1.5.0", true),
            ("^1", "2.0.0", false),
            ("~1.2.3", "1.2.9", true),
            ("~1.2.3", "1.3.0", false),
            ("~1.2", "1.2.0", true),
            ("~1", "1.9.0", true),
            ("~1", "2.0.0", false),
            (">=1.0 <2", "1.5.0-beta.2", true),
            ("^1.0.0-beta.2", "1.0.0-beta.10", true),
            ("^1.0.0-beta.2", "1.0.0-beta.1", false),
        ];
        for (range, version, expected) in cases {
            let r = VersionRange::parse(range).unwrap();
            let v = Version::parse(version).unwrap();
            assert_eq!(r.matches(&v), *expected, "{range} vs {version}");
        }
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
