//! Agent Server inside the all-in-one process, started when AGENT_SERVER_ENABLED is set.
//!
//! It reads the same settings as the standalone `agent-server` binary. Without
//! `AGENT_SERVER_GRPC_ENDPOINT` it connects to this process's own gRPC server, with this
//! process's `AUTH_TOKEN` unless `AGENT_SERVER_GRPC_AUTH_TOKEN` is set.

use agent_server::config::{AgentServerConfig, REDIS_POOL_SETTINGS, process_environment};
use agent_server::server::{bind_listener, connect_jobworkerp_rpc, serve};
use anyhow::{Context, Result, anyhow, bail};
use command_utils::util::shutdown::ShutdownLock;
use grpc_front::shutdown::{unless_shutdown, wait_for_shutdown};
use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::sync::watch;

const ENABLED: &str = "AGENT_SERVER_ENABLED";
/// The gRPC server of this process starts alongside Agent Server, so the first connections may
/// be refused.
const GRPC_START_TIMEOUT: Duration = Duration::from_secs(30);
const GRPC_RETRY_INTERVAL: Duration = Duration::from_millis(100);

/// Agent Server with its settings checked and its address bound, not yet serving.
pub struct EmbeddedAgentServer {
    config: AgentServerConfig,
    listener: TcpListener,
}

impl EmbeddedAgentServer {
    /// `None` when Agent Server is not enabled. An invalid setting or an address in use is an
    /// error, so the process stops before its other services start.
    pub async fn prepare_from_env(grpc_addr: SocketAddr) -> Result<Option<Self>> {
        let environment = process_environment();
        if !enabled(environment.get(ENABLED).map(String::as_str))? {
            return Ok(None);
        }
        let config = AgentServerConfig::parse(&embedded_environment(environment, grpc_addr))
            .map_err(|error| anyhow!("invalid Agent Server configuration: {error}"))?;
        let listener = bind_listener(&config)
            .await
            .context("Agent Server could not start")?;
        Ok(Some(Self { config, listener }))
    }

    /// Serves until `shutdown`.
    pub async fn run(self, lock: ShutdownLock, shutdown: watch::Receiver<bool>) -> Result<()> {
        let result = self.serve(shutdown).await;
        lock.unlock();
        result
    }

    async fn serve(self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        let Self { config, listener } = self;
        let mut last_error = None;
        // The deadline covers each connect too: one to an endpoint that drops packets would
        // otherwise wait for the OS timeout.
        let connect = tokio::time::timeout(GRPC_START_TIMEOUT, async {
            loop {
                match connect_jobworkerp_rpc(
                    config.grpc_endpoint.clone(),
                    config.grpc_auth_token.clone(),
                )
                .await
                {
                    Ok(rpc) => return rpc,
                    Err(error) => last_error = Some(error),
                }
                tokio::time::sleep(GRPC_RETRY_INTERVAL).await;
            }
        });
        let Some(connected) = unless_shutdown(&mut shutdown, connect).await else {
            return Ok(());
        };
        let rpc = connected
            .map_err(|_| last_error.map_or_else(|| anyhow!("timed out"), anyhow::Error::from))
            .context("Agent Server could not connect to the jobworkerp gRPC server")?;
        serve(config, rpc, listener, async move {
            wait_for_shutdown(&mut shutdown).await;
        })
        .await
        .context("Agent Server stopped")
    }
}

/// Unlike the other switches of the all-in-one, an unknown value is refused: a typo must not
/// leave the chat API silently off.
fn enabled(value: Option<&str>) -> Result<bool> {
    match value
        .map(|value| value.trim().to_ascii_lowercase())
        .as_deref()
    {
        None | Some("" | "false" | "0") => Ok(false),
        Some("true" | "1") => Ok(true),
        Some(_) => bail!("{ENABLED} must be true or false"),
    }
}

/// The Agent Server settings of this process, with the defaults that point it at the own gRPC
/// server.
fn embedded_environment(
    mut environment: HashMap<String, String>,
    grpc_addr: SocketAddr,
) -> HashMap<String, String> {
    // The own token only goes to the own server: an endpoint set explicitly may be another
    // server, which must not learn it.
    if !environment.contains_key("AGENT_SERVER_GRPC_ENDPOINT") {
        environment.insert(
            "AGENT_SERVER_GRPC_ENDPOINT".to_owned(),
            format!("http://{}", connectable(grpc_addr)),
        );
        if let Some(token) = environment
            .get(jobworkerp_base::AUTH_TOKEN_ENV_KEY)
            .cloned()
        {
            environment
                .entry("AGENT_SERVER_GRPC_AUTH_TOKEN".to_owned())
                .or_insert(token);
        }
    }
    // Agent Server refuses these, but here they are meant for the rest of the process.
    for key in REDIS_POOL_SETTINGS {
        environment.remove(key);
    }
    environment
}

