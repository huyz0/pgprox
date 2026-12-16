//! The configuration document, as an operator writes it.
//!
//! # Why this is not `Config` with `Deserialize` on it
//!
//! `pgprox_core::Config` is the shape the code wants. This is the shape a human
//! wants, and they are not the same shape. `mode: drain` reads better than the
//! enum variant name, `drain_grace: 60s` reads better than a count of seconds,
//! and `db-1:5432` reads better than a struct with a host and a port in it.
//!
//! Keeping them apart also means the file format is a decision this crate owns
//! rather than a consequence of how a struct in `pgprox-core` happens to be
//! laid out. A field can be renamed there without every deployment's `ConfigMap`
//! becoming invalid.
//!
//! # Every error names its field
//!
//! A config error with no field name means reading the whole document to guess
//! which line is wrong, at the moment the node will not start. `serde_yaml`
//! reports a line and column, and the conversion below reports a field path, so
//! between them an operator gets pointed at the problem rather than at the
//! file.

use std::collections::BTreeMap;
use std::time::Duration;

use pgprox_core::cluster::NodeMode;
use pgprox_core::config::{
    Config, ConfigError, NodeOverride, QueryCacheConfig, ServerConfig, TenantCache,
};
use pgprox_core::ids::{ServerId, TenantId};
use serde::Deserialize;

/// The document, as written.
///
/// `deny_unknown_fields` on purpose. A misspelled key that is silently ignored
/// is the worst kind of configuration bug: the operator sees their edit in git,
/// the node reports no error, and the setting they meant to change never took
/// effect.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConfigDocument {
    /// Per-upstream-server limits.
    #[serde(default)]
    pub servers: Vec<ServerDocument>,
    /// Per-node overrides. This is where drain lives.
    #[serde(default)]
    pub nodes: BTreeMap<String, NodeDocument>,
    /// Client connections this node accepts.
    #[serde(default)]
    pub max_client_conns: Option<u32>,
    /// How long a draining node waits before force-closing what remains.
    #[serde(default)]
    pub drain_grace: Option<String>,
    /// Upper bound on how long a resolved grant may be cached.
    #[serde(default)]
    pub grant_ttl_cap: Option<String>,
    /// The query cache. Absent is a node that caches nothing.
    #[serde(default)]
    pub query_cache: Option<QueryCacheDocument>,
    /// Optional traffic shadowing policies.
    #[serde(default)]
    pub shadow: Option<crate::shadow::Document>,
    /// Maximum concurrent live replication connections.
    #[serde(default)]
    pub live_replication_limit: u32,
    /// How a failed attempt to open an upstream connection is retried.
    /// Absent is a node that retries nothing, same as `attempts: 0`.
    #[serde(default)]
    pub retry: Option<RetryDocument>,
    /// Repetitions of an unnamed read before promotion.
    pub unnamed_prepare_threshold: Option<u8>,
    /// Number of plans available to unnamed reads on each backend.
    pub unnamed_plan_slots: Option<u8>,
    /// How long an authenticated client may sit idle before it is closed.
    /// Absent is off, which is also the default.
    #[serde(default)]
    pub client_idle_timeout: Option<String>,
    /// The oldest Postgres major an upstream may run. Absent is
    /// `OLDEST_SUPPORTED_SERVER`, 14.
    #[serde(default)]
    pub min_server_version: Option<u32>,
    /// How far behind its primary a replica may be, as a size such as
    /// `16MB`. Absent is no ceiling, which is also the default.
    #[serde(default)]
    pub max_replica_lag: Option<String>,
    /// How reads spread across a database's replicas: `round_robin`, the
    /// default, or `database`, every read of a database on one replica.
    #[serde(default)]
    pub read_spread: Option<String>,
    /// Which zone this node is in. `PGPROX_ZONE` overrides it. ADR 0043.
    #[serde(default)]
    pub zone: Option<String>,
    /// Finding replicas from their primary. Absent is off. ADR 0043.
    #[serde(default)]
    pub replica_discovery: Option<DiscoveryDocument>,
}

/// The `replica_discovery` section. ADR 0043.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DiscoveryDocument {
    /// A file whose first line is `role:password`, for a role with
    /// `pg_monitor`. Required.
    pub login_file: String,
    /// `primary`, the default, or `domain`.
    #[serde(default)]
    pub tls_name: Option<String>,
    /// The port replicas listen on. The primary's when absent.
    #[serde(default)]
    pub port: Option<u16>,
    /// How often each primary is asked, written with a unit. `5s` when absent.
    #[serde(default)]
    pub interval: Option<String>,
    /// Subnet to zone, such as `10.0.0.0/20: us-east-1a`.
    #[serde(default)]
    pub zones: Option<std::collections::BTreeMap<String, String>>,
    /// Follow a promoted replica when the primary is gone and the resolver
    /// names none. Off when absent. ADR 0043.
    #[serde(default)]
    pub follow_promotion: Option<bool>,
}

impl DiscoveryDocument {
    fn into_discovery_config(self) -> Result<pgprox_core::config::DiscoveryConfig, ConfigError> {
        use pgprox_core::config::{DiscoveredTlsName, DiscoveryConfig, Subnet};
        let invalid = |field: &str, reason: String| ConfigError::Invalid {
            field: format!("replica_discovery.{field}"),
            reason,
        };
        if self.login_file.trim().is_empty() {
            return Err(invalid("login_file", "is empty".into()));
        }
        let tls_name = match self.tls_name.as_deref() {
            None | Some("primary") => DiscoveredTlsName::Primary,
            Some("domain") => DiscoveredTlsName::Domain,
            Some(other) => {
                return Err(invalid(
                    "tls_name",
                    format!("`{other}` is not `primary` or `domain`"),
                ));
            }
        };
        if self.port == Some(0) {
            return Err(invalid("port", "is zero".into()));
        }
        let interval = optional_duration(self.interval.as_deref(), "replica_discovery.interval")?
            .unwrap_or(Duration::from_secs(5));
        if interval.is_zero() {
            return Err(invalid("interval", "is zero".into()));
        }
        let zones = self
            .zones
            .unwrap_or_default()
            .into_iter()
            .map(|(subnet, zone)| {
                let subnet = Subnet::parse(&subnet).map_err(|reason| invalid("zones", reason))?;
                if zone.is_empty() {
                    return Err(invalid("zones", "a zone is empty".into()));
                }
                Ok((subnet, zone))
            })
            .collect::<Result<_, _>>()?;
        Ok(DiscoveryConfig {
            login_file: self.login_file.into(),
            tls_name,
            port: self.port,
            interval,
            zones,
            follow_promotion: self.follow_promotion.unwrap_or(false),
        })
    }
}

