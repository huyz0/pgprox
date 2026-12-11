use std::collections::BTreeMap;
use std::path::PathBuf;

use pgprox_core::config::ConfigError;
use pgprox_core::shadow::{self, Delivery, Rule, Sampling, Target, Writes};
use serde::Deserialize;

#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Document {
    targets: BTreeMap<String, TargetDocument>,
    tenants: BTreeMap<String, RuleDocument>,
    connections: Option<usize>,
    queue: Option<usize>,
    unit_bytes: Option<String>,
    timeout: Option<String>,
    wait_timeout: Option<String>,
    spool: Option<PathBuf>,
    spool_bytes: Option<String>,
    retention: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct TargetDocument {
    server: String,
    database: String,
    role: String,
    password_env: Option<String>,
    #[serde(default)]
    isolated: bool,
    #[serde(default = "verified")]
    tls: bool,
}

const fn verified() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct RuleDocument {
    targets: Vec<String>,
    #[serde(default)]
    resolver: bool,
    database: Option<String>,
    role: Option<String>,
    application: Option<String>,
    percent: u8,
    #[serde(default)]
    client_opt_in: bool,
    sampling: Option<SamplingDocument>,
    writes: Option<WritesDocument>,
    delivery: Option<DeliveryDocument>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SamplingDocument {
    Session,
    Transaction,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WritesDocument {
    ReadOnly,
    Commit,
    Rollback,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum DeliveryDocument {
    BestEffort,
    Durable,
    Wait,
}

impl Document {
    pub(crate) fn normalize(self) -> Result<shadow::Config, ConfigError> {
        use crate::document::{optional_duration, optional_size, parse_server};

        let defaults = shadow::Config::default();
        let targets = self
            .targets
            .into_iter()
            .map(|(name, target)| {
                Ok((
                    name,
                    Target {
                        server: parse_server(&target.server)?,
                        database: target.database,
                        role: target.role,
                        password_env: target.password_env,
                        isolated: target.isolated,
                        tls: target.tls,
                    },
                ))
            })
            .collect::<Result<_, ConfigError>>()?;
        Ok(shadow::Config {
            targets,
            tenants: self
                .tenants
                .into_iter()
                .map(|(name, rule)| (name, rule.into()))
                .collect(),
            connections: self.connections.unwrap_or(defaults.connections),
            queue: self.queue.unwrap_or(defaults.queue),
            unit_bytes: optional_size(self.unit_bytes.as_deref(), "shadow.unit_bytes")?
                .unwrap_or(defaults.unit_bytes),
            timeout: optional_duration(self.timeout.as_deref(), "shadow.timeout")?
                .unwrap_or(defaults.timeout),
            wait_timeout: optional_duration(self.wait_timeout.as_deref(), "shadow.wait_timeout")?
                .unwrap_or(defaults.wait_timeout),
            spool: self.spool,
            spool_bytes: optional_size(self.spool_bytes.as_deref(), "shadow.spool_bytes")?
                .map_or(defaults.spool_bytes, |size| size as u64),
            retention: optional_duration(self.retention.as_deref(), "shadow.retention")?
                .unwrap_or(defaults.retention),
        })
    }
}

impl From<RuleDocument> for Rule {
    fn from(rule: RuleDocument) -> Self {
        Self {
            targets: rule.targets,
            resolver: rule.resolver,
            database: rule.database,
            role: rule.role,
            application: rule.application,
            percent: rule.percent,
            client_opt_in: rule.client_opt_in,
            sampling: match rule.sampling {
                Some(SamplingDocument::Transaction) => Sampling::Transaction,
                Some(SamplingDocument::Session) | None => Sampling::Session,
            },
            writes: match rule.writes {
                Some(WritesDocument::Commit) => Writes::Commit,
                Some(WritesDocument::Rollback) => Writes::Rollback,
                Some(WritesDocument::ReadOnly) | None => Writes::ReadOnly,
            },
            delivery: match rule.delivery {
                Some(DeliveryDocument::Durable) => Delivery::Durable,
                Some(DeliveryDocument::Wait) => Delivery::Wait,
                Some(DeliveryDocument::BestEffort) | None => Delivery::BestEffort,
            },
        }
    }
}
