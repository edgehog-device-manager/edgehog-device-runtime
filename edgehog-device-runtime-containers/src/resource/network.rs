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
use tracing::{error, instrument};

use crate::{
    events::{
        DatastreamEvent,
        network::{NetworkEvent, NetworkEventStatus},
    },
    network::Network,
    properties::{
        AvailableProp, Client,
        network::{AvailableNetwork, AvailableNetworkStatus},
    },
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
            .send_status(ctx.device, AvailableNetworkStatus::Received)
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

        if let Some(net_inspect) = resource
            .network
            .inspect(ctx.client)
            .await
            .map_err(ResourceError::docker)?
        {
            AvailableNetwork::with_inspect(&ctx.id, net_inspect)
                .send(ctx.device, AvailableNetworkStatus::Present)
                .await?;

            ctx.store
                .update_network_local_id(ctx.id, resource.network.id.id.clone())
                .await?;

            Ok(Some((State::Existing, resource)))
        } else {
            AvailableNetwork::new(&ctx.id)
                .send_status(ctx.device, AvailableNetworkStatus::Missing)
                .await?;

            Ok(Some((State::Missing, resource)))
        }
    }

    #[instrument(skip_all)]
    async fn on_error(ctx: &mut Context<'_, D>, error: &(dyn std::error::Error + Send + Sync)) {
        NetworkEvent::with_error(NetworkEventStatus::Error, error)
            .send(&ctx.id, ctx.device)
            .await;

        if let Err(error) = AvailableNetwork::new(&ctx.id)
            .send_status(ctx.device, AvailableNetworkStatus::Error)
            .await
        {
            error!(%error, "couldn't set network state to error");
        }
    }

    async fn create(&mut self, ctx: &mut Context<'_, D>) -> Result<()> {
        self.network
            .create(ctx.client)
            .await
            .map_err(ResourceError::docker)?;

        ctx.store
            .update_network_local_id(ctx.id, self.network.id.id.clone())
            .await?;

        let Some(net_inspect) = self
            .network
            .inspect(ctx.client)
            .await
            .map_err(ResourceError::docker)?
        else {
            return Err(ResourceError::Invalid {
                id: ctx.id,
                resource: <Self as Create<D>>::RESOURCE_NAME,
                ctx: "couldn't inspect the network after create",
            });
        };

        AvailableNetwork::with_inspect(&ctx.id, net_inspect)
            .send(ctx.device, AvailableNetworkStatus::Present)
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

#[cfg(all(test, feature = "__mock"))]
mod tests {
    use astarte_device_sdk::AstarteData;
    use astarte_device_sdk_mock::MockDeviceClient;
    use edgehog_store::db;
    use mockall::{Sequence, predicate};
    use tempfile::TempDir;
    use uuid::Uuid;

    use crate::client::Client as DockerClient;
    use crate::docker::tests::not_found_response;
    use crate::properties::network::tests::expect_available_network_send_status;
    use crate::requests::network::tests::create_network_req;
    use crate::service::image_policy::ImagePolicyService;
    use crate::store::StateStore;
    use crate::{Docker, docker_mock};

    use super::*;

    #[tokio::test]
    async fn should_propagate_create_error_and_report_status() {
        let tempdir = TempDir::new().unwrap();
        let db_file = tempdir.path().join("state.db");
        let handle = db::Handle::open(&db_file).await.unwrap();
        let mut store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let network = create_network_req(deployment_id);
        let id = network.id.0;
        store.create_network(network).await.unwrap();

        let mut device = MockDeviceClient::new();
        let mut seq = Sequence::new();

        let client = docker_mock!({
            let mut mock = DockerClient::new();

            mock.expect_inspect_network()
                .once()
                .with(predicate::eq(id.to_string()), predicate::always())
                .returning(|_, _| Err(not_found_response()));

            mock.expect_create_network().once().returning(|_| {
                Err(bollard::errors::Error::DockerResponseServerError {
                    status_code: 500,
                    message: "create failed".to_string(),
                })
            });

            mock
        });

        expect_available_network_send_status(
            &mut device,
            &mut seq,
            &id,
            AvailableNetworkStatus::Missing,
        );

        let exp_path = format!("/{id}");
        device
            .expect_send_object_with_timestamp()
            .once()
            .in_sequence(&mut seq)
            .with(
                predicate::eq("io.edgehog.devicemanager.apps.NetworkEvent"),
                predicate::eq(exp_path),
                predicate::function(|obj: &astarte_device_sdk::aggregate::AstarteObject| {
                    obj.get("status") == Some(&AstarteData::from("Error"))
                }),
                predicate::always(),
            )
            .returning(|_, _, _, _| Ok(()));

        expect_available_network_send_status(
            &mut device,
            &mut seq,
            &id,
            AvailableNetworkStatus::Error,
        );

        let policies = ImagePolicyService::default();
        let ctx = Context {
            id,
            store: &mut store,
            device: &mut device,
            client: &client,
            store_dir: tempdir.path(),
            policies: &policies,
        };

        let err = NetworkResource::up(ctx).await.unwrap_err();
        assert!(matches!(err, ResourceError::Docker(_)));
    }
}