/// The retry section.
///
/// Absent, or present with `attempts: 0`, both mean the same thing: the first
/// failure is the only one. Two ways to write "off" rather than one is
/// deliberate, the same choice `query_cache` makes: a document that adds the
/// section later to change `base` or `max` without yet deciding to turn
/// retrying on should be able to write `attempts: 0` explicitly.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RetryDocument {
    /// How many times to retry after the first failure.
    #[serde(default)]
    pub attempts: Option<u32>,
    /// The delay before the first retry, before backoff or jitter, written
    /// with a unit: `20ms`.
    #[serde(default)]
    pub base: Option<String>,
    /// The delay no retry waits longer than, written with a unit: `2s`.
    #[serde(default)]
    pub max: Option<String>,
    /// Whether a lone autocommit statement a demoted primary refused with
    /// `25006` is sent once more to its replacement. Off when absent.
    /// `M111.8`.
    #[serde(default)]
    pub replay_refused: Option<bool>,
}

/// The query cache section.
///
/// Absent from a document means the cache serves nobody, and so does a section
/// with no `tenants` in it. ADR 0021 makes that the default and a tenant has to
/// ask, which is why there is no `enabled` key to disagree with the list.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QueryCacheDocument {
    /// The node's byte budget, written with a unit: `64MiB`.
    ///
    /// Named for what it resolves to and written with a unit, the way
    /// `drain_grace: 60s` is. The alternative, a friendlier `max_size`, means
    /// that validation rejecting the value names a field the operator never
    /// wrote.
    #[serde(default)]
    pub max_bytes: Option<String>,
    /// The largest single answer the proxy will hold on the chance it is
    /// cacheable, written with a unit: `1MiB`.
    ///
    /// pgpool-II's `memqcache_maxcache`. A different resource from `max_bytes`
    /// and so a different key: that one bounds the store, this one bounds a
    /// buffer held per session while an answer is in flight. `M25.2`.
    #[serde(default)]
    pub max_entry_bytes: Option<String>,
    /// The longest TTL any tenant may have, whatever it asks for.
    #[serde(default)]
    pub ttl_cap: Option<String>,
    /// Tenants that have opted in, keyed by tenant ID.
    #[serde(default)]
    pub tenants: BTreeMap<String, TenantCacheDocument>,
}

/// One tenant's terms.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TenantCacheDocument {
    /// How stale this tenant accepts its cached reads being.
    ///
    /// Required, with no default. A tenant opting in is stating something about
    /// its own workload, and a default would be this file guessing at it. The
    /// serde error for a tenant that omits it names `ttl`, which is the thing
    /// the operator has to decide.
    pub ttl: String,
}

/// One upstream server's limits.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ServerDocument {
    /// `host:port`.
    pub server: String,
    /// The cluster-wide cap.
    ///
    /// Set this to the server's `max_connections` minus a reserve for superuser
    /// and maintenance sessions.
    pub max_connections: u32,
    /// Fraction of the cap handed out as guaranteed per-node share.
    #[serde(default)]
    pub guaranteed_fraction: Option<f64>,
}

/// One node's override.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeDocument {
    /// `active` or `drain`.
    ///
    /// Optional, because listing a node is also how the fleet is declared:
    /// `max_client_conns` is per node but the guaranteed share is divided by
    /// the configured fleet size, so an operator has to be able to write
    /// `pgprox-2: {}` and mean "exists, taking work". Requiring the field made
    /// the only way to declare a node a line that also said something about
    /// its mode.
    #[serde(default)]
    pub mode: Option<String>,
}

