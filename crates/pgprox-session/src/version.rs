//! Which Postgres a connection reached, and what that release can do.
//!
//! Read from the `server_version` the server reports during startup, which
//! every connection already harvests (see [`crate::connect`]), so knowing it
//! costs nothing on the wire. `M98.0`.
//!
//! Two uses. The node refuses a server older than the configured
//! `min_server_version`, at connect, with the reason in the log, rather than
//! serving it until some statement depends on a release it does not have. And
//! code that can use something a newer release offers asks [`Features`] of the
//! connection it holds, rather than assuming the newest release or the oldest.
//!
//! Per connection, not per node or per tenant: one tenant's primary can be
//! upgraded before its replicas, and a fleet in the middle of a rolling
//! upgrade serves both releases at once.

/// The oldest Postgres major this proxy supports.
///
/// The oldest one `scripts/regress/versions` runs the server's own suite
/// against. A `min_server_version` below it is refused when the configuration
/// is read: a floor under what is tested is a promise nothing checks.
pub const OLDEST_SUPPORTED: u32 = pgprox_core::config::OLDEST_SUPPORTED_SERVER;

/// A server's release, as far as this proxy cares.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
pub struct ServerVersion {
    /// `17` in `17.4`.
    pub major: u32,
    /// `4` in `17.4`; `0` for a beta or a release candidate, which carry no
    /// minor number.
    pub minor: u32,
}

impl ServerVersion {
    /// Reads a `server_version` value.
    ///
    /// Postgres reports `17.4`, and a packager can append to it:
    /// `16.6 (Debian 16.6-1.pgdg120+1)`. A development build reports
    /// `18beta1` or `18rc1`. Anything that does not start with a major number
    /// is [`None`], and the caller decides what an unknown server means.
    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        let digits = |s: &str| -> Option<(u32, usize)> {
            let len = s.bytes().take_while(u8::is_ascii_digit).count();
            if len == 0 {
                return None;
            }
            s[..len].parse().ok().map(|n| (n, len))
        };
        let text = text.trim();
        let (major, used) = digits(text)?;
        let minor = text[used..]
            .strip_prefix('.')
            .and_then(digits)
            .map_or(0, |(n, _)| n);
        Some(Self { major, minor })
    }

    /// The server's version among the parameters it reported at startup.
    #[must_use]
    pub fn from_parameters(parameters: &[(String, String)]) -> Option<Self> {
        parameters
            .iter()
            .find(|(name, _)| name == "server_version")
            .and_then(|(_, value)| Self::parse(value))
    }

    /// What this release offers that an older one does not.
    #[must_use]
    pub fn features(self) -> Features {
        Features {
            reports_search_path: self.major >= 18,
            protocol_3_2: self.major >= 18,
            login_event_triggers: self.major >= 17,
        }
    }
}

impl std::fmt::Display for ServerVersion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}.{}", self.major, self.minor)
    }
}

/// What a server release can do, for the things this proxy could use.
///
/// Only what some code here acts on, or is about to. A list of every feature
/// Postgres has added would be a list nobody keeps true.
#[allow(clippy::struct_excessive_bools)]
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Features {
    /// `search_path` is a reported parameter (18 and later): the server sends
    /// a `ParameterStatus` when it changes, including when a rollback undoes
    /// it, so its value never has to be read back.
    pub reports_search_path: bool,
    /// Protocol 3.2 (18 and later), which carries cancel keys of up to 256
    /// bytes instead of four.
    pub protocol_3_2: bool,
    /// Event triggers on `login` (17 and later), which fire when this proxy
    /// opens a connection rather than when a client connects.
    pub login_event_triggers: bool,
}

impl Features {
    /// Whether the server reports this replayable parameter whenever it
    /// changes, so its value after a rollback is already known.
    ///
    /// `search_path` only, from 18. The parameters every release reports
    /// (`DateStyle`, `TimeZone` and the rest) are left out on purpose:
    /// `DateStyle` is two values in one, and a `SET` that changes neither
    /// half is not reported, so the session's record of it can be the text of
    /// the `SET` rather than the server's value. `search_path` has no halves:
    /// a `SET` names the whole of it. `M98.1`.
    #[must_use]
    pub fn reports(self, name: &str) -> bool {
        self.reports_search_path && name == "search_path"
    }
}

