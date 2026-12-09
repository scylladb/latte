use clap::builder::{ArgPredicate, PossibleValue};
use clap::{Parser, ValueEnum};
use scylla::routing::ShardAwarePortRange;
use serde::{Deserialize, Serialize};
use std::fmt::{Display, Formatter};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::str::FromStr;

#[derive(Parser, Debug, Serialize, Deserialize)]
pub struct DbConnectionConf {
    /// Number of connections per Cassandra node / Scylla shard.
    #[clap(
        short('c'),
        long("connections"),
        default_value = "1",
        value_name = "COUNT"
    )]
    pub count: NonZeroUsize,

    /// Cassandra user name
    #[clap(long, env("CASSANDRA_USER"), default_value = "")]
    pub user: String,

    /// Password to use if password authentication is required by the server
    #[serde(skip)] // Keep the password out of generated reports; defaults to empty when a report is read back.
    #[clap(long, env("CASSANDRA_PASSWORD"), default_value = "")]
    pub password: String,

    /// Enable SSL
    #[clap(long("ssl"))]
    pub ssl: bool,

    /// Path to the CA certificate file in PEM format
    #[clap(long("ssl-ca"), value_name = "PATH")]
    pub ssl_ca_cert_file: Option<PathBuf>,

    /// Path to the client SSL certificate file in PEM format
    #[clap(long("ssl-cert"), value_name = "PATH")]
    pub ssl_cert_file: Option<PathBuf>,

    /// Path to the client SSL private key file in PEM format
    #[clap(long("ssl-key"), value_name = "PATH")]
    pub ssl_key_file: Option<PathBuf>,

    /// Verify if the peer's certificate is trusted
    #[clap(long("ssl-peer-verification"))]
    pub ssl_peer_verification: bool,

    /// CQL query consistency level.
    /// 'SERIAL' and 'LOCAL_SERIAL' values are compatible only with SELECT statements
    /// and make Scylla use Paxos consensus algorithm
    #[clap(long("consistency"), required = false, default_value = "LOCAL_QUORUM")]
    pub consistency: Consistency,

    /// Serial consistency level for conditional (LWT) queries
    #[clap(
        long("serial-consistency"),
        required = false,
        default_value = "LOCAL_SERIAL"
    )]
    pub serial_consistency: SerialConsistency,

    /// Local port range for shard-aware connections, e.g. 1024..65535
    #[serde(default)]
    #[clap(long("shard-aware-port-range"), value_name = "LO..HI", default_value_t)]
    pub shard_aware_port_range: PortRange,

    /// Set SO_REUSEADDR on connection sockets
    #[serde(default)]
    #[clap(long("tcp-reuse-address"))]
    pub tcp_reuse_address: bool,

    /// How to choose the replica that gets a request.
    ///
    /// 'least-in-flight' takes 2 random replicas and sends the request to the one with fewer
    /// requests in flight, as the Java driver 4.x does. It needs 2 or more replicas.
    /// 'random' takes a random replica.
    ///
    /// With '--rack' the request goes to the replica in that rack. A rack has at most 1 replica
    /// of a key in a keyspace with tablets (ScyllaDB requires it to be RF-rack-valid), so there
    /// is nothing to compare. The default is then 'random', and 'least-in-flight' is rejected.
    // A report of a latte version without this option comes from a run with 'random'.
    #[serde(default = "ReplicaSelection::random")]
    #[clap(
        long("replica-selection"),
        value_enum,
        default_value_t,
        default_value_if("rack", ArgPredicate::IsPresent, "random"),
        value_name = "MODE"
    )]
    pub replica_selection: ReplicaSelection,
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Serialize, Deserialize, ValueEnum)]
pub enum ReplicaSelection {
    Random,
    #[default]
    LeastInFlight,
}

impl ReplicaSelection {
    fn random() -> Self {
        ReplicaSelection::Random
    }
}

impl Display for ReplicaSelection {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            ReplicaSelection::Random => "random",
            ReplicaSelection::LeastInFlight => "least-in-flight",
        })
    }
}

/// Inclusive local port range, written as `LO..HI`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PortRange {
    pub start: u16,
    pub end: u16,
}

/// The driver's own default, 'ShardAwarePortRange::EPHEMERAL_PORT_RANGE'.
impl Default for PortRange {
    fn default() -> Self {
        PortRange {
            start: 49152,
            end: 65535,
        }
    }
}