impl ConfigDocument {
    /// Parses a document.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Invalid`] with the location `serde_yaml` reported, so an
    /// operator gets a line rather than a file.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        serde_yaml::from_str(text).map_err(|err| {
            let field = err.location().map_or_else(
                || "document".to_owned(),
                |at| format!("line {}, column {}", at.line(), at.column()),
            );
            ConfigError::Invalid {
                field,
                reason: err.to_string(),
            }
        })
    }

    /// Converts to the shape the code wants, validating on the way.
    ///
    /// Validation is `Config::validate`, the same function the fake calls, so
    /// this crate and the fake cannot disagree about what is acceptable.
    ///
    /// # Errors
    ///
    /// [`ConfigError::Invalid`] naming the field, whether the problem is in the
    /// conversion or in the resulting configuration.
    pub fn into_config(self) -> Result<Config, ConfigError> {
        let mut servers = Vec::with_capacity(self.servers.len());
        for server in self.servers {
            servers.push(server.into_server_config()?);
        }

        let mut nodes = BTreeMap::new();
        for (name, node) in self.nodes {
            let Some(text) = node.mode else {
                nodes.insert(name, NodeOverride::default());
                continue;
            };
            let mode = parse_mode(&text).ok_or_else(|| ConfigError::Invalid {
                field: format!("nodes.{name}.mode"),
                reason: format!("expected `active` or `drain`, got `{text}`"),
            })?;
            nodes.insert(name, NodeOverride { mode });
        }

        let defaults = Config::default();
        let config = Config {
            servers,
            nodes,
            max_client_conns: self.max_client_conns.unwrap_or(defaults.max_client_conns),
            drain_grace: optional_duration(self.drain_grace.as_deref(), "drain_grace")?
                .unwrap_or(defaults.drain_grace),
            grant_ttl_cap: optional_duration(self.grant_ttl_cap.as_deref(), "grant_ttl_cap")?
                .unwrap_or(defaults.grant_ttl_cap),
            shadow: self.shadow.unwrap_or_default().normalize()?,
            live_replication_limit: self.live_replication_limit,
            query_cache: match self.query_cache {
                // No section is a node that caches nothing, which is the
                // default rather than a special case: the default itself has
                // an empty tenant list.
                None => defaults.query_cache,
                Some(document) => document.into_query_cache_config(&defaults.query_cache)?,
            },
            unnamed_prepare_threshold: self
                .unnamed_prepare_threshold
                .unwrap_or(defaults.unnamed_prepare_threshold),
            unnamed_plan_slots: self
                .unnamed_plan_slots
                .unwrap_or(defaults.unnamed_plan_slots),
            replay_refused: self
                .retry
                .as_ref()
                .and_then(|retry| retry.replay_refused)
                .unwrap_or(defaults.replay_refused),
            retry: match self.retry {
                None => defaults.retry,
                Some(document) => document.into_retry_config(&defaults.retry)?,
            },
            client_idle_timeout: optional_duration(
                self.client_idle_timeout.as_deref(),
                "client_idle_timeout",
            )?,
            min_server_version: self
                .min_server_version
                .unwrap_or(defaults.min_server_version),
            max_replica_lag: optional_size(self.max_replica_lag.as_deref(), "max_replica_lag")?
                .map(|bytes| u64::try_from(bytes).unwrap_or(u64::MAX)),
            read_spread: read_spread(self.read_spread.as_deref())?,
            zone: match self.zone {
                Some(zone) if zone.trim().is_empty() => {
                    return Err(ConfigError::Invalid {
                        field: "zone".into(),
                        reason: "is empty; leave it out for no zone".into(),
                    });
                }
                zone => zone,
            },
            replica_discovery: self
                .replica_discovery
                .map(DiscoveryDocument::into_discovery_config)
                .transpose()?,
        };

        config.validate()?;
        Ok(config)
    }
}

impl ServerDocument {
    fn into_server_config(self) -> Result<ServerConfig, ConfigError> {
        let server = parse_server(&self.server)?;
        Ok(ServerConfig {
            server,
            max_connections: self.max_connections,
            // Matches `pgprox-cluster`'s own default. Named here rather than
            // left implicit, because an operator omitting it should get the
            // documented behaviour and not whatever a struct default happens to
            // be.
            guaranteed_fraction: self.guaranteed_fraction.unwrap_or(0.5),
        })
    }
}

impl QueryCacheDocument {
    /// Resolves the section, filling in what was not written.
    fn into_query_cache_config(
        self,
        defaults: &QueryCacheConfig,
    ) -> Result<QueryCacheConfig, ConfigError> {
        let mut tenants = BTreeMap::new();
        for (name, tenant) in self.tenants {
            // A key is matched against the tenant a grant names, so a stray
            // space is not a cosmetic difference: it is a tenant that never
            // matches anything, silently, which is the same failure
            // `deny_unknown_fields` exists to prevent one level up. Refused
            // rather than trimmed, because trimming would quietly change an
            // identifier this crate does not own.
            if name.trim() != name || name.is_empty() {
                return Err(ConfigError::Invalid {
                    field: "query_cache.tenants".to_owned(),
                    reason: format!(
                        "`{name}` is not a tenant ID anything will match; \
                         a name is required and cannot be padded with spaces"
                    ),
                });
            }
            let ttl = parse_duration(&tenant.ttl, &format!("query_cache.tenants.{name}.ttl"))?;
            tenants.insert(TenantId::new(&name), TenantCache { ttl });
        }

        Ok(QueryCacheConfig {
            max_bytes: optional_size(self.max_bytes.as_deref(), "query_cache.max_bytes")?
                .unwrap_or(defaults.max_bytes),
            max_entry_bytes: optional_size(
                self.max_entry_bytes.as_deref(),
                "query_cache.max_entry_bytes",
            )?
            .unwrap_or(defaults.max_entry_bytes),
            ttl_cap: optional_duration(self.ttl_cap.as_deref(), "query_cache.ttl_cap")?
                .unwrap_or(defaults.ttl_cap),
            tenants,
        })
    }
}

impl RetryDocument {
    fn into_retry_config(
        self,
        defaults: &pgprox_core::retry::RetryConfig,
    ) -> Result<pgprox_core::retry::RetryConfig, ConfigError> {
        Ok(pgprox_core::retry::RetryConfig {
            attempts: self.attempts.unwrap_or(defaults.attempts),
            base: optional_duration(self.base.as_deref(), "retry.base")?.unwrap_or(defaults.base),
            max: optional_duration(self.max.as_deref(), "retry.max")?.unwrap_or(defaults.max),
        })
    }
}

/// Reads `host:port`.
///
/// The port is required. A bare host would have to default to 5432, and a
/// configuration that silently points at the wrong port is worse than one that
/// refuses to start.
pub(crate) fn parse_server(text: &str) -> Result<ServerId, ConfigError> {
    let invalid = |reason: String| ConfigError::Invalid {
        field: format!("servers[{text}].server"),
        reason,
    };

    // `ServerId::parse` decides what a valid address is, so this crate and the
    // admin API cannot disagree about it. The reasons below are this crate's,
    // because a config error has to name a field and a URL path does not.
    if let Some(server) = ServerId::parse(text) {
        return Ok(server);
    }

    let Some((host, port)) = text.rsplit_once(':') else {
        return Err(invalid(
            "expected `host:port`, with the port written out".to_owned(),
        ));
    };
    if host.is_empty() {
        return Err(invalid("the host is empty".to_owned()));
    }
    if port.parse::<u16>().is_ok_and(|port| port == 0) {
        return Err(invalid(
            "port 0 is not a port anything listens on".to_owned(),
        ));
    }
    Err(invalid(format!("`{port}` is not a port number")))
}