/// The address to connect to a server listening on `addr`: a wildcard address is reached through
/// the loopback address of its family.
fn connectable(addr: SocketAddr) -> SocketAddr {
    let ip = match addr.ip() {
        IpAddr::V4(ip) if ip.is_unspecified() => IpAddr::V4(Ipv4Addr::LOCALHOST),
        IpAddr::V6(ip) if ip.is_unspecified() => IpAddr::V6(Ipv6Addr::LOCALHOST),
        ip => ip,
    };
    SocketAddr::new(ip, addr.port())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn environment(pairs: &[(&str, &str)]) -> HashMap<String, String> {
        pairs
            .iter()
            .map(|(key, value)| (key.to_string(), value.to_string()))
            .collect()
    }

    fn endpoint_for(grpc_addr: &str) -> String {
        embedded_environment(HashMap::new(), grpc_addr.parse().unwrap())
            ["AGENT_SERVER_GRPC_ENDPOINT"]
            .clone()
    }

    #[test]
    fn the_default_endpoint_is_the_own_grpc_server() {
        assert_eq!(endpoint_for("0.0.0.0:9000"), "http://127.0.0.1:9000");
        assert_eq!(endpoint_for("[::]:9000"), "http://[::1]:9000");
        assert_eq!(endpoint_for("192.0.2.5:9010"), "http://192.0.2.5:9010");
    }

    #[test]
    fn explicit_settings_are_kept() {
        let explicit = embedded_environment(
            environment(&[
                ("AGENT_SERVER_GRPC_ENDPOINT", "http://jobworkerp:9000"),
                ("AGENT_SERVER_GRPC_AUTH_TOKEN", "agent"),
                ("AUTH_TOKEN", "front"),
            ]),
            "0.0.0.0:9000".parse().unwrap(),
        );
        assert_eq!(
            explicit["AGENT_SERVER_GRPC_ENDPOINT"],
            "http://jobworkerp:9000"
        );
        assert_eq!(explicit["AGENT_SERVER_GRPC_AUTH_TOKEN"], "agent");
    }

    #[test]
    fn the_own_auth_token_is_the_default_grpc_token() {
        let with_token = embedded_environment(
            environment(&[("AUTH_TOKEN", "front")]),
            "127.0.0.1:9000".parse().unwrap(),
        );
        assert_eq!(with_token["AGENT_SERVER_GRPC_AUTH_TOKEN"], "front");
        let without = embedded_environment(HashMap::new(), "127.0.0.1:9000".parse().unwrap());
        assert!(!without.contains_key("AGENT_SERVER_GRPC_AUTH_TOKEN"));
    }

    #[test]
    fn the_own_auth_token_is_not_sent_to_an_explicit_endpoint() {
        let settings = embedded_environment(
            environment(&[
                ("AGENT_SERVER_GRPC_ENDPOINT", "http://other:9000"),
                ("AUTH_TOKEN", "front"),
            ]),
            "127.0.0.1:9000".parse().unwrap(),
        );
        assert!(!settings.contains_key("AGENT_SERVER_GRPC_AUTH_TOKEN"));
    }

    #[test]
    fn the_redis_pool_settings_of_jobworkerp_do_not_reach_agent_server() {
        let settings = embedded_environment(
            environment(&[("REDIS_POOL_SIZE", "20"), ("REDIS_URL", "redis://r:6379")]),
            "127.0.0.1:9000".parse().unwrap(),
        );
        assert!(!settings.contains_key("REDIS_POOL_SIZE"));
        assert_eq!(settings["REDIS_URL"], "redis://r:6379");
    }

    #[test]
    fn only_known_values_switch_agent_server() {
        for off in [None, Some(""), Some("false"), Some("0"), Some(" FALSE ")] {
            assert!(!enabled(off).unwrap(), "{off:?}");
        }
        for on in [Some("true"), Some("1"), Some("True")] {
            assert!(enabled(on).unwrap(), "{on:?}");
        }
        assert!(enabled(Some("yes please")).is_err());
    }
}