/// Whether a server may be served, given the configured floor.
///
/// A server that did not report a version it is possible to read is let
/// through: refusing it would turn a fork or a proxy in front of Postgres that
/// spells its version differently into an outage, and the floor exists to stop
/// a server known to be too old, not to demand proof.
///
/// # Errors
///
/// The operator-facing reason, naming both the server's release and the floor.
pub fn admit(version: Option<ServerVersion>, floor: u32) -> Result<(), String> {
    match version {
        Some(version) if version.major < floor => Err(format!(
            "the server is Postgres {version}, below min_server_version {floor}"
        )),
        _ => Ok(()),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn a_release_is_read_with_its_minor() {
        assert_eq!(
            ServerVersion::parse("17.4"),
            Some(ServerVersion {
                major: 17,
                minor: 4
            })
        );
    }

    #[test]
    fn what_a_packager_appends_is_ignored() {
        assert_eq!(
            ServerVersion::parse("16.6 (Debian 16.6-1.pgdg120+1)"),
            Some(ServerVersion {
                major: 16,
                minor: 6
            })
        );
    }

    #[test]
    fn a_beta_has_a_major_and_no_minor() {
        assert_eq!(
            ServerVersion::parse("18beta1"),
            Some(ServerVersion {
                major: 18,
                minor: 0
            })
        );
        assert_eq!(
            ServerVersion::parse("18"),
            Some(ServerVersion {
                major: 18,
                minor: 0
            })
        );
    }

    #[test]
    fn a_version_that_starts_with_no_number_is_unknown() {
        assert_eq!(ServerVersion::parse(""), None);
        assert_eq!(ServerVersion::parse("PostgreSQL 17"), None);
        assert_eq!(ServerVersion::parse("99999999999.1"), None);
    }

    #[test]
    fn the_version_is_found_among_the_startup_parameters() {
        let parameters = vec![
            ("client_encoding".to_owned(), "UTF8".to_owned()),
            ("server_version".to_owned(), "14.25".to_owned()),
        ];
        assert_eq!(
            ServerVersion::from_parameters(&parameters),
            Some(ServerVersion {
                major: 14,
                minor: 25
            })
        );
        assert_eq!(ServerVersion::from_parameters(&[]), None);
    }

    #[test]
    fn features_arrive_with_the_release_that_added_them() {
        let at = |major| ServerVersion { major, minor: 0 }.features();
        assert!(!at(17).reports_search_path && at(18).reports_search_path);
        assert!(!at(17).protocol_3_2 && at(18).protocol_3_2);
        assert!(!at(16).login_event_triggers && at(17).login_event_triggers);
    }

    #[test]
    fn only_search_path_on_18_counts_as_reported() {
        let at = |major| ServerVersion { major, minor: 0 }.features();
        assert!(at(18).reports("search_path"));
        assert!(!at(17).reports("search_path"));
        assert!(!at(18).reports("datestyle"));
    }

    #[test]
    fn a_server_below_the_floor_is_refused_and_says_why() {
        let old = ServerVersion::parse("14.25");
        let reason = admit(old, 15).unwrap_err();
        assert!(
            reason.contains("14.25") && reason.contains("15"),
            "{reason}"
        );
        assert!(admit(old, 14).is_ok());
        assert!(admit(ServerVersion::parse("18.7"), 15).is_ok());
    }

    #[test]
    fn a_server_whose_version_cannot_be_read_is_let_through() {
        assert!(admit(None, 18).is_ok());
    }

    #[test]
    fn a_version_prints_as_major_dot_minor() {
        assert_eq!(ServerVersion::parse("17.12").unwrap().to_string(), "17.12");
    }
}