/// Reads `active` or `drain`.
fn parse_mode(text: &str) -> Option<NodeMode> {
    match text.trim().to_ascii_lowercase().as_str() {
        "active" => Some(NodeMode::Active),
        // `draining` too, because that is the word gossip and the metrics use,
        // and an operator copying it out of a dashboard should not be punished.
        "drain" | "draining" => Some(NodeMode::Draining),
        _ => None,
    }
}

/// Reads an optional duration, naming the field if it is wrong.
pub(crate) fn optional_duration(
    text: Option<&str>,
    field: &str,
) -> Result<Option<Duration>, ConfigError> {
    text.map(|text| parse_duration(text, field)).transpose()
}

/// Reads `500ms`, `60s`, `5m` or `1h`.
///
/// A unit is required. A bare number would have to mean seconds, and somebody
/// writing `drain_grace: 500` meaning milliseconds would get eight minutes of
/// drain instead, which they would discover during a deploy.
fn parse_duration(text: &str, field: &str) -> Result<Duration, ConfigError> {
    let invalid = |reason: String| ConfigError::Invalid {
        field: field.to_owned(),
        reason,
    };

    let trimmed = text.trim();
    let split = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(|| invalid(format!("`{trimmed}` has no unit; write `{trimmed}s`")))?;
    let (value, unit) = trimmed.split_at(split);

    let value: u64 = value
        .parse()
        .map_err(|_| invalid(format!("`{trimmed}` does not start with a number")))?;

    let millis = match unit.trim() {
        "ms" => 1,
        "s" => 1_000,
        "m" => 60 * 1_000,
        "h" => 60 * 60 * 1_000,
        other => {
            return Err(invalid(format!(
                "`{other}` is not a unit; use ms, s, m or h"
            )));
        }
    };

    value
        .checked_mul(millis)
        .map(Duration::from_millis)
        .ok_or_else(|| invalid(format!("`{trimmed}` is longer than any useful timeout")))
}

/// Reads an optional size, naming the field if it is wrong.
/// Reads `read_spread`. Absent is round robin, which is also the default.
fn read_spread(text: Option<&str>) -> Result<pgprox_core::route::ReadSpread, ConfigError> {
    use pgprox_core::route::ReadSpread;
    match text.map(str::trim) {
        None | Some("round_robin") => Ok(ReadSpread::RoundRobin),
        Some("database") => Ok(ReadSpread::ByDatabase),
        Some(other) => Err(ConfigError::Invalid {
            field: "read_spread".into(),
            reason: format!("{other:?} is not one of round_robin, database"),
        }),
    }
}

pub(crate) fn optional_size(text: Option<&str>, field: &str) -> Result<Option<usize>, ConfigError> {
    text.map(|text| parse_size(text, field)).transpose()
}

/// Reads `512B`, `64MiB` or `2GB`.
///
/// A unit is required, for the reason a duration needs one: `max_bytes: 64`
/// meaning bytes when the operator meant megabytes is `drain_grace: 500` again,
/// and the failure is a cache that quietly holds nothing.
///
/// Both spellings are accepted with their real meanings, `MB` as a million and
/// `MiB` as 1,048,576, rather than one of them being refused. An operator who
/// writes the one this file did not choose finds out during a deploy, and the
/// difference between the two is 5%, which is not worth a failed rollout.
fn parse_size(text: &str, field: &str) -> Result<usize, ConfigError> {
    let invalid = |reason: String| ConfigError::Invalid {
        field: field.to_owned(),
        reason,
    };

    let trimmed = text.trim();
    let split = trimmed
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(|| invalid(format!("`{trimmed}` has no unit; write `{trimmed}B`")))?;
    let (value, unit) = trimmed.split_at(split);

    let value: u64 = value
        .parse()
        .map_err(|_| invalid(format!("`{trimmed}` does not start with a number")))?;

    let scale: u64 = match unit.trim().to_ascii_lowercase().as_str() {
        "b" => 1,
        "kb" => 1_000,
        "mb" => 1_000_000,
        "gb" => 1_000_000_000,
        "kib" => 1 << 10,
        "mib" => 1 << 20,
        "gib" => 1 << 30,
        other => {
            return Err(invalid(format!(
                "`{other}` is not a unit; use B, KB, MB, GB, KiB, MiB or GiB"
            )));
        }
    };

    value
        .checked_mul(scale)
        .and_then(|bytes| usize::try_from(bytes).ok())
        .ok_or_else(|| {
            invalid(format!(
                "`{trimmed}` is more memory than this machine addresses"
            ))
        })
}

/// Parses a document and converts it in one step.
///
/// # Errors
///
/// [`ConfigError::Invalid`] naming the field or the line.
pub fn parse(text: &str) -> Result<Config, ConfigError> {
    ConfigDocument::parse(text)?.into_config()
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::panic)]
mod tests {
    use super::*;

    /// The document from ADR 0006, as an operator would write it.
    const EXAMPLE: &str = r"
max_client_conns: 50000
drain_grace: 60s
grant_ttl_cap: 5m
servers:
  - server: db-1:5432
    max_connections: 4000
    guaranteed_fraction: 0.5
nodes:
  pgprox-2: { mode: drain }
";

    fn field_of(err: &ConfigError) -> String {
        match err {
            ConfigError::Invalid { field, .. } => field.clone(),
            other => unreachable!("wrong variant: {other:?}"),
        }
    }

    #[test]
    fn the_documented_example_parses() {
        let config = parse(EXAMPLE).unwrap();

        assert_eq!(config.max_client_conns, 50_000);
        assert_eq!(config.drain_grace, Duration::from_secs(60));
        assert_eq!(config.grant_ttl_cap, Duration::from_secs(300));
        assert_eq!(config.servers.len(), 1);
        assert_eq!(config.servers[0].server, ServerId::new("db-1", 5432));
        assert_eq!(config.servers[0].max_connections, 4_000);
        assert_eq!(config.mode_for("pgprox-2"), NodeMode::Draining);
        assert_eq!(config.mode_for("pgprox-0"), NodeMode::Active);
    }

