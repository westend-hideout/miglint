//! Versions of MySQL and ActiveRecord, whose behavior some judgments depend on.
//!
//! Set in the config file (`mysql_version:`, `activerecord_version:`). schema.rb also tells the
//! ActiveRecord version that dumped it (`ActiveRecord::Schema[7.1]`). Without either, the newest
//! behavior in the supported range is assumed.

use std::fmt;

use anyhow::{Result, bail};

/// A version like `8.0.30`. A part left out (`8.0`, `9`) means the newest release of that series.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

impl Version {
    /// Newer than any release: the behavior of the newest version.
    pub const NEWEST: Self = Self::new(u32::MAX, u32::MAX, u32::MAX);

    pub const fn new(major: u32, minor: u32, patch: u32) -> Self {
        Self {
            major,
            minor,
            patch,
        }
    }

    pub fn parse(text: &str) -> Result<Self> {
        let parts: Vec<&str> = text.trim().split('.').collect();
        if parts.is_empty() || parts.len() > 3 {
            bail!("invalid version {text:?}; write it like \"8.0.30\"");
        }
        let mut numbers = [u32::MAX; 3];
        for (number, part) in numbers.iter_mut().zip(&parts) {
            if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
                bail!("invalid version {text:?}; write it like \"8.0.30\"");
            }
            *number = part
                .parse()
                .map_err(|_| anyhow::anyhow!("invalid version {text:?}"))?;
        }
        Ok(Self::new(numbers[0], numbers[1], numbers[2]))
    }

    /// Whether this is `major.minor.patch` or later.
    pub fn at_least(self, major: u32, minor: u32, patch: u32) -> bool {
        self >= Self::new(major, minor, patch)
    }
}

impl Default for Version {
    fn default() -> Self {
        Self::NEWEST
    }
}

impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if *self == Self::NEWEST {
            return write!(f, "newest");
        }
        let parts = [self.major, self.minor, self.patch];
        let shown: Vec<String> = parts
            .iter()
            .take_while(|part| **part != u32::MAX)
            .map(u32::to_string)
            .collect();
        write!(f, "{}", shown.join("."))
    }
}

/// The versions a project runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Versions {
    pub mysql: Version,
    /// From the config file. A schema.rb's own `ActiveRecord::Schema[x.y]` takes precedence for that file.
    pub activerecord: Version,
}

impl Default for Versions {
    fn default() -> Self {
        Self {
            mysql: Version::NEWEST,
            activerecord: Version::NEWEST,
        }
    }
}

/// The oldest supported versions.
pub const MIN_MYSQL: Version = Version::new(8, 0, 0);
pub const MIN_ACTIVERECORD: Version = Version::new(7, 0, 0);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_compares_versions() {
        let v = |text| Version::parse(text).unwrap();
        assert_eq!(v("8.0.30"), Version::new(8, 0, 30));
        assert!(v("8.0.30").at_least(8, 0, 29));
        assert!(!v("8.0.28").at_least(8, 0, 29));
        // A part left out is the newest of that series
        assert!(v("8.0").at_least(8, 0, 29));
        assert!(!v("8.0").at_least(8, 4, 0));
        assert!(v("9").at_least(9, 1, 0));
        assert_eq!(v("8.0").to_string(), "8.0");
        for invalid in ["", "8.", "8.0.x", "v8", "8.0.30.1", "8.0.30-log"] {
            assert!(Version::parse(invalid).is_err(), "{invalid}");
        }
    }
}
