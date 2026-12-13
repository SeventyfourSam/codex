//! Add a second, ordinary app-server protocol connection to an embedded server.

use crate::connection_cleanup::ConnectionCleanupTasks;
use crate::message_processor::ConnectionSessionState;
use crate::message_processor::MessageProcessor;
use crate::outgoing_message::ConnectionId;
use crate::outgoing_message::OutgoingEnvelope;
use crate::outgoing_message::QueuedOutgoingMessage;
use crate::transport::AppServerTransport;
use crate::transport::OutboundConnectionState;
use crate::transport::TransportEvent;
use crate::transport::route_outgoing_envelope;
use codex_app_server_protocol::JSONRPCMessage;
use codex_core::config::Config;
use std::collections::HashMap;
use std::net::Ipv4Addr;
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::sync::oneshot;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

pub(crate) fn start(
    config: &Config,
    runtime_kind: &'static str,
    events: mpsc::Sender<TransportEvent>,
    shutdown: CancellationToken,
) -> JoinHandle<()> {
    let port = config
        .config_layer_stack
        .effective_config()
        .get("web_server_port")
        .and_then(|value| value.as_integer())
        .and_then(|value| u16::try_from(value).ok())
        .filter(|port| *port != 0);
    codex_app_server_transport::start_sparkle_connection(port, runtime_kind, events, shutdown)
}

pub(crate) enum OutboundControl {
    Opened {
        connection_id: ConnectionId,
        state: OutboundConnectionState,
    },
    Closed(ConnectionId),
}

pub(crate) enum IncomingReply {
    Embedded(QueuedOutgoingMessage),
    External(OutgoingEnvelope),
}

pub(crate) fn classify_reply(reply: OutgoingEnvelope, embedded_id: ConnectionId) -> IncomingReply {
    match reply {
        OutgoingEnvelope::ToConnection {
            connection_id,
            message,
            write_complete_tx,
        } if connection_id == embedded_id => IncomingReply::Embedded(QueuedOutgoingMessage {
            message,
            write_complete_tx,
        }),
        reply @ OutgoingEnvelope::ToConnection { .. } => IncomingReply::External(reply),
        OutgoingEnvelope::Broadcast { .. } => unreachable!("replies are connection scoped"),
    }
}

/// Keep the embedded connection's existing ID distinct from transport IDs.
fn external_id(id: ConnectionId) -> ConnectionId {
    ConnectionId(id.0 | (1 << 63))
}

pub(crate) async fn run_outbound_router(
    mut outgoing_rx: mpsc::Receiver<OutgoingEnvelope>,
    mut outbound_connections: HashMap<ConnectionId, OutboundConnectionState>,
    mut control_rx: mpsc::Receiver<OutboundControl>,
    mut shutdown_rx: oneshot::Receiver<()>,
) {
    loop {
        tokio::select! {
            biased;
            _ = &mut shutdown_rx => break,
            event = control_rx.recv() => match event {
                Some(OutboundControl::Opened { connection_id, state }) => {
                    outbound_connections.insert(connection_id, state);
                }
                Some(OutboundControl::Closed(connection_id)) => {
                    outbound_connections.remove(&connection_id);
                }
                None => break,
            },
            envelope = outgoing_rx.recv() => {
                let Some(envelope) = envelope else { break };
                route_outgoing_envelope(&mut outbound_connections, envelope).await;
            }
        }
    }
    for state in outbound_connections.values() {
        state.request_disconnect();
    }
}

pub(crate) struct EmbeddedConnections {
    sessions: HashMap<ConnectionId, Arc<ConnectionSessionState>>,
    outbound: mpsc::Sender<OutboundControl>,
    cleanup: ConnectionCleanupTasks,
}

impl EmbeddedConnections {
    pub(crate) fn new(outbound: mpsc::Sender<OutboundControl>) -> Self {
        Self {
            sessions: HashMap::new(),
            outbound,
            cleanup: ConnectionCleanupTasks::new(),
        }
    }

    pub(crate) async fn reap_next(&mut self) {
        self.cleanup.reap_next().await;
    }

    pub(crate) async fn handle_event(
        &mut self,
        event: TransportEvent,
        processor: &Arc<MessageProcessor>,
    ) {
        match event {
            TransportEvent::DaemonShutdown => {}
            TransportEvent::ConnectionOpened {
                connection_id,
                origin,
                auth,
                writer,
                disconnect_sender,
            } => {
                let connection_id = external_id(connection_id);
                let session = Arc::new(ConnectionSessionState::with_auth(origin, auth));
                let output = OutboundConnectionState::new(
                    writer,
                    Arc::clone(&session.routing),
                    disconnect_sender.clone(),
                );
                if self
                    .outbound
                    .send(OutboundControl::Opened {
                        connection_id,
                        state: output,
                    })
                    .await
                    .is_err()
                {
                    if let Some(disconnect) = disconnect_sender {
                        disconnect.cancel();
                    }
                    return;
                }
                self.sessions.insert(connection_id, session);
            }
            TransportEvent::ConnectionClosed { connection_id } => {
                let connection_id = external_id(connection_id);
                let Some(session) = self.sessions.remove(&connection_id) else {
                    return;
                };
                session.rpc_gate.close().await;
                let _ = self
                    .outbound
                    .send(OutboundControl::Closed(connection_id))
                    .await;
                let processor = Arc::clone(processor);
                self.cleanup.spawn(async move {
                    processor.connection_closed(connection_id, &session).await;
                });
            }
            TransportEvent::IncomingMessage {
                connection_id,
                message,
            } => {
                let connection_id = external_id(connection_id);
                let Some(session) = self.sessions.get(&connection_id) else {
                    return;
                };
                if session.rpc_gate.is_closed() {
                    return;
                }
                match message {
                    JSONRPCMessage::Request(request) => {
                        let transport = AppServerTransport::WebSocket {
                            bind_address: SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
                        };
                        if let Some(activation) = processor
                            .process_request(
                                connection_id,
                                request,
                                &transport,
                                Arc::clone(session),
                            )
                            .await
                        {
                            processor.finish_json_initialize(activation, None).await;
                        }
                    }
                    JSONRPCMessage::Response(response) => {
                        processor.process_response(connection_id, response).await;
                    }
                    JSONRPCMessage::Notification(notification) => {
                        processor.process_notification(notification).await;
                    }
                    JSONRPCMessage::Error(error) => {
                        processor.process_error(connection_id, error).await;
                    }
                }
            }
        }
    }

    pub(crate) async fn close(&mut self, processor: &Arc<MessageProcessor>) {
        for (connection_id, session) in self.sessions.drain() {
            session.rpc_gate.close().await;
            let _ = self
                .outbound
                .send(OutboundControl::Closed(connection_id))
                .await;
            let processor = Arc::clone(processor);
            self.cleanup.spawn(async move {
                processor.connection_closed(connection_id, &session).await;
            });
        }
        self.cleanup.drain().await;
    }
}