    #[test]
    fn an_empty_document_is_the_default_configuration() {
        // A ConfigMap that exists but says nothing should start the node, not
        // stop it.
        for text in ["", "{}", "# just a comment\n"] {
            let config = parse(text).unwrap_or_else(|e| panic!("{text:?}: {e}"));
            assert_eq!(config, Config::default(), "{text:?}");
        }
    }

    #[test]
    fn a_misspelled_key_is_rejected_rather_than_ignored() {
        // The worst configuration bug there is: the operator sees their edit in
        // git, the node reports nothing, and the setting never took effect.
        let err = parse("max_client_connections: 10\n").unwrap_err();
        assert!(
            err.to_string().contains("max_client_connections"),
            "the error should name the key that was not understood, got {err}"
        );
    }

    #[test]
    fn a_misspelled_nested_key_is_rejected_too() {
        let err = parse("servers:\n  - server: db-1:5432\n    max_conns: 10\n").unwrap_err();
        assert!(err.to_string().contains("max_conns"), "got {err}");
    }

    #[test]
    fn malformed_yaml_reports_where() {
        // An operator gets a line rather than a file.
        let err = parse("servers:\n  - server: [unclosed\n").unwrap_err();
        assert!(field_of(&err).contains("line"), "got {err:?}");
    }

    #[test]
    fn a_server_needs_its_port_written_out() {
        // Defaulting to 5432 would let a configuration silently point at the
        // wrong port, which is worse than refusing to start.
        let err = parse("servers:\n  - server: db-1\n    max_connections: 10\n").unwrap_err();
        assert!(err.to_string().contains("host:port"), "got {err}");
        assert!(field_of(&err).contains("db-1"), "got {err:?}");
    }

    #[test]
    fn a_bad_server_address_names_itself() {
        for (address, expected) in [
            ("db-1:", "not a port number"),
            ("db-1:abc", "not a port number"),
            ("db-1:99999", "not a port number"),
            ("db-1:0", "port 0"),
            (":5432", "host is empty"),
        ] {
            let text = format!("servers:\n  - server: \"{address}\"\n    max_connections: 10\n");
            let err = parse(&text).unwrap_err();
            assert!(
                err.to_string().contains(expected),
                "{address}: expected {expected:?}, got {err}"
            );
        }
    }

    #[test]
    fn an_ipv6_address_still_parses() {
        // The port is split from the right, so the colons inside the address do
        // not confuse it.
        let text = "servers:\n  - server: \"[::1]:5432\"\n    max_connections: 10\n";
        let config = parse(text).unwrap();
        assert_eq!(config.servers[0].server, ServerId::new("[::1]", 5432));
    }

    #[test]
    fn no_retry_section_means_retry_is_off() {
        let config = parse("servers:\n  - server: db-1:5432\n    max_connections: 10\n").unwrap();
        assert_eq!(config.retry.attempts, 0);
    }

    #[test]
    fn a_retry_section_is_read_field_by_field() {
        let text = "servers:\n  - server: db-1:5432\n    max_connections: 10\n\
                     retry:\n  attempts: 5\n  base: 20ms\n  max: 3s\n";
        let config = parse(text).unwrap();
        assert_eq!(config.retry.attempts, 5);
        assert_eq!(config.retry.base, Duration::from_millis(20));
        assert_eq!(config.retry.max, Duration::from_secs(3));
    }

    #[test]
    fn a_retry_section_can_spell_out_off_explicitly() {
        let text = "servers:\n  - server: db-1:5432\n    max_connections: 10\n\
                     retry:\n  attempts: 0\n";
        let config = parse(text).unwrap();
        assert_eq!(config.retry.attempts, 0);
    }

    #[test]
    fn replaying_a_refused_write_is_off_until_the_retry_section_says_so() {
        let off = parse("servers:\n  - server: db-1:5432\n    max_connections: 10\n").unwrap();
        assert!(!off.replay_refused);
        assert_eq!(
            (off.unnamed_prepare_threshold, off.unnamed_plan_slots),
            (3, 8)
        );
        let disabled =
            parse("servers: []\nunnamed_prepare_threshold: 0\nunnamed_plan_slots: 2\n").unwrap();
        assert_eq!(
            (
                disabled.unnamed_prepare_threshold,
                disabled.unnamed_plan_slots
            ),
            (0, 2)
        );
        let text = "servers:\n  - server: db-1:5432\n    max_connections: 10\n\
                     retry:\n  replay_refused: true\n";
        let on = parse(text).unwrap();
        assert!(on.replay_refused);
        assert_eq!(
            on.retry.attempts, 0,
            "replaying is not the same switch as retrying"
        );
    }

    #[test]
    fn no_min_server_version_means_the_oldest_supported() {
        let config = parse("servers: []\n").unwrap();
        assert_eq!(
            config.min_server_version,
            pgprox_core::config::OLDEST_SUPPORTED_SERVER
        );
    }

    #[test]
    fn the_zone_is_off_unless_set() {
        let config = parse("servers: []\n").unwrap();
        assert_eq!(config.zone, None);
        assert_eq!(parse("zone: az-a\n").unwrap().zone.as_deref(), Some("az-a"));
        assert_eq!(field_of(&parse("zone: ''\n").unwrap_err()), "zone");
    }

    #[test]
    fn replica_discovery_reads_every_key() {
        use pgprox_core::config::DiscoveredTlsName;
        assert_eq!(parse("servers: []\n").unwrap().replica_discovery, None);
        let config = parse(
            "replica_discovery:\n  login_file: /etc/pgprox/monitor\n  tls_name: domain\n  \
             port: 6432\n  interval: 2s\n  follow_promotion: true\n  zones:\n    \
             10.0.0.0/20: az-a\n    10.0.16.0/20: az-b\n",
        )
        .unwrap();
        let discovery = config.replica_discovery.unwrap();
        assert_eq!(discovery.login_file.to_str(), Some("/etc/pgprox/monitor"));
        assert_eq!(discovery.tls_name, DiscoveredTlsName::Domain);
        assert_eq!(discovery.port, Some(6432));
        assert_eq!(discovery.interval, Duration::from_secs(2));
        assert!(discovery.follow_promotion);
        assert_eq!(
            discovery.zone_of("10.0.17.4".parse().unwrap()),
            Some("az-b")
        );
        assert_eq!(discovery.zone_of("10.0.1.4".parse().unwrap()), Some("az-a"));
        assert_eq!(discovery.zone_of("10.1.0.1".parse().unwrap()), None);

        let defaults = parse("replica_discovery:\n  login_file: /x\n")
            .unwrap()
            .replica_discovery
            .unwrap();
        assert_eq!(defaults.tls_name, DiscoveredTlsName::Primary);
        assert_eq!(defaults.port, None);
        assert_eq!(defaults.interval, Duration::from_secs(5));
        assert!(defaults.zones.is_empty());
        assert!(!defaults.follow_promotion);
    }

