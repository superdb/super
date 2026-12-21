//! The IANA name of the system's time zone, from the target of the
//! `/etc/localtime` link (e.g. `/usr/share/zoneinfo/Europe/Paris` or, on
//! macOS, `/var/db/timezone/zoneinfo/Europe/Paris`): the API of the
//! iana-time-zone crate that chrono uses, without its platform calls.

use std::fmt;

/// Why the time zone couldn't be found (the real crate's type).
#[derive(Debug)]
pub enum GetTimezoneError {
    /// The link's target holds no zone name.
    FailedParsingString,
    /// The link couldn't be read.
    IoError(std::io::Error),
    /// Not used here.
    OsError,
}

impl fmt::Display for GetTimezoneError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            GetTimezoneError::FailedParsingString => {
                f.write_str("GetTimezoneError::FailedParsingString")
            }
            GetTimezoneError::IoError(e) => e.fmt(f),
            GetTimezoneError::OsError => f.write_str("OsError"),
        }
    }
}

impl std::error::Error for GetTimezoneError {}

/// The system's time zone name, e.g. `America/New_York`.
pub fn get_timezone() -> Result<String, GetTimezoneError> {
    let target = std::fs::read_link("/etc/localtime").map_err(GetTimezoneError::IoError)?;
    zone_name(&target.to_string_lossy()).ok_or(GetTimezoneError::FailedParsingString)
}

/// The zone name after `zoneinfo/` in a link's target.
fn zone_name(target: &str) -> Option<String> {
    let (_, name) = target.rsplit_once("zoneinfo/")?;
    let name = name.trim_start_matches('/');
    (!name.is_empty()).then(|| name.to_string())
}

#[cfg(test)]
mod tests {
    use super::zone_name;

    #[test]
    fn names() {
        assert_eq!(
            zone_name("/usr/share/zoneinfo/Europe/Paris").as_deref(),
            Some("Europe/Paris")
        );
        assert_eq!(
            zone_name("../usr/share/zoneinfo/UTC").as_deref(),
            Some("UTC")
        );
        assert_eq!(
            zone_name("/var/db/timezone/zoneinfo/America/New_York").as_deref(),
            Some("America/New_York")
        );
        assert_eq!(zone_name("/usr/share/zoneinfo/"), None);
        assert_eq!(zone_name("/etc/whatever"), None);
    }
}
