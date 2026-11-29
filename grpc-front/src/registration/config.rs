//! Settings of the self-registration to a conductor, read from environment
//! variables.

use crate::proto::jobworkerp_outbound::registry::v1::NodeKind;
use anyhow::{Context, Result, bail};
use std::net::{IpAddr, SocketAddr};

pub const CONDUCTOR_URL: &str = "CONDUCTOR_URL";
pub const CONDUCTOR_JOIN_TOKEN: &str = "CONDUCTOR_JOIN_TOKEN";
pub const CONDUCTOR_JOIN_TOKEN_FILE: &str = "CONDUCTOR_JOIN_TOKEN_FILE";
pub const CONDUCTOR_NODE_NAME: &str = "CONDUCTOR_NODE_NAME";
pub const CONDUCTOR_NODE_URL: &str = "CONDUCTOR_NODE_URL";
pub const CONDUCTOR_NODE_DESCRIPTION: &str = "CONDUCTOR_NODE_DESCRIPTION";

#[derive(Clone, PartialEq, Eq)]
pub struct NodeRegistrationConfig {
    pub conductor_url: String,
    pub join_token: String,
    pub node_name: String,
    pub node_url: String,
    pub description: Option<String>,
    pub kind: NodeKind,
}

/// The join token is left out, so logging the settings cannot leak it.
impl std::fmt::Debug for NodeRegistrationConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NodeRegistrationConfig")
            .field("conductor_url", &self.conductor_url)
            .field("join_token", &"<redacted>")
            .field("node_name", &self.node_name)
            .field("node_url", &self.node_url)
            .field("description", &self.description)
            .field("kind", &self.kind)
            .finish()
    }
}

impl NodeRegistrationConfig {
    /// `Ok(None)` when `CONDUCTOR_URL` is unset: the node does not register.
    pub fn from_env(kind: NodeKind) -> Result<Option<Self>> {
        let detected_ip = command_utils::util::id_generator::iputil::resolve_host_ipv4()
            .map(|network| IpAddr::V4(network.ip()));
        let hostname = hostname::get()
            .ok()
            .and_then(|name| name.into_string().ok());
        Self::from_lookup(
            |name| std::env::var(name).ok(),
            kind,
            *jobworkerp_base::GRPC_ADDR,
            detected_ip,
            hostname,
        )
    }

    /// Reads the settings through `lookup`, so they can be checked without
    /// touching the process environment.
    pub(crate) fn from_lookup(
        lookup: impl Fn(&str) -> Option<String>,
        kind: NodeKind,
        grpc_addr: SocketAddr,
        detected_ip: Option<IpAddr>,
        hostname: Option<String>,
    ) -> Result<Option<Self>> {
        // An empty value counts as unset, as an env file often leaves one.
        let get = |name: &str| {
            lookup(name)
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty())
        };
        let Some(conductor_url) = get(CONDUCTOR_URL) else {
            return Ok(None);
        };
        let join_token = join_token(get(CONDUCTOR_JOIN_TOKEN), get(CONDUCTOR_JOIN_TOKEN_FILE))?;
        let (name, url) = (get(CONDUCTOR_NODE_NAME), get(CONDUCTOR_NODE_URL));

        // The pod hostname and IP of a scalable node differ per replica and
        // are not where clients reach it.
        if kind == NodeKind::Scalable && (name.is_none() || url.is_none()) {
            bail!(
                "a scalable node must set both {CONDUCTOR_NODE_NAME} and {CONDUCTOR_NODE_URL} \
                 to register with a conductor"
            );
        }
        let node_name = name
            .or(hostname)
            .with_context(|| format!("cannot tell the hostname; set {CONDUCTOR_NODE_NAME}"))?;
        let node_url = match url {
            Some(url) => url,
            None => default_node_url(grpc_addr, detected_ip)?,
        };
        Ok(Some(Self {
            conductor_url,
            join_token,
            node_name,
            node_url,
            description: get(CONDUCTOR_NODE_DESCRIPTION),
            kind,
        }))
    }
}

