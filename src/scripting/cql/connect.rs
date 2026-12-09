use super::cass_error::{CassError, CassErrorKind};
use super::config::ReplicaSelection;
use super::context::Context;
use super::load_balancing::LeastInFlightPolicy;
use crate::config::ConnectionConf;
use crate::version::get_version_info;
use openssl::ssl::{SslContextBuilder, SslFiletype, SslMethod, SslVerifyMode};
use scylla::client::session::{OpenSsl010Config, TlsContext};
use scylla::client::{PoolSize, SelfIdentity};
use scylla::policies::load_balancing::DefaultPolicy;

use scylla::client::execution_profile::ExecutionProfile;
use scylla::client::session_builder::SessionBuilder;
use std::sync::Arc;

fn tls_context(conf: &&ConnectionConf) -> Result<Option<TlsContext>, Box<CassError>> {
    if conf.db.ssl {
        let mut ssl = SslContextBuilder::new(SslMethod::tls())?;
        if let Some(path) = &conf.db.ssl_ca_cert_file {
            ssl.set_ca_file(path)?;
        }
        if let Some(path) = &conf.db.ssl_cert_file {
            ssl.set_certificate_file(path, SslFiletype::PEM)?;
        }
        if let Some(path) = &conf.db.ssl_key_file {
            ssl.set_private_key_file(path, SslFiletype::PEM)?;
        }
        if conf.db.ssl_peer_verification {
            ssl.set_verify(SslVerifyMode::PEER);
        }
        // NOTE: `TlsContext::from(ssl.build())` silently resolves to the deprecated `OpenSsl010`
        //       and it cannot bank TLS tickets.
        //       So, use the 'TlsContext::OpenSsl010Config(...)' one with `from_dangerous_builder`
        //       which passes the raw context above.
        //       The `::new` needs an `SslConnectorBuilder` and would layer its own defaults
        //       (system trust store, cipher list, `set_verify(PEER)`) on top of ours.
        Ok(Some(TlsContext::OpenSsl010Config(
            OpenSsl010Config::from_dangerous_builder(ssl),
        )))
    } else {
        Ok(None)
    }
}

/// Configures connection to Cassandra.
/// The 'client_id' is advertised to the server to tell concurrent latte calls apart.
pub async fn connect(conf: &ConnectionConf, client_id: &str) -> Result<Context, CassError> {
    let mut policy_builder = DefaultPolicy::builder().token_aware(true);
    let mut datacenter: String = "".to_string();
    let mut rack: String = "".to_string();
    if let Some(dc) = &conf.datacenter {
        if let Some(current_rack) = &conf.rack {
            policy_builder = policy_builder
                .prefer_datacenter_and_rack(dc.to_owned(), current_rack.to_owned())
                .permit_dc_failover(true);
            rack = current_rack.clone();
        } else {
            policy_builder = policy_builder
                .prefer_datacenter(dc.to_owned())
                .permit_dc_failover(true);
        }
        datacenter = dc.clone();
    } else if let Some(_rack) = &conf.rack {
        panic!("Datacenter must also be defined when rack is defined");
    }
    let profile = ExecutionProfile::builder()
        .consistency(conf.db.consistency.consistency())
        .serial_consistency(Some(conf.db.serial_consistency.serial_consistency()))
        .load_balancing_policy(match conf.db.replica_selection {
            ReplicaSelection::Random => policy_builder.build(),
            ReplicaSelection::LeastInFlight => Arc::new(LeastInFlightPolicy::new(
                policy_builder.build(),
                conf.datacenter.clone(),
            )),
        })
        .request_timeout(Some(conf.request_timeout))
        .build();

    let mut session_builder = SessionBuilder::new()
        .known_nodes(&conf.addresses)
        .pool_size(PoolSize::PerShard(conf.db.count))
        .user(&conf.db.user, &conf.db.password)
        .tls_context(tls_context(&conf)?)
        // Makes latte runs tellable apart from any other client in 'system.clients'.
        // The name stays constant to find all latte clients, while 'client_id' separates
        // concurrent latte calls from each other. See the 'connect' callers for its source.
        .custom_identity(
            SelfIdentity::new()
                .with_application_name("latte")
                .with_application_version(get_version_info().latte_version)
                .with_client_id(client_id.to_string()),
        )
        .default_execution_profile_handle(profile.into_handle());
    let port_range = conf
        .db
        .shard_aware_port_range
        .driver_range()
        .map_err(|e| CassError(CassErrorKind::Error(e)))?;
    session_builder = session_builder.shard_aware_local_port_range(port_range);
    if conf.db.tcp_reuse_address {
        session_builder = session_builder.tcp_reuse_address(true);
    }
    let scylla_session = session_builder
        .build()
        .await
        .map_err(|e| CassError(CassErrorKind::FailedToConnect(conf.addresses.clone(), e)))?;
    Ok(Context::new(
        Some(scylla_session),
        conf.page_size.get() as u64,
        datacenter,
        rack,
        conf.retry_number,
        conf.retry_interval,
        conf.validation_strategy,
    )
    .with_in_flight_tracking(conf.db.replica_selection == ReplicaSelection::LeastInFlight))
}
