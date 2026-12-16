//! Self-registration of this node to a conductor: register on start, send
//! heartbeats, and unregister on shutdown.

pub mod config;
#[cfg(any(test, feature = "test-utils"))]
pub mod testing;

use crate::proto::jobworkerp_outbound::registry::v1::node_registration_service_client::NodeRegistrationServiceClient;
use crate::proto::jobworkerp_outbound::registry::v1::{
    NodeHeartbeatRequest, NodeKind, RegisterNodeRequest, UnregisterNodeRequest,
};
use crate::shutdown::unless_shutdown;
use anyhow::{Context, Result};
use config::NodeRegistrationConfig;
use proto::jobworkerp::data::StorageType;
use std::time::Duration;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use tonic::transport::{Channel, ClientTlsConfig, Endpoint};

/// How long one call to the conductor may take.
const CALL_TIMEOUT: Duration = Duration::from_secs(10);
/// Shutdown waits this long at most for the conductor to take the unregister.
const UNREGISTER_TIMEOUT: Duration = Duration::from_secs(3);
/// A conductor asking for rarer heartbeats than this is taken as a mistake;
/// the node would otherwise look silent for hours.
const MAX_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(3600);

fn heartbeat_interval_of(seconds: u32, min: Duration) -> Duration {
    Duration::from_secs(u64::from(seconds))
        .max(min)
        .min(MAX_HEARTBEAT_INTERVAL)
}

/// Pacing of the calls to the conductor.
#[derive(Debug, Clone, Copy)]
pub struct RegistrationTimings {
    /// Delays between failed registration attempts are doubled from
    /// `retry_initial` up to `retry_max`, so a conductor that is down is not
    /// flooded but is found soon after it comes back.
    pub retry_initial: Duration,
    pub retry_max: Duration,
    /// Heartbeats are never sent more often than this, whatever the
    /// conductor asks for, so a misconfigured conductor cannot make the node
    /// call it in a busy loop.
    pub min_heartbeat_interval: Duration,
}

impl Default for RegistrationTimings {
    fn default() -> Self {
        Self {
            retry_initial: Duration::from_secs(1),
            retry_max: Duration::from_secs(60),
            min_heartbeat_interval: Duration::from_secs(1),
        }
    }
}

pub struct NodeRegistrar {
    task: JoinHandle<()>,
}

impl NodeRegistrar {
    /// Starts registering when `CONDUCTOR_URL` is set. Misconfiguration is
    /// logged and leaves the node running unregistered: a node that serves
    /// jobs is more useful than one that refuses to start.
    pub fn spawn_from_env(
        storage_type: StorageType,
        shutdown: watch::Receiver<bool>,
    ) -> Option<Self> {
        let kind = match storage_type {
            StorageType::Standalone => NodeKind::Standalone,
            StorageType::Scalable => NodeKind::Scalable,
        };
        let config = match NodeRegistrationConfig::from_env(kind) {
            Ok(Some(config)) => config,
            Ok(None) => return None,
            Err(e) => {
                tracing::error!("not registering with the conductor: {e:#}");
                return None;
            }
        };
        Self::spawn(config, RegistrationTimings::default(), shutdown)
            .inspect_err(|e| tracing::error!("not registering with the conductor: {e:#}"))
            .ok()
    }

    pub fn spawn(
        config: NodeRegistrationConfig,
        timings: RegistrationTimings,
        shutdown: watch::Receiver<bool>,
    ) -> Result<Self> {
        let channel = lazy_channel(&config.conductor_url)?;
        let session = Session {
            client: NodeRegistrationServiceClient::new(channel),
            registrar_id: format!("{:016x}", rand::random::<u64>()),
            config,
        };
        Ok(Self {
            task: tokio::spawn(session.run(timings, shutdown)),
        })
    }

    /// Waits until the registrar has stopped, which includes sending the
    /// unregister after shutdown was signalled.
    pub async fn join(self) {
        if let Err(e) = self.task.await {
            tracing::error!("the conductor registration task failed: {e}");
        }
    }

