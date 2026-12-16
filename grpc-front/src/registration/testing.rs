//! A conductor stand-in for tests: serves `NodeRegistrationService` and
//! records every request it receives.

use crate::proto::jobworkerp_outbound::registry::v1::node_registration_service_server::{
    NodeRegistrationService, NodeRegistrationServiceServer,
};
use crate::proto::jobworkerp_outbound::registry::v1::{
    NodeHeartbeatRequest, NodeHeartbeatResponse, RegisterNodeRequest, RegisterNodeResponse,
    UnregisterNodeRequest, UnregisterNodeResponse,
};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use tokio::net::TcpListener;
use tokio_stream::wrappers::TcpListenerStream;
use tonic::{Request, Response, Status};

#[derive(Debug, Clone, PartialEq)]
pub enum Call {
    Register(RegisterNodeRequest),
    Heartbeat(NodeHeartbeatRequest),
    Unregister(UnregisterNodeRequest),
}

/// A conductor stand-in that records what it receives.
#[derive(Clone, Default)]
pub struct Recorder {
    calls: Arc<Mutex<Vec<Call>>>,
    reject_token: bool,
    /// Answers the first heartbeat with "not registered".
    forget_once: Arc<AtomicBool>,
    /// Holds each registration this long before answering.
    register_delay: Option<std::time::Duration>,
}

impl Recorder {
    /// Answers every request with UNAUTHENTICATED, as for a wrong join token.
    pub fn rejecting_token() -> Self {
        Self {
            reject_token: true,
            ..Default::default()
        }
    }

    /// Answers the first heartbeat with "not registered".
    pub fn forgetting_once() -> Self {
        Self {
            forget_once: Arc::new(AtomicBool::new(true)),
            ..Default::default()
        }
    }

    /// Answers registrations only after `delay`, like a conductor that hangs.
    pub fn delaying_register(delay: std::time::Duration) -> Self {
        Self {
            register_delay: Some(delay),
            ..Default::default()
        }
    }

    pub fn calls(&self) -> Vec<Call> {
        self.calls.lock().unwrap().clone()
    }

    pub fn count(&self, matches: impl Fn(&Call) -> bool) -> usize {
        self.calls
            .lock()
            .unwrap()
            .iter()
            .filter(|call| matches(call))
            .count()
    }

    fn record(&self, call: Call) {
        self.calls.lock().unwrap().push(call);
    }

    fn check_token(&self) -> Result<(), Status> {
        if self.reject_token {
            Err(Status::unauthenticated("wrong join token"))
        } else {
            Ok(())
        }
    }
}

#[tonic::async_trait]
impl NodeRegistrationService for Recorder {
    async fn register(
        &self,
        request: Request<RegisterNodeRequest>,
    ) -> Result<Response<RegisterNodeResponse>, Status> {
        self.record(Call::Register(request.into_inner()));
        if let Some(delay) = self.register_delay {
            tokio::time::sleep(delay).await;
        }
        self.check_token()?;
        // Zero leaves the pace to the node's minimum heartbeat interval, which
        // tests shorten.
        Ok(Response::new(RegisterNodeResponse {
            heartbeat_interval_sec: 0,
        }))
    }

    async fn heartbeat(
        &self,
        request: Request<NodeHeartbeatRequest>,
    ) -> Result<Response<NodeHeartbeatResponse>, Status> {
        self.record(Call::Heartbeat(request.into_inner()));
        self.check_token()?;
        let forget = self.forget_once.swap(false, Ordering::Relaxed);
        Ok(Response::new(NodeHeartbeatResponse {
            registered: !forget,
        }))
    }

    async fn unregister(
        &self,
        request: Request<UnregisterNodeRequest>,
    ) -> Result<Response<UnregisterNodeResponse>, Status> {
        self.record(Call::Unregister(request.into_inner()));
        self.check_token()?;
        Ok(Response::new(UnregisterNodeResponse {}))
    }
}

pub fn serve(recorder: Recorder, listener: TcpListener) {
    tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(NodeRegistrationServiceServer::new(recorder))
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
            .unwrap();
    });
}

pub async fn start(recorder: Recorder) -> SocketAddr {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    serve(recorder, listener);
    addr
}
