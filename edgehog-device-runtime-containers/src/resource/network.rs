// This file is part of Edgehog.
//
// Copyright 2025, 2026 SECO Mind Srl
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

use edgehog_store::models::containers::network::NetworkStatus;
use tracing::instrument;

use crate::{
    events::{
        DatastreamEvent,
        network::{NetworkEvent, NetworkEventStatus},
    },
    network::Network,
    properties::{AvailableProp, Client, network::AvailableNetwork},
};

use super::{Context, Create, Resource, ResourceError, Result, State};

#[derive(Debug, Clone)]
pub(crate) struct NetworkResource {
    pub(crate) network: Network,
}

impl NetworkResource {
    pub(crate) fn new(network: Network) -> Self {
        Self { network }
    }
}

impl<D> Resource<D> for NetworkResource
where
    D: Client + Send + Sync + 'static,
{
    async fn publish(ctx: &mut Context<'_, D>) -> Result<()> {
        AvailableNetwork::new(&ctx.id)
            .send(ctx.device, false)
            .await?;

        ctx.store
            .update_network_status(ctx.id, NetworkStatus::Published)
            .await?;

        Self::fetch(ctx).await?;

        Ok(())
    }
    async fn is_missing(ctx: &Context<'_, D>) -> Result<bool> {
        ctx.store
            .is_network_missing(ctx.id)
            .await
            .map_err(Into::into)
    }

    async fn delete_store(ctx: &mut Context<'_, D>) -> Result<()> {
        ctx.store.delete_network(ctx.id).await.map_err(Into::into)
    }

    async fn unset(ctx: &mut Context<'_, D>) -> Result<()> {
        AvailableNetwork::new(&ctx.id).unset(ctx.device).await?;

        Self::delete_store(ctx).await
    }
}

impl<D> Create<D> for NetworkResource
where
    D: Client + Send + Sync + 'static,
{
    const RESOURCE_NAME: &str = "network";

    async fn fetch(ctx: &mut Context<'_, D>) -> Result<Option<(State, Self)>> {
        let Some(mut resource) = ctx.store.find_network(ctx.id).await? else {
            return Ok(None);
        };

        let created = resource
            .network
            .inspect(ctx.client)
            .await
            .map_err(ResourceError::docker)?
            .is_some();

        AvailableNetwork::new(&ctx.id)
            .send(ctx.device, created)
            .await?;

        if created {
            ctx.store
                .update_network_local_id(ctx.id, resource.network.id.id.clone())
                .await?;

            Ok(Some((State::Existing, resource)))
        } else {
            Ok(Some((State::Missing, resource)))
        }
    }

    #[instrument(skip_all)]
    async fn on_error(ctx: &mut Context<'_, D>, error: &(dyn std::error::Error + Send + Sync)) {
        NetworkEvent::with_error(NetworkEventStatus::Error, error)
            .send(&ctx.id, ctx.device)
            .await;
    }

    async fn create(&mut self, ctx: &mut Context<'_, D>) -> Result<()> {
        self.network
            .create(ctx.client)
            .await
            .map_err(ResourceError::docker)?;

        ctx.store
            .update_network_local_id(ctx.id, self.network.id.id.clone())
            .await?;

        AvailableNetwork::new(&ctx.id)
            .send(ctx.device, true)
            .await?;

        ctx.store
            .update_network_status(ctx.id, NetworkStatus::Created)
            .await?;

        Ok(())
    }

    async fn delete(&mut self, ctx: &mut Context<'_, D>) -> Result<()> {
        self.network
            .remove(ctx.client)
            .await
            .map_err(ResourceError::docker)?;

        Ok(())
    }
}
