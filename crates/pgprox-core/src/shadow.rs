//! Operator policy and resolver offers for shadow traffic.

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::time::Duration;

use crate::auth::Backend;
use crate::config::ConfigError;
use crate::ids::ServerId;

/// The unit selected by the sampler.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Sampling {
    /// An authenticated session.
    #[default]
    Session,
    /// An entire SQL transaction or an autocommit exchange.
    Transaction,
}

/// Which effects the shadow is intended to retain.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Writes {
    /// Run with a read-only transaction default.
    #[default]
    ReadOnly,
    /// Commit only after the live unit succeeds.
    Commit,
    /// Run transactional work and roll it back.
    Rollback,
}

/// How selected units reach the shadow.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Delivery {
    /// Use the bounded in-memory queue.
    #[default]
    BestEffort,
    /// Journal complete units on the operator's encrypted volume.
    Durable,
    /// Wait up to the profile timeout before releasing the terminal reply.
    Wait,
}

/// A shadow destination approved by the operator.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Target {
    /// The exact address allowed for this destination.
    pub server: ServerId,
    /// The exact database allowed for this destination.
    pub database: String,
    /// The dedicated shadow login.
    pub role: String,
    /// Environment variable holding the configured shadow password.
    pub password_env: Option<String>,
    /// Operator attestation that this is an isolated shadow deployment.
    pub isolated: bool,
    /// Use verified TLS to connect.
    pub tls: bool,
}

/// One operator-approved policy for a tenant.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Rule {
    /// Names in the target registry that this tenant can reach.
    pub targets: Vec<String>,
    /// Whether the resolver supplies the target, credentials, and sampling mode.
    pub resolver: bool,
    /// Exact startup database filter.
    pub database: Option<String>,
    /// Exact startup role filter.
    pub role: Option<String>,
    /// Exact startup application name filter.
    pub application: Option<String>,
    /// Percentage of eligible units to select.
    pub percent: u8,
    /// Require a session setting or SQL hint.
    pub client_opt_in: bool,
    /// The operator-selected sampling mode for a config-backed target.
    pub sampling: Sampling,
    /// The shadow write behavior.
    pub writes: Writes,
    /// The shadow delivery behavior.
    pub delivery: Delivery,
}

/// A destination and sampling mode offered by the tenant resolver.
#[derive(Clone, Debug)]
pub struct Offer {
    /// The destination and separate shadow login credential.
    pub backend: Option<Backend>,
    /// The proposed sampling mode.
    pub sampling: Sampling,
}

/// A resolver's immediate proposal or the result of optional shadow work.
#[derive(Clone, Debug)]
pub enum OfferSource {
    /// The proposal arrived with the live grant.
    Offered(Offer),
    /// A lookup is running independently of live authentication.
    Pending(tokio::sync::watch::Receiver<Option<Offer>>),
}

/// Resource limits and allowlists for traffic shadowing.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    /// Named shadow destinations.
    pub targets: BTreeMap<String, Target>,
    /// Rules keyed by authenticated tenant.
    pub tenants: BTreeMap<String, Rule>,
    /// Maximum concurrent shadow connections on the node.
    pub connections: usize,
    /// Maximum accepted units in memory across the node.
    pub queue: usize,
    /// Maximum byte size of one captured unit.
    pub unit_bytes: usize,
    /// Time budget for a shadow exchange.
    pub timeout: Duration,
    /// How long wait mode can delay a live response.
    pub wait_timeout: Duration,
    /// Node-local directory on a dedicated encrypted volume.
    pub spool: Option<PathBuf>,
    /// Maximum total bytes of journal data.
    pub spool_bytes: u64,
    /// Retention limit for queued work.
    pub retention: Duration,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            targets: BTreeMap::new(),
            tenants: BTreeMap::new(),
            connections: 8,
            queue: 32,
            unit_bytes: 1024 * 1024,
            timeout: Duration::from_secs(5),
            wait_timeout: Duration::from_millis(100),
            spool: None,
            spool_bytes: 64 * 1024 * 1024,
            retention: Duration::from_secs(3600),
        }
    }
}

impl Config {
    /// Checks limits and prevents a rule from naming an unapproved destination.
    pub fn validate(&self, live: &[crate::config::ServerConfig]) -> Result<(), ConfigError> {
        if self.connections == 0
            || self.queue == 0
            || self.queue > 65_536
            || self.unit_bytes == 0
            || self.unit_bytes > 64 * 1024 * 1024
            || self.timeout.is_zero()
            || self.wait_timeout.is_zero()
            || self.spool_bytes == 0
            || self.retention.is_zero()
        {
            return Err(invalid(
                "shadow",
                "limits and timeouts must be positive, with at most 65536 jobs and 64MiB per unit",
            ));
        }
        for (name, target) in &self.targets {
            let invalid_identity = [&target.database, &target.role]
                .into_iter()
                .any(|value| value.is_empty() || value.chars().any(char::is_control));
            if name.is_empty()
                || target.server.host().starts_with('/')
                || invalid_identity
                || live.iter().any(|entry| entry.server == target.server)
            {
                return Err(invalid(
                    &format!("shadow.targets.{name}"),
                    "invalid target or a live server",
                ));
            }
        }
        for (tenant, rule) in &self.tenants {
            let field = format!("shadow.tenants.{tenant}");
            if tenant.is_empty()
                || rule.percent > 100
                || rule.targets.is_empty()
                || (!rule.resolver && rule.targets.len() != 1)
            {
                return Err(invalid(
                    &field,
                    "choose approved targets and a percentage from 0 to 100",
                ));
            }
            if rule.delivery == Delivery::Durable
                && self.spool.as_ref().is_none_or(|path| !path.is_absolute())
            {
                return Err(invalid(
                    &field,
                    "durable delivery requires an absolute spool directory",
                ));
            }
            for name in &rule.targets {
                let target = self
                    .targets
                    .get(name)
                    .ok_or_else(|| invalid(&field, "unknown target"))?;
                if rule.writes != Writes::ReadOnly && !target.isolated {
                    return Err(invalid(
                        &field,
                        "write policies require isolated shadow targets",
                    ));
                }
                if (!rule.resolver || rule.delivery == Delivery::Durable)
                    && target.password_env.as_ref().is_none_or(String::is_empty)
                {
                    return Err(invalid(
                        &field,
                        "a configured target requires a password environment variable",
                    ));
                }
            }
        }
        Ok(())
    }
}

fn invalid(field: &str, reason: &str) -> ConfigError {
    ConfigError::Invalid {
        field: field.into(),
        reason: reason.into(),
    }
}