    #[test]
    fn replica_discovery_refuses_what_it_cannot_use() {
        for (text, field) in [
            ("  login_file: ' '\n", "replica_discovery.login_file"),
            (
                "  login_file: /x\n  tls_name: ip\n",
                "replica_discovery.tls_name",
            ),
            ("  login_file: /x\n  port: 0\n", "replica_discovery.port"),
            (
                "  login_file: /x\n  interval: 0s\n",
                "replica_discovery.interval",
            ),
            (
                "  login_file: /x\n  zones:\n    10.0.0.0: a\n",
                "replica_discovery.zones",
            ),
            (
                "  login_file: /x\n  zones:\n    10.0.0.0/8: ''\n",
                "replica_discovery.zones",
            ),
        ] {
            let err = parse(&format!("replica_discovery:\n{text}")).unwrap_err();
            assert_eq!(field_of(&err), field, "{text}");
        }
    }

    #[test]
    fn read_spread_is_round_robin_unless_set_to_database() {
        use pgprox_core::route::ReadSpread;
        assert_eq!(
            parse("servers: []\n").unwrap().read_spread,
            ReadSpread::RoundRobin
        );
        assert_eq!(
            parse("read_spread: round_robin\n").unwrap().read_spread,
            ReadSpread::RoundRobin
        );
        assert_eq!(
            parse("read_spread: database\n").unwrap().read_spread,
            ReadSpread::ByDatabase
        );
        let err = parse("read_spread: sticky\n").unwrap_err();
        assert_eq!(field_of(&err), "read_spread");
    }

    #[test]
    fn no_max_replica_lag_means_no_ceiling() {
        assert_eq!(parse("servers: []\n").unwrap().max_replica_lag, None);
    }

    #[test]
    fn a_max_replica_lag_is_read_as_a_size() {
        let config = parse("max_replica_lag: 16MiB\n").unwrap();
        assert_eq!(config.max_replica_lag, Some(16 * 1024 * 1024));
        let err = parse("max_replica_lag: lots\n").unwrap_err();
        assert_eq!(field_of(&err), "max_replica_lag");
    }

    #[test]
    fn a_min_server_version_is_read() {
        let config = parse("min_server_version: 16\n").unwrap();
        assert_eq!(config.min_server_version, 16);
    }

    #[test]
    fn a_min_server_version_below_what_is_tested_is_refused() {
        let error = parse("min_server_version: 13\n").unwrap_err();
        assert!(error.to_string().contains("min_server_version"), "{error}");
    }

    #[test]
    fn no_client_idle_timeout_section_means_it_is_off() {
        let config = parse("servers:\n  - server: db-1:5432\n    max_connections: 10\n").unwrap();
        assert_eq!(config.client_idle_timeout, None);
    }

    #[test]
    fn a_client_idle_timeout_is_read_with_its_unit() {
        let text = "servers:\n  - server: db-1:5432\n    max_connections: 10\n\
                     client_idle_timeout: 10m\n";
        let config = parse(text).unwrap();
        assert_eq!(config.client_idle_timeout, Some(Duration::from_secs(600)));
    }

    #[test]
    fn the_guaranteed_fraction_defaults_to_the_documented_value() {
        let text = "servers:\n  - server: db-1:5432\n    max_connections: 10\n";
        let config = parse(text).unwrap();
        assert!((config.servers[0].guaranteed_fraction - 0.5).abs() < f64::EPSILON);
    }

    #[test]
    fn durations_take_a_unit() {
        for (written, expected) in [
            ("500ms", Duration::from_millis(500)),
            ("60s", Duration::from_secs(60)),
            ("5m", Duration::from_secs(300)),
            ("2h", Duration::from_secs(7_200)),
            (" 30s ", Duration::from_secs(30)),
        ] {
            let config = parse(&format!("drain_grace: \"{written}\"\n")).unwrap();
            assert_eq!(config.drain_grace, expected, "{written}");
        }
    }

    #[test]
    fn a_duration_without_a_unit_is_refused_with_a_suggestion() {
        // Somebody writing `drain_grace: 500` meaning milliseconds would get
        // eight minutes of drain instead, and find out during a deploy.
        let err = parse("drain_grace: \"500\"\n").unwrap_err();
        assert!(err.to_string().contains("500s"), "got {err}");
        assert_eq!(field_of(&err), "drain_grace");
    }

    #[test]
    fn a_duration_with_a_bad_unit_lists_the_ones_that_work() {
        let err = parse("grant_ttl_cap: \"5 fortnights\"\n").unwrap_err();
        assert!(err.to_string().contains("ms, s, m or h"), "got {err}");
        assert_eq!(field_of(&err), "grant_ttl_cap");
    }

    #[test]
    fn an_absurd_duration_is_refused_rather_than_wrapping() {
        let err = parse("drain_grace: \"99999999999999999999h\"\n").unwrap_err();
        assert!(matches!(err, ConfigError::Invalid { .. }), "{err:?}");
    }