impl PortRange {
    const ALLOWED: &'static str = "expected 'LO..HI' with 1024 <= LO <= HI <= 65535";

    pub fn driver_range(&self) -> Result<ShardAwarePortRange, String> {
        ShardAwarePortRange::new(self.start..=self.end).map_err(|e| {
            format!(
                "Invalid shard-aware port range '{self}': {e}, {}",
                Self::ALLOWED
            )
        })
    }
}

impl Display for PortRange {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}..{}", self.start, self.end)
    }
}

impl FromStr for PortRange {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let (start, end) = s
            .split_once("..")
            .ok_or_else(|| format!("Invalid port range '{s}', {}", Self::ALLOWED))?;
        let start: u16 = start
            .trim()
            .parse()
            .map_err(|_| format!("Invalid start port '{start}' in '{s}', {}", Self::ALLOWED))?;
        let end: u16 = end
            .trim()
            .parse()
            .map_err(|_| format!("Invalid end port '{end}' in '{s}', {}", Self::ALLOWED))?;
        let range = PortRange { start, end };
        range.driver_range()?;
        Ok(range)
    }
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum Consistency {
    Any,
    One,
    Two,
    Three,
    Quorum,
    All,
    LocalOne,
    #[default]
    LocalQuorum,
    EachQuorum,
    // NOTE: 'Serial' and 'LocalSerial' values may be used in SELECT statements
    // to make them use Paxos consensus algorithm.
    Serial,
    LocalSerial,
}

impl Consistency {
    pub fn consistency(&self) -> scylla::frame::types::Consistency {
        match self {
            Self::Any => scylla::frame::types::Consistency::Any,
            Self::One => scylla::frame::types::Consistency::One,
            Self::Two => scylla::frame::types::Consistency::Two,
            Self::Three => scylla::frame::types::Consistency::Three,
            Self::Quorum => scylla::frame::types::Consistency::Quorum,
            Self::All => scylla::frame::types::Consistency::All,
            Self::LocalOne => scylla::frame::types::Consistency::LocalOne,
            Self::LocalQuorum => scylla::frame::types::Consistency::LocalQuorum,
            Self::EachQuorum => scylla::frame::types::Consistency::EachQuorum,
            Self::Serial => scylla::frame::types::Consistency::Serial,
            Self::LocalSerial => scylla::frame::types::Consistency::LocalSerial,
        }
    }
}

impl ValueEnum for Consistency {
    fn value_variants<'a>() -> &'a [Self] {
        &[
            Self::Any,
            Self::One,
            Self::Two,
            Self::Three,
            Self::Quorum,
            Self::All,
            Self::LocalOne,
            Self::LocalQuorum,
            Self::EachQuorum,
            Self::Serial,
            Self::LocalSerial,
        ]
    }

    fn from_str(s: &str, _ignore_case: bool) -> Result<Self, String> {
        match s.to_lowercase().as_str() {
            "any" => Ok(Self::Any),
            "one" | "1" => Ok(Self::One),
            "two" | "2" => Ok(Self::Two),
            "three" | "3" => Ok(Self::Three),
            "quorum" | "q" => Ok(Self::Quorum),
            "all" => Ok(Self::All),
            "local_one" | "localone" | "l1" => Ok(Self::LocalOne),
            "local_quorum" | "localquorum" | "lq" => Ok(Self::LocalQuorum),
            "each_quorum" | "eachquorum" | "eq" => Ok(Self::EachQuorum),
            "serial" | "s" => Ok(Self::Serial),
            "local_serial" | "localserial" | "ls" => Ok(Self::LocalSerial),
            s => Err(format!("Unknown consistency level {s}")),
        }
    }

    fn to_possible_value(&self) -> Option<PossibleValue> {
        match self {
            Self::Any => Some(PossibleValue::new("ANY")),
            Self::One => Some(PossibleValue::new("ONE")),
            Self::Two => Some(PossibleValue::new("TWO")),
            Self::Three => Some(PossibleValue::new("THREE")),
            Self::Quorum => Some(PossibleValue::new("QUORUM")),
            Self::All => Some(PossibleValue::new("ALL")),
            Self::LocalOne => Some(PossibleValue::new("LOCAL_ONE")),
            Self::LocalQuorum => Some(PossibleValue::new("LOCAL_QUORUM")),
            Self::EachQuorum => Some(PossibleValue::new("EACH_QUORUM")),
            Self::Serial => Some(PossibleValue::new("SERIAL")),
            Self::LocalSerial => Some(PossibleValue::new("LOCAL_SERIAL")),
        }
    }
}

