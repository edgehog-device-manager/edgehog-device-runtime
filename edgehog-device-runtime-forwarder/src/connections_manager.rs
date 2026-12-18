// This file is part of Edgehog.
//
// Copyright 2024, 2026 SECO Mind Srl
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.
//
// SPDX-License-Identifier: Apache-2.0

//! Handle the interaction between the device connections and Edgehog.

use std::ops::ControlFlow;
use std::sync::Arc;

use backoff::{Error as BackoffError, ExponentialBackoff};
use futures::{SinkExt, StreamExt, TryFutureExt, future};
use thiserror::Error as ThisError;
use tokio::net::TcpStream;
use tokio::select;
use tokio::sync::mpsc::{Receiver, channel};
use tokio_tungstenite::connect_async_tls_with_config;
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, tungstenite::Error as TungError,
    tungstenite::Message as TungMessage,
};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, instrument, trace, warn};
use url::Url;

use crate::collection::Connections;
use crate::connection::ConnectionError;
use crate::messages::{Id, ProtoMessage, ProtocolError};

/// Size of the channels where to send proto messages.
pub(crate) const CHANNEL_SIZE: usize = 50;

/// Errors occurring during the connections management.
#[derive(displaydoc::Display, ThisError, Debug)]
#[non_exhaustive]
pub enum Error {
    /// Error performing exponential backoff when trying to (re)connect with Edgehog.
    WebSocket(#[from] Box<TungError>),
    /// Protobuf error.
    Protobuf(#[from] ProtocolError),
    /// Connection error.
    Connection(#[from] ConnectionError),
    /// Wrong message with id `{0}`
    WrongMessage(Id),
    /// The connection does not exists, id: `{0}`.
    ConnectionNotFound(Id),
    /// Connection ID already in use, id: `{0}`.
    IdAlreadyUsed(Id),
    /// Unsupported message type
    Unsupported,
    /// Session token not present on URL
    TokenNotFound,
    /// Session token already in use
    TokenAlreadyUsed(String),
    /// Error while performing exponential backoff to create a WebSocket connection
    BackOff(#[from] BackoffError<Box<Error>>),
    /// TLS error
    Tls(#[from] rustls::Error),
}

/// WebSocket error causing disconnection.
#[derive(displaydoc::Display, ThisError, Debug)]
pub struct Disconnected(#[from] pub Box<TungError>);

/// WebSocket stream alias.
pub type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;

/// Handler responsible for
/// - establishing a WebSocket connection between a device and Edgehog
/// - receiving and sending data from/to it.
#[derive(Debug)]
pub struct ConnectionsManager {
    /// Collection of connections.
    pub(crate) connections: Connections,
    /// Websocket stream between the device and Edgehog.
    pub(crate) ws_stream: WsStream,
    /// Channel used to send through the WebSocket messages coming from each connection.
    pub(crate) rx_ws: Receiver<ProtoMessage>,
    /// Edgehog URL.
    pub(crate) url: Url,
    /// Flag to indicate if TLS should be enabled.
    pub(crate) secure: bool,
    /// Shared TLS client configuration.
    pub(crate) tls: Arc<rustls::ClientConfig>,
}

impl ConnectionsManager {
    /// Establish a new WebSocket connection between the device and Edgehog.
    #[instrument(skip(tls))]
    pub async fn connect(url: Url, secure: bool, tls: rustls::ClientConfig) -> Result<Self, Error> {
        let tls = Arc::new(tls);

        // compute the TLS connector information or use a plain ws connection
        let connector = if secure {
            Connector::Rustls(Arc::clone(&tls))
        } else {
            Connector::Plain
        };

        let ws_stream = Self::ws_connect(&url, connector).await?;

        // this channel is used by tasks associated with the current bridge-device session to exchange
        // available information on a given connection between the device and another service.
        // For instance, a device may have started a connection with a ttyd, a service used
        // for sharing a remote terminal over a WebSocket interface.
        let (tx_ws, rx_ws) = channel(CHANNEL_SIZE);

        let connections = Connections::new(tx_ws, Arc::clone(&tls));

        Ok(Self {
            connections,
            ws_stream,
            rx_ws,
            url,
            secure,
            tls,
        })
    }

    /// Perform exponential backoff while trying to connect with Edgehog.
    #[instrument(skip_all)]
    pub(crate) async fn ws_connect(
        url: &Url,
        connector: Connector,
    ) -> Result<WebSocketStream<MaybeTlsStream<TcpStream>>, Error> {
        // try opening a WebSocket connection using exponential backoff
        let (ws_stream, http_res) =
            backoff::future::retry(ExponentialBackoff::default(), || async {
                debug!("creating WebSocket connection with {}", url);

                let connector_cp = connector.clone();

                // if the connector id Connector::Plain, a plain ws connection will be established
                connect_async_tls_with_config(url, None, false, Some(connector_cp))
                    .await
                    .map_err(|err| match err {
                        TungError::Http(http_res) if http_res.status().is_client_error() => {
                            error!(
                                "received HTTP client error ({}), stopping backoff",
                                http_res.status()
                            );

                            match get_token(url) {
                                Ok(token) => {
                                    BackoffError::Permanent(Error::TokenAlreadyUsed(token))
                                }
                                Err(err) => BackoffError::Permanent(err),
                            }
                        }
                        err => {
                            debug!("try reconnecting with backoff after tungstenite error: {err}");
                            BackoffError::Transient {
                                err: Error::WebSocket(Box::new(err)),
                                retry_after: None,
                            }
                        }
                    })
            })
            .await?;

        trace!("WebSocket response {http_res:?}");

        Ok(ws_stream)
    }

    /// Manage the reception and transmission of data between the WebSocket and each device connection.
    #[instrument(skip_all)]
    pub async fn handle_connections(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<(), Disconnected> {
        loop {
            match self.event_loop(cancel).await {
                Ok(ControlFlow::Continue(())) => {}
                // if a close frame has been received or the closing handshake is correctly
                // terminated, the manager terminates the handling of the connections
                Ok(ControlFlow::Break(())) | Err(TungError::ConnectionClosed) => break,
                // if the device received a message bigger than the maximum size, notify the error
                Err(TungError::Capacity(err)) => {
                    error!("capacity exceeded: {err}");
                    break;
                }
                Err(TungError::AlreadyClosed) => {
                    error!("BUG: trying to read/write on an already closed WebSocket");
                    break;
                }
                // if the connection has been suddenly interrupted, try re-establishing it.
                // only Tungstenite errors should be handled for device reconnection
                Err(err) => {
                    return Err(Disconnected(Box::new(err)));
                }
            }
        }

        Ok(())
    }

    /// Handle a single connection event.
    ///
    /// It performs specific operations depending on the occurrence of one of the following events:
    /// * Receiving data from the Edgehog-device WebSocket connection,
    /// * Receiving data from one of the device connections (e.g., between the device and TTYD).
    #[instrument(skip_all)]
    pub(crate) async fn event_loop(
        &mut self,
        cancel: &CancellationToken,
    ) -> Result<ControlFlow<()>, TungError> {
        let Some(event) = cancel.run_until_cancelled(self.select_ws_event()).await else {
            debug!("cancelled, exiting");

            return Ok(ControlFlow::Break(()));
        };

        match event {
            // receive data from Edgehog
            WebSocketEvents::Receive(msg) => {
                future::ready(msg)
                    .and_then(|msg| self.handle_tung_msg(msg, cancel))
                    .await
            }
            // receive data from a device connection (e.g., TTYD)
            WebSocketEvents::Send(tung_msg) => {
                let msg = match tung_msg.encode() {
                    Ok(msg) => TungMessage::Binary(msg.into()),
                    Err(err) => {
                        error!("discard message due to {err:?}");
                        return Ok(ControlFlow::Continue(()));
                    }
                };

                self.send_to_ws(cancel, msg).await
            }
        }
    }

    /// Check when a WebSocket event occurs.
    #[instrument(skip_all)]
    pub(crate) async fn select_ws_event(&mut self) -> WebSocketEvents {
        select! {
            res = self.ws_stream.next() => {
                match res {
                    Some(msg) => {
                        trace!("received tungstenite message from Edgehog: {msg:?}");
                        WebSocketEvents::Receive(msg)
                    }
                    None => {
                        trace!("ws_stream next() returned None, connection already closed");
                        WebSocketEvents::Receive(Err(TungError::AlreadyClosed))
                    }
                }
            }
            next = self.rx_ws.recv() => match next {
                Some(msg) => {
                    trace!("proto message received from a device connection: {msg:?}");
                    WebSocketEvents::Send(Box::new(msg))
                }
                None => unreachable!("BUG: tx_ws channel should never be closed"),
            }
        }
    }

    /// Send a [`Tungstenite message`](tokio_tungstenite::tungstenite::Message) through the WebSocket toward Edgehog.
    #[instrument(skip_all)]
    pub(crate) async fn send_to_ws(
        &mut self,
        cancel: &CancellationToken,
        tung_msg: TungMessage,
    ) -> Result<ControlFlow<()>, TungError> {
        let Some(res) = cancel
            .run_until_cancelled(self.ws_stream.send(tung_msg))
            .await
        else {
            debug!("cancelled, exiting");

            return Ok(ControlFlow::Break(()));
        };

        res?;

        Ok(ControlFlow::Continue(()))
    }

    /// Handle a single WebSocket [`Tungstenite message`](tokio_tungstenite::tungstenite::Message).
    #[instrument(skip_all)]
    pub(crate) async fn handle_tung_msg(
        &mut self,
        msg: TungMessage,
        cancel: &CancellationToken,
    ) -> Result<ControlFlow<()>, TungError> {
        match msg {
            TungMessage::Ping(data) => {
                debug!("received ping, sending pong");
                let msg = TungMessage::Pong(data);

                self.send_to_ws(cancel, msg).await
            }
            TungMessage::Pong(_) => {
                debug!("received pong");

                Ok(ControlFlow::Continue(()))
            }
            TungMessage::Close(close_frame) => {
                debug!("received close frame {close_frame:?}, closing active connections");

                self.disconnect();

                info!("closed every connection");

                return Ok(ControlFlow::Break(()));
            }
            // text frames should never be sent
            TungMessage::Text(data) => {
                warn!("received Text WebSocket frame, {data}");

                Ok(ControlFlow::Continue(()))
            }
            TungMessage::Binary(bytes) => {
                match ProtoMessage::decode(&bytes) {
                    // handle the actual protocol message
                    Ok(proto_msg) => {
                        trace!(?proto_msg, "message received from Edgehog");

                        if let Err(err) = self.handle_proto_msg(proto_msg).await {
                            error!("failed to handle protobuf message due to {err:?}");
                        }

                        Ok(ControlFlow::Continue(()))
                    }
                    Err(err) => {
                        error!("failed to decode protobuf message due to {err:?}");

                        Ok(ControlFlow::Continue(()))
                    }
                }
            }
            // wrong Message type
            TungMessage::Frame(_) => {
                error!("unhandled message type: {msg:?}");

                Ok(ControlFlow::Continue(()))
            }
        }
    }

    /// Handle a [`protocol message`](ProtoMessage).
    pub(crate) async fn handle_proto_msg(&mut self, proto_msg: ProtoMessage) -> Result<(), Error> {
        // remove from the collection all the terminated connections
        self.connections.remove_terminated();

        match proto_msg {
            ProtoMessage::Http(http) => {
                trace!("received HTTP message: {http:?}");
                self.connections.handle_http(http)
            }
            ProtoMessage::WebSocket(ws) => {
                trace!("received WebSocket frame: {ws:?}");
                self.connections.handle_ws(ws).await
            }
        }
    }

    /// Try to establish again a WebSocket connection with Edgehog in case the connection is lost.
    #[instrument(skip_all)]
    pub async fn reconnect(&mut self) -> Result<(), Error> {
        debug!("trying to reconnect");

        let connector = if self.secure {
            Connector::Rustls(Arc::clone(&self.tls))
        } else {
            Connector::Plain
        };

        self.ws_stream = Self::ws_connect(&self.url, connector).await?;

        info!("reconnected");
        Ok(())
    }

    /// Close all the connections the device has established (e.g., with TTYD).
    #[instrument(skip_all)]
    pub(crate) fn disconnect(&mut self) {
        self.connections.disconnect();
    }
}

/// Retrieve the session token query parameter from an URL
pub(crate) fn get_token(url: &Url) -> Result<String, Error> {
    url.query()
        .map(|s| s.trim_start_matches("session=").to_string())
        .ok_or(Error::TokenNotFound)
}

/// Possible events happening on a WebSocket connection.
pub(crate) enum WebSocketEvents {
    Receive(Result<TungMessage, TungError>),
    Send(Box<ProtoMessage>),
}