    #[test]
    fn a_node_mode_accepts_the_word_the_dashboard_shows() {
        // `draining` is what gossip and the metrics call it, and an operator
        // copying it out of a dashboard should not be punished.
        for word in ["drain", "draining", "DRAIN", " Draining "] {
            let text = format!("nodes:\n  pgprox-2: {{ mode: \"{word}\" }}\n");
            let config = parse(&text).unwrap();
            assert_eq!(config.mode_for("pgprox-2"), NodeMode::Draining, "{word}");
        }

        let config = parse("nodes:\n  pgprox-2: { mode: active }\n").unwrap();
        assert_eq!(config.mode_for("pgprox-2"), NodeMode::Active);

        // And a node listed with nothing said about it, which is how the fleet
        // is declared: the guaranteed share is divided by the configured size,
        // so an operator has to be able to write a node down without saying
        // anything about its mode.
        let listed = parse("nodes:\n  pgprox-2: {}\n  pgprox-3: {}\n").unwrap();
        assert_eq!(listed.nodes.len(), 2);
        assert_eq!(listed.mode_for("pgprox-3"), NodeMode::Active);
        assert_eq!(config.mode_for("pgprox-2"), NodeMode::Active);
    }

    #[test]
    fn an_unknown_node_mode_names_the_node_and_the_options() {
        let err = parse("nodes:\n  pgprox-2: { mode: paused }\n").unwrap_err();
        assert_eq!(field_of(&err), "nodes.pgprox-2.mode");
        assert!(err.to_string().contains("active"), "got {err}");
        assert!(err.to_string().contains("paused"), "got {err}");
    }

    #[test]
    fn a_document_that_parses_but_is_invalid_is_still_rejected() {
        // Validation is Config::validate, the same function the fake calls, so
        // this crate and the fake cannot disagree about what is acceptable.
        let err = parse("max_client_conns: 0\n").unwrap_err();
        assert_eq!(field_of(&err), "max_client_conns");

        let duplicate = "servers:\n  - server: db-1:5432\n    max_connections: 10\n  - server: db-1:5432\n    max_connections: 20\n";
        let err = parse(duplicate).unwrap_err();
        assert!(err.to_string().contains("twice"), "got {err}");

        let fraction = "servers:\n  - server: db-1:5432\n    max_connections: 10\n    guaranteed_fraction: 1.5\n";
        let err = parse(fraction).unwrap_err();
        assert!(err.to_string().contains("guaranteed_fraction"), "got {err}");
    }

    #[test]
    fn a_document_with_no_cache_section_caches_nothing() {
        // ADR 0021's first consequence, checked where an operator would notice
        // it: the document they already have does not start caching under them.
        let config = parse(EXAMPLE).unwrap();
        assert!(config.query_cache.is_off());
        assert!(!config.query_cache.serves(&TenantId::new("acme")));
    }

    #[test]
    fn the_per_answer_cap_is_read_and_defaults_when_absent() {
        // `M25.2`, and pgpool-II's `memqcache_maxcache`. A second key rather
        // than a value derived from `max_bytes`, because the two bound
        // different resources: one figure for the store, one buffer per session
        // while an answer is in flight.
        let defaults = pgprox_core::config::QueryCacheConfig::default();

        let absent = parse("query_cache:\n  max_bytes: 8MiB\n").unwrap();
        assert_eq!(
            absent.query_cache.max_entry_bytes, defaults.max_entry_bytes,
            "omitting the key changed the bound"
        );

        let set = parse("query_cache:\n  max_entry_bytes: 4MiB\n").unwrap();
        assert_eq!(set.query_cache.max_entry_bytes, 4 * 1024 * 1024);
        assert_eq!(
            set.query_cache.max_bytes, defaults.max_bytes,
            "setting one moved the other"
        );

        // A unit is required here for the reason it is required everywhere
        // else in this document: a bare number silently means something.
        let err = parse("query_cache:\n  max_entry_bytes: \"4\"\n").unwrap_err();
        assert_eq!(field_of(&err), "query_cache.max_entry_bytes");
    }

    #[test]
    fn a_cache_section_with_no_tenants_still_caches_nothing() {
        // The other way to have written nothing. An operator setting a budget
        // before deciding who gets it has not turned anything on.
        let config = parse("query_cache:\n  max_bytes: 8MiB\n").unwrap();
        assert!(config.query_cache.is_off());
        assert_eq!(config.query_cache.max_bytes, 8 * 1024 * 1024);
    }

    #[test]
    fn a_tenant_opts_in_with_the_staleness_it_accepts() {
        let text = "\
query_cache:
  max_bytes: 16MiB
  ttl_cap: 1m
  tenants:
    acme: { ttl: 5s }
    globex: { ttl: 500ms }
";
        let config = parse(text).unwrap();
        assert_eq!(config.query_cache.max_bytes, 16 * 1024 * 1024);
        assert_eq!(
            config.query_cache.ttl_for(&TenantId::new("acme")),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            config.query_cache.ttl_for(&TenantId::new("globex")),
            Some(Duration::from_millis(500))
        );
        assert_eq!(config.query_cache.ttl_for(&TenantId::new("nobody")), None);
    }

    #[test]
    fn the_section_the_helm_chart_renders_parses() {
        // Block style with unquoted scalars, which is what `toYaml` emits and
        // not what the flow-style tests above write. A chart that rendered a
        // document the node refuses is a failed rollout, and it would be found
        // in a cluster rather than here.
        let text = "\
max_client_conns: 5000
drain_grace: 60s
grant_ttl_cap: 300s

query_cache:
  max_bytes: 16MiB
  ttl_cap: 10s
  tenants:
    acme:
      ttl: 5s
    globex:
      ttl: 500ms
";
        let config = parse(text).unwrap();
        assert_eq!(config.query_cache.max_bytes, 16 * 1024 * 1024);
        assert_eq!(
            config.query_cache.ttl_for(&TenantId::new("acme")),
            Some(Duration::from_secs(5))
        );
        assert_eq!(
            config.query_cache.ttl_for(&TenantId::new("globex")),
            Some(Duration::from_millis(500))
        );
    }

    #[test]
    fn a_tenant_asking_for_more_than_the_cap_gets_the_cap() {
        let text = "query_cache:\n  ttl_cap: 10s\n  tenants:\n    acme: { ttl: 1h }\n";
        let config = parse(text).unwrap();
        assert_eq!(
            config.query_cache.ttl_for(&TenantId::new("acme")),
            Some(Duration::from_secs(10))
        );
    }