    pub fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

/// Connects on first use, so a conductor that is down at start-up delays
/// registration instead of failing it.
fn lazy_channel(url: &str) -> Result<Channel> {
    let endpoint = Endpoint::from_shared(url.to_string())
        .with_context(|| format!("invalid conductor URL {url}"))?
        .connect_timeout(CALL_TIMEOUT)
        .timeout(CALL_TIMEOUT);
    let endpoint = if url.starts_with("https://") {
        endpoint
            .tls_config(ClientTlsConfig::new().with_enabled_roots())
            .context("cannot set up TLS for the conductor")?
    } else {
        endpoint
    };
    Ok(endpoint.connect_lazy())
}

struct Session {
    client: NodeRegistrationServiceClient<Channel>,
    registrar_id: String,
    config: NodeRegistrationConfig,
}

impl Session {
    async fn run(mut self, timings: RegistrationTimings, mut shutdown: watch::Receiver<bool>) {
        // True once the conductor may know this registrar, including while a
        // registration that shutdown cut short may already have been taken.
        let mut known = false;
        let mut registered = false;
        let mut heartbeat_interval = timings.retry_max;
        let mut backoff = timings.retry_initial;
        let mut wait = Duration::ZERO;
        loop {
            if unless_shutdown(&mut shutdown, tokio::time::sleep(wait))
                .await
                .is_none()
            {
                break;
            }
            // A call to a conductor that does not answer must not hold up
            // shutdown, so every call races the shutdown signal.
            if registered {
                let request = self.heartbeat_request();
                let heartbeat = self.client.heartbeat(request);
                let Some(result) = unless_shutdown(&mut shutdown, heartbeat).await else {
                    break;
                };
                match result {
                    Ok(response) if response.get_ref().registered => wait = heartbeat_interval,
                    Ok(_) => {
                        tracing::warn!(
                            "the conductor no longer knows this node; registering again"
                        );
                        registered = false;
                        wait = Duration::ZERO;
                    }
                    Err(status) if is_rejected_token(&status) => {
                        self.give_up(&status);
                        return;
                    }
                    Err(status) => {
                        tracing::warn!("heartbeat to the conductor failed: {status}");
                        wait = heartbeat_interval;
                    }
                }
            } else {
                let request = self.register_request();
                let register = self.client.register(request);
                let Some(result) = unless_shutdown(&mut shutdown, register).await else {
                    known = true;
                    break;
                };
                match result {
                    Ok(response) => {
                        heartbeat_interval = heartbeat_interval_of(
                            response.get_ref().heartbeat_interval_sec,
                            timings.min_heartbeat_interval,
                        );
                        tracing::info!(
                            "registered with the conductor at {} as {} ({})",
                            self.config.conductor_url,
                            self.config.node_name,
                            self.config.node_url
                        );
                        known = true;
                        registered = true;
                        backoff = timings.retry_initial;
                        wait = heartbeat_interval;
                    }
                    Err(status) if is_rejected_token(&status) => {
                        self.give_up(&status);
                        return;
                    }
                    Err(status) => {
                        tracing::warn!(
                            "cannot register with the conductor at {}; retrying in {backoff:?}: {status}",
                            self.config.conductor_url
                        );
                        wait = backoff;
                        backoff = (backoff * 2).min(timings.retry_max);
                    }
                }
            }
        }
        if known {
            self.unregister().await;
        }
    }

    fn give_up(&self, status: &tonic::Status) {
        tracing::error!(
            "the conductor at {} rejected the join token; not registering: {status}",
            self.config.conductor_url
        );
    }

    async fn unregister(&mut self) {
        let request = UnregisterNodeRequest {
            name: self.config.node_name.clone(),
            registrar_id: self.registrar_id.clone(),
            join_token: self.config.join_token.clone(),
        };
        match tokio::time::timeout(UNREGISTER_TIMEOUT, self.client.unregister(request)).await {
            Ok(Ok(_)) => tracing::info!("unregistered from the conductor"),
            Ok(Err(status)) => tracing::warn!("unregistering from the conductor failed: {status}"),
            Err(_) => tracing::warn!(
                "the conductor did not take the unregister within {UNREGISTER_TIMEOUT:?}"
            ),
        }
    }

    fn register_request(&self) -> RegisterNodeRequest {
        RegisterNodeRequest {
            name: self.config.node_name.clone(),
            url: self.config.node_url.clone(),
            kind: self.config.kind as i32,
            version: env!("CARGO_PKG_VERSION").to_string(),
            description: self.config.description.clone(),
            registrar_id: self.registrar_id.clone(),
            join_token: self.config.join_token.clone(),
        }
    }

    fn heartbeat_request(&self) -> NodeHeartbeatRequest {
        NodeHeartbeatRequest {
            name: self.config.node_name.clone(),
            registrar_id: self.registrar_id.clone(),
            join_token: self.config.join_token.clone(),
        }
    }
}

/// A wrong token stays wrong; retrying would only repeat the rejection.
fn is_rejected_token(status: &tonic::Status) -> bool {
    status.code() == tonic::Code::Unauthenticated
}

#[cfg(test)]
mod tests {
    use super::testing::{Call, Recorder, serve, start};
    use super::*;
    use std::net::SocketAddr;
    use tokio::net::TcpListener;

    fn config(addr: SocketAddr) -> NodeRegistrationConfig {
        NodeRegistrationConfig {
            conductor_url: format!("http://{addr}"),
            join_token: "secret".to_string(),
            node_name: "host-a".to_string(),
            node_url: "http://192.168.1.10:9000".to_string(),
            description: Some("test node".to_string()),
            kind: NodeKind::Standalone,
        }
    }

