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

//! Define the necessary structs and traits to represent an HTTP connection.

use tokio::sync::mpsc::Sender;
use tracing::{debug, instrument, trace};

use super::{
    Connection, ConnectionError, ConnectionHandle, Transport, TransportBuilder, WriteHandle,
};
use crate::messages::{
    Http as ProtoHttp, HttpMessage as ProtoHttpMessage, HttpRequest as ProtoHttpRequest,
    HttpResponse as ProtoHttpResponse, Id, ProtoMessage,
};

/// Builder for an [`Http`] connection.
#[derive(Debug)]
pub(crate) struct HttpBuilder {
    request: reqwest::RequestBuilder,
}

impl HttpBuilder {
    fn new(request: reqwest::RequestBuilder) -> Self {
        Self { request }
    }

    fn try_from_req(
        value: ProtoHttpRequest,
        tls: &rustls::ClientConfig,
    ) -> Result<Self, ConnectionError> {
        value
            .request_builder(tls)
            .map(HttpBuilder::new)
            .map_err(ConnectionError::from)
    }
}

impl TransportBuilder for HttpBuilder {
    type Connection = Http;

    /// The id and the channel are only useful for [`WebSocket`] connections.
    async fn build(
        self,
        _id: &Id,
        _tx_ws: &Sender<ProtoMessage>,
    ) -> Result<Self::Connection, ConnectionError> {
        Ok(Http::new(self.request))
    }
}

/// HTTP connection protocol
#[derive(Debug)]
pub(crate) struct Http {
    // to send the request the builder must be consumed, so the option can be replaced with None.
    request: Option<reqwest::RequestBuilder>,
}

impl Http {
    /// Store the HTTP request the connection will respond to once executed.
    pub(crate) fn new(request: reqwest::RequestBuilder) -> Self {
        Self {
            request: Some(request),
        }
    }
}

impl Transport for Http {
    /// Send the [HTTP request](reqwest::Request), wait for a response and return it.
    #[instrument(skip(self))]
    async fn next(&mut self, id: &Id) -> Result<Option<ProtoMessage>, ConnectionError> {
        let Some(request) = self.request.take() else {
            return Ok(None);
        };

        trace!("sending HTTP request");
        match request.send().await {
            Ok(http_res) => {
                // create the protobuf response to be sent to Edgehog
                let proto_res = ProtoHttpResponse::from_reqw_response(http_res).await?;

                let proto_msg = ProtoMessage::Http(ProtoHttp::new(
                    id.clone(),
                    ProtoHttpMessage::Response(proto_res),
                ));

                Ok(Some(proto_msg))
            }
            Err(err) => {
                debug!("HTTP request failed: {err}");
                let proto_msg = ProtoMessage::Http(ProtoHttp::bad_gateway(id.clone()));
                Ok(Some(proto_msg))
            }
        }
    }
}

impl Connection<HttpBuilder> {
    /// Initialize a new Http connection.
    #[instrument(skip(tx_ws, http_req, tls))]
    pub(crate) fn with_http(
        id: Id,
        tx_ws: Sender<ProtoMessage>,
        http_req: ProtoHttpRequest,
        tls: &rustls::ClientConfig,
    ) -> Result<ConnectionHandle, ConnectionError> {
        let http_builder = HttpBuilder::try_from_req(http_req, tls)?;
        let con = Self::new(id, tx_ws, http_builder);
        Ok(con.spawn(WriteHandle::Http))
    }
}