    #[test]
    fn a_tenant_that_does_not_say_how_stale_is_refused_by_name() {
        // Required with no default, because a default would be this file
        // guessing at somebody else's workload.
        let err = parse("query_cache:\n  tenants:\n    acme: {}\n").unwrap_err();
        assert!(err.to_string().contains("ttl"), "got {err}");
    }

    #[test]
    fn a_misspelled_cache_key_is_rejected_rather_than_ignored() {
        for text in [
            "query_cache:\n  max_size: 8MiB\n",
            "query_cache:\n  ttl: 5s\n",
            "query_cache:\n  enabled: true\n",
            "query_cache:\n  tenants:\n    acme: { stale: 5s }\n",
        ] {
            let err = parse(text).unwrap_err();
            assert!(
                matches!(err, ConfigError::Invalid { .. }),
                "{text:?} was accepted"
            );
        }
    }

    #[test]
    fn a_bad_tenant_ttl_names_the_tenant() {
        // Which tenant, not just which section. A document with forty tenants
        // in it and an error naming none of them is a search.
        let err = parse("query_cache:\n  tenants:\n    globex: { ttl: \"5\" }\n").unwrap_err();
        assert_eq!(field_of(&err), "query_cache.tenants.globex.ttl");
        assert!(err.to_string().contains("5s"), "got {err}");
    }

    #[test]
    fn a_tenant_name_that_would_never_match_is_refused() {
        // A padded key is not cosmetic: it is a tenant nothing ever resolves
        // to, silently, which is the failure `deny_unknown_fields` exists to
        // prevent one level up.
        for name in ["\"\"", "\" \"", "\" acme\"", "\"acme \""] {
            let text = format!("query_cache:\n  tenants:\n    {name}: {{ ttl: 5s }}\n");
            let err = parse(&text).unwrap_err();
            assert_eq!(field_of(&err), "query_cache.tenants", "{name}");
        }

        // And the name it does match is left exactly as written.
        let config = parse("query_cache:\n  tenants:\n    Acme-EU_1: { ttl: 5s }\n").unwrap();
        assert!(config.query_cache.serves(&TenantId::new("Acme-EU_1")));
    }

    #[test]
    fn sizes_take_a_unit_and_both_spellings_mean_what_they_say() {
        for (written, expected) in [
            ("512B", 512),
            ("64KB", 64_000),
            ("2MB", 2_000_000),
            ("1GB", 1_000_000_000),
            ("64KiB", 64 * 1024),
            ("8MiB", 8 * 1024 * 1024),
            ("1GiB", 1024 * 1024 * 1024),
            // Case is not the operator's problem, and neither is a stray space.
            (" 8mib ", 8 * 1024 * 1024),
            ("8MIB", 8 * 1024 * 1024),
        ] {
            let text = format!("query_cache:\n  max_bytes: \"{written}\"\n");
            let config = parse(&text).unwrap_or_else(|e| panic!("{written}: {e}"));
            assert_eq!(config.query_cache.max_bytes, expected, "{written}");
        }
    }

    #[test]
    fn a_size_without_a_unit_is_refused_with_a_suggestion() {
        // `max_bytes: 64` meaning megabytes is `drain_grace: 500` again, and
        // the failure is a cache that quietly holds nothing.
        let err = parse("query_cache:\n  max_bytes: \"64\"\n").unwrap_err();
        assert_eq!(field_of(&err), "query_cache.max_bytes");
        assert!(err.to_string().contains("64B"), "got {err}");
    }

    #[test]
    fn a_size_with_a_bad_unit_lists_the_ones_that_work() {
        let err = parse("query_cache:\n  max_bytes: \"5 buckets\"\n").unwrap_err();
        assert!(err.to_string().contains("KiB"), "got {err}");
        assert!(err.to_string().contains("MB"), "got {err}");

        let leading = parse("query_cache:\n  max_bytes: \"MiB\"\n").unwrap_err();
        assert!(
            leading.to_string().contains("does not start"),
            "got {leading}"
        );
    }

    #[test]
    fn a_size_larger_than_memory_is_refused_rather_than_wrapping() {
        let err = parse("query_cache:\n  max_bytes: \"99999999999GiB\"\n").unwrap_err();
        assert_eq!(field_of(&err), "query_cache.max_bytes");
        assert!(err.to_string().contains("addresses"), "got {err}");
    }

    #[test]
    fn a_cache_section_that_parses_but_is_invalid_is_still_rejected() {
        // Validation is Config::validate, so the document and the fake cannot
        // disagree about what a usable cache setting is.
        let err = parse("query_cache:\n  ttl_cap: 0s\n").unwrap_err();
        assert_eq!(field_of(&err), "query_cache.ttl_cap");

        let text = "query_cache:\n  max_bytes: 0B\n  tenants:\n    acme: { ttl: 5s }\n";
        let err = parse(text).unwrap_err();
        assert_eq!(field_of(&err), "query_cache.max_bytes");

        // `M25.3`. The pair, through a real document, because the two limits
        // are written by the same operator in the same section and this is the
        // shape they get wrong: raise the one they read about and leave the
        // other where it was.
        let text = "query_cache:\n  max_bytes: 1MiB\n  max_entry_bytes: 4MiB\n  \
                    tenants:\n    acme: { ttl: 5s }\n";
        let err = parse(text).unwrap_err();
        assert_eq!(field_of(&err), "query_cache.max_entry_bytes");
        assert!(err.to_string().contains("max_bytes"), "got {err}");
    }

    #[test]
    fn parsing_never_panics_on_arbitrary_text() {
        // A ConfigMap is operator-controlled rather than hostile, but a node
        // that panics on a bad edit is a node that will not start and cannot
        // say why.
        for text in [
            "\0",
            "servers: [",
            "nodes:\n  - not a map",
            "max_client_conns: not a number",
            "servers: 3",
            &"a: ".repeat(1_000),
            "\u{1f600}",
        ] {
            let _ = parse(text);
        }
    }
}