#[derive(Clone, Copy, Default, Debug, Eq, PartialEq, Serialize, Deserialize)]
pub enum SerialConsistency {
    Serial,
    #[default]
    LocalSerial,
}

impl SerialConsistency {
    pub fn serial_consistency(&self) -> scylla::frame::types::SerialConsistency {
        match self {
            Self::Serial => scylla::frame::types::SerialConsistency::Serial,
            Self::LocalSerial => scylla::frame::types::SerialConsistency::LocalSerial,
        }
    }
}

impl ValueEnum for SerialConsistency {
    fn value_variants<'a>() -> &'a [Self] {
        &[Self::Serial, Self::LocalSerial]
    }

    fn from_str(s: &str, _ignore_case: bool) -> Result<Self, String> {
        match s.to_lowercase().as_str() {
            "serial" | "s" => Ok(Self::Serial),
            "local_serial" | "localserial" | "ls" => Ok(Self::LocalSerial),
            s => Err(format!("Unknown serial consistency level {s}")),
        }
    }

    fn to_possible_value(&self) -> Option<PossibleValue> {
        match self {
            Self::Serial => Some(PossibleValue::new("SERIAL")),
            Self::LocalSerial => Some(PossibleValue::new("LOCAL_SERIAL")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deserialize_without_password_field() {
        // Simulates reading a report that was generated with skip_serializing/skip:
        // the password field is absent from JSON.
        let json = r#"{
            "count": 1,
            "user": "",
            "ssl": false,
            "ssl_peer_verification": false,
            "consistency": "LocalQuorum",
            "serial_consistency": "LocalSerial"
        }"#;
        let conf: DbConnectionConf = serde_json::from_str(json).unwrap();
        assert_eq!(conf.password, "");
    }

    #[test]
    fn deserialize_with_password_field_ignores_it() {
        // Backwards compatibility: if an older report somehow contains the password field,
        // deserialization should still succeed (serde(skip) ignores unknown/skipped fields
        // when deny_unknown_fields is not set).
        let json = r#"{
            "count": 1,
            "user": "",
            "password": "secret123",
            "ssl": false,
            "ssl_peer_verification": false,
            "consistency": "LocalQuorum",
            "serial_consistency": "LocalSerial"
        }"#;
        let conf: DbConnectionConf = serde_json::from_str(json).unwrap();
        // serde(skip) means the field is always defaulted, even if present in input
        assert_eq!(conf.password, "");
    }

    #[test]
    fn deserialize_without_port_range_fields() {
        // Reports written before the options existed have neither field.
        let json = r#"{
            "count": 1,
            "user": "",
            "ssl": false,
            "ssl_peer_verification": false,
            "consistency": "LocalQuorum",
            "serial_consistency": "LocalSerial"
        }"#;
        let conf: DbConnectionConf = serde_json::from_str(json).unwrap();
        assert_eq!(conf.shard_aware_port_range, PortRange::default());
        assert!(!conf.tcp_reuse_address);
    }

    #[test]
    fn port_range_default_is_the_driver_default() {
        assert_eq!("49152..65535", PortRange::default().to_string());
        assert_eq!(
            format!("{:?}", PortRange::default().driver_range().unwrap()),
            format!("{:?}", ShardAwarePortRange::EPHEMERAL_PORT_RANGE)
        );
    }

    #[test]
    fn port_range_parses_inclusive_bounds() {
        let range: PortRange = "1024..65535".parse().unwrap();
        assert_eq!(
            PortRange {
                start: 1024,
                end: 65535
            },
            range
        );
        assert_eq!("1024..65535", range.to_string());
        assert_eq!(
            format!("{:?}", range.driver_range().unwrap()),
            format!("{:?}", ShardAwarePortRange::new(1024..=65535).unwrap())
        );
    }

    #[test]
    fn port_range_rejects_bad_input() {
        // Below the driver's 1024 floor, empty, wrong separator, out of u16, missing end.
        for bad in [
            "100..200",
            "65535..1024",
            "1024-65535",
            "1024..70000",
            "1024",
            "",
        ] {
            let err = bad
                .parse::<PortRange>()
                .expect_err(&format!("expected {bad:?} to be rejected"));
            assert!(
                err.contains("1024 <= LO <= HI <= 65535"),
                "error for {bad:?} does not state the allowed range: {err}"
            );
        }
    }
}