    const FAST: RegistrationTimings = RegistrationTimings {
        retry_initial: Duration::from_millis(50),
        retry_max: Duration::from_millis(200),
        min_heartbeat_interval: Duration::from_millis(50),
    };

    async fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        tokio::time::timeout(Duration::from_secs(10), async {
            while !done() {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("timed out waiting for {what}"));
    }

    #[test]
    fn the_node_does_not_publish_the_contract_it_only_calls() {
        let served = String::from_utf8_lossy(crate::proto::FILE_DESCRIPTOR_SET);
        assert!(served.contains("WorkerInstanceService"));
        assert!(served.contains("PluginService"));
        assert!(!served.contains("NodeRegistrationService"));
    }

    #[tokio::test]
    async fn a_node_registers_sends_heartbeats_and_unregisters_on_shutdown() {
        let recorder = Recorder::default();
        let addr = start(recorder.clone()).await;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let registrar = NodeRegistrar::spawn(config(addr), FAST, shutdown_rx).unwrap();

        wait_until("a heartbeat", || {
            recorder.count(|c| matches!(c, Call::Heartbeat(_))) > 0
        })
        .await;
        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), registrar.join())
            .await
            .expect("the registrar stops after shutdown");

        let calls = recorder.calls();
        let Call::Register(register) = &calls[0] else {
            panic!("{calls:?}");
        };
        assert_eq!(register.name, "host-a");
        assert_eq!(register.url, "http://192.168.1.10:9000");
        assert_eq!(register.kind, NodeKind::Standalone as i32);
        assert_eq!(register.version, env!("CARGO_PKG_VERSION"));
        assert_eq!(register.description.as_deref(), Some("test node"));
        assert_eq!(register.join_token, "secret");
        assert!(!register.registrar_id.is_empty());
        let Some(Call::Unregister(unregister)) = calls.last() else {
            panic!("{calls:?}");
        };
        assert_eq!(unregister.registrar_id, register.registrar_id);
        assert_eq!(unregister.name, "host-a");
        for call in &calls {
            if let Call::Heartbeat(heartbeat) = call {
                assert_eq!(heartbeat.registrar_id, register.registrar_id);
            }
        }
    }

    #[tokio::test]
    async fn shutdown_cuts_a_hanging_registration_short_and_still_unregisters() {
        let recorder = Recorder::delaying_register(Duration::from_secs(60));
        let addr = start(recorder.clone()).await;
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let registrar = NodeRegistrar::spawn(config(addr), FAST, shutdown_rx).unwrap();
        wait_until("a registration in flight", || {
            recorder.count(|c| matches!(c, Call::Register(_))) > 0
        })
        .await;

        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), registrar.join())
            .await
            .expect("shutdown does not wait for the registration to answer");
        // The conductor may have taken the registration before the answer
        // was cut off, so it is withdrawn.
        assert!(
            matches!(recorder.calls().last(), Some(Call::Unregister(_))),
            "{:?}",
            recorder.calls()
        );
    }

    #[test]
    fn the_heartbeat_interval_the_conductor_asks_for_is_bounded() {
        let min = Duration::from_secs(1);
        assert_eq!(heartbeat_interval_of(0, min), min);
        assert_eq!(heartbeat_interval_of(1, min), min);
        assert_eq!(heartbeat_interval_of(30, min), Duration::from_secs(30));
        assert_eq!(heartbeat_interval_of(u32::MAX, min), MAX_HEARTBEAT_INTERVAL);
        let short = Duration::from_millis(50);
        assert_eq!(heartbeat_interval_of(0, short), short);
    }

    #[tokio::test]
    async fn a_node_registers_once_the_conductor_comes_up() {
        let addr = SocketAddr::from(([127, 0, 0, 1], jobworkerp_base::test_process::free_port()));
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let _registrar = NodeRegistrar::spawn(config(addr), FAST, shutdown_rx).unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;

        let recorder = Recorder::default();
        serve(recorder.clone(), TcpListener::bind(addr).await.unwrap());
        wait_until("a registration", || {
            recorder.count(|c| matches!(c, Call::Register(_))) > 0
        })
        .await;
    }

    #[tokio::test]
    async fn a_rejected_join_token_stops_the_registrar() {
        let recorder = Recorder::rejecting_token();
        let addr = start(recorder.clone()).await;
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let registrar = NodeRegistrar::spawn(config(addr), FAST, shutdown_rx).unwrap();

        wait_until("the registrar to stop", || registrar.is_finished()).await;
        assert_eq!(recorder.calls().len(), 1, "{:?}", recorder.calls());
    }

    #[tokio::test]
    async fn a_node_the_conductor_forgot_registers_again() {
        let recorder = Recorder::forgetting_once();
        let addr = start(recorder.clone()).await;
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let _registrar = NodeRegistrar::spawn(config(addr), FAST, shutdown_rx).unwrap();

        wait_until("a second registration", || {
            recorder.count(|c| matches!(c, Call::Register(_))) == 2
        })
        .await;
    }
}