fn join_token(value: Option<String>, file: Option<String>) -> Result<String> {
    let token = match (value, file) {
        (Some(_), Some(_)) => {
            bail!(
                "set only one of {CONDUCTOR_JOIN_TOKEN} and {CONDUCTOR_JOIN_TOKEN_FILE}, not both"
            )
        }
        (Some(token), None) => token,
        (None, Some(path)) => std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read {CONDUCTOR_JOIN_TOKEN_FILE} {path}"))?
            .trim()
            .to_string(),
        (None, None) => bail!(
            "{CONDUCTOR_URL} is set, but neither {CONDUCTOR_JOIN_TOKEN} nor \
             {CONDUCTOR_JOIN_TOKEN_FILE} is"
        ),
    };
    if token.is_empty() {
        bail!("the join token in {CONDUCTOR_JOIN_TOKEN_FILE} is empty");
    }
    Ok(token)
}

/// The address the server listens on, unless it listens on every address:
/// `0.0.0.0` is no destination, so the detected LAN address is used instead.
fn default_node_url(grpc_addr: SocketAddr, detected_ip: Option<IpAddr>) -> Result<String> {
    let ip = if grpc_addr.ip().is_unspecified() {
        detected_ip.with_context(|| {
            format!("cannot detect this host's address; set {CONDUCTOR_NODE_URL}")
        })?
    } else {
        grpc_addr.ip()
    };
    Ok(format!("http://{}", SocketAddr::new(ip, grpc_addr.port())))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::io::Write;

    const LAN_IP: [u8; 4] = [192, 168, 1, 10];

    fn read(
        vars: &[(&str, &str)],
        kind: NodeKind,
        grpc_addr: &str,
    ) -> Result<Option<NodeRegistrationConfig>> {
        let vars: HashMap<String, String> = vars
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect();
        NodeRegistrationConfig::from_lookup(
            |name| vars.get(name).cloned(),
            kind,
            grpc_addr.parse().unwrap(),
            Some(IpAddr::from(LAN_IP)),
            Some("host-a".to_string()),
        )
    }

    fn standalone(vars: &[(&str, &str)]) -> Result<Option<NodeRegistrationConfig>> {
        read(vars, NodeKind::Standalone, "0.0.0.0:9000")
    }

    #[test]
    fn the_join_token_is_not_shown_in_debug_output() {
        let config = standalone(&[
            (CONDUCTOR_URL, "http://c:9090"),
            (CONDUCTOR_JOIN_TOKEN, "very-secret"),
        ])
        .unwrap()
        .unwrap();
        let shown = format!("{config:?}");
        assert!(!shown.contains("very-secret"), "{shown}");
        assert!(shown.contains("http://c:9090"), "{shown}");
    }

    #[test]
    fn nothing_is_registered_without_a_conductor_url() {
        assert_eq!(standalone(&[]).unwrap(), None);
        assert_eq!(standalone(&[(CONDUCTOR_URL, "  ")]).unwrap(), None);
        assert_eq!(
            standalone(&[(CONDUCTOR_JOIN_TOKEN, "t")]).unwrap(),
            None,
            "a token alone does not turn registration on"
        );
    }

    #[test]
    fn a_standalone_node_defaults_to_its_hostname_and_detected_address() {
        let config = standalone(&[
            (CONDUCTOR_URL, "http://conductor:9090"),
            (CONDUCTOR_JOIN_TOKEN, "secret"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            config,
            NodeRegistrationConfig {
                conductor_url: "http://conductor:9090".to_string(),
                join_token: "secret".to_string(),
                node_name: "host-a".to_string(),
                node_url: "http://192.168.1.10:9000".to_string(),
                description: None,
                kind: NodeKind::Standalone,
            }
        );
    }

    #[test]
    fn a_specific_listen_address_is_the_default_node_url() {
        let config = read(
            &[
                (CONDUCTOR_URL, "http://c:9090"),
                (CONDUCTOR_JOIN_TOKEN, "t"),
            ],
            NodeKind::Standalone,
            "10.0.0.5:9100",
        )
        .unwrap()
        .unwrap();
        assert_eq!(config.node_url, "http://10.0.0.5:9100");
    }

    #[test]
    fn explicit_settings_win_over_the_defaults() {
        let config = standalone(&[
            (CONDUCTOR_URL, "http://c:9090"),
            (CONDUCTOR_JOIN_TOKEN, "t"),
            (CONDUCTOR_NODE_NAME, "gpu-box"),
            (CONDUCTOR_NODE_URL, "http://gpu-box.lan:9000"),
            (CONDUCTOR_NODE_DESCRIPTION, "the GPU machine"),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(config.node_name, "gpu-box");
        assert_eq!(config.node_url, "http://gpu-box.lan:9000");
        assert_eq!(config.description.as_deref(), Some("the GPU machine"));
    }

    #[test]
    fn the_join_token_can_be_read_from_a_file() {
        let mut file = tempfile::NamedTempFile::new().unwrap();
        writeln!(file, "from-file").unwrap();
        let path = file.path().to_str().unwrap();
        let config = standalone(&[
            (CONDUCTOR_URL, "http://c:9090"),
            (CONDUCTOR_JOIN_TOKEN_FILE, path),
        ])
        .unwrap()
        .unwrap();
        assert_eq!(
            config.join_token, "from-file",
            "the trailing newline is dropped"
        );
    }

    #[test]
    fn the_join_token_is_required_exactly_once() {
        let missing = standalone(&[(CONDUCTOR_URL, "http://c:9090")]).unwrap_err();
        assert!(
            format!("{missing:#}").contains(CONDUCTOR_JOIN_TOKEN),
            "{missing:#}"
        );

        let both = standalone(&[
            (CONDUCTOR_URL, "http://c:9090"),
            (CONDUCTOR_JOIN_TOKEN, "a"),
            (CONDUCTOR_JOIN_TOKEN_FILE, "/nonexistent"),
        ])
        .unwrap_err();
        assert!(format!("{both:#}").contains("both"), "{both:#}");

        let unreadable = standalone(&[
            (CONDUCTOR_URL, "http://c:9090"),
            (CONDUCTOR_JOIN_TOKEN_FILE, "/nonexistent/token"),
        ])
        .unwrap_err();
        assert!(
            format!("{unreadable:#}").contains("/nonexistent/token"),
            "{unreadable:#}"
        );

        let empty = tempfile::NamedTempFile::new().unwrap();
        let blank = standalone(&[
            (CONDUCTOR_URL, "http://c:9090"),
            (CONDUCTOR_JOIN_TOKEN_FILE, empty.path().to_str().unwrap()),
        ])
        .unwrap_err();
        assert!(format!("{blank:#}").contains("empty"), "{blank:#}");
    }

    #[test]
    fn a_scalable_node_must_name_itself_and_its_address() {
        let base = [
            (CONDUCTOR_URL, "http://c:9090"),
            (CONDUCTOR_JOIN_TOKEN, "t"),
        ];
        let error = read(&base, NodeKind::Scalable, "0.0.0.0:9000").unwrap_err();
        let message = format!("{error:#}");
        assert!(message.contains(CONDUCTOR_NODE_NAME), "{message}");
        assert!(message.contains(CONDUCTOR_NODE_URL), "{message}");

        let mut named = base.to_vec();
        named.push((CONDUCTOR_NODE_NAME, "cluster"));
        named.push((CONDUCTOR_NODE_URL, "http://jobworkerp.svc:9000"));
        let config = read(&named, NodeKind::Scalable, "0.0.0.0:9000")
            .unwrap()
            .unwrap();
        assert_eq!(config.kind, NodeKind::Scalable);
    }

    #[test]
    fn without_a_detected_address_the_node_url_must_be_given() {
        let error = NodeRegistrationConfig::from_lookup(
            |name| match name {
                CONDUCTOR_URL => Some("http://c:9090".to_string()),
                CONDUCTOR_JOIN_TOKEN => Some("t".to_string()),
                _ => None,
            },
            NodeKind::Standalone,
            "0.0.0.0:9000".parse().unwrap(),
            None,
            Some("host-a".to_string()),
        )
        .unwrap_err();
        assert!(
            format!("{error:#}").contains(CONDUCTOR_NODE_URL),
            "{error:#}"
        );
    }
}
