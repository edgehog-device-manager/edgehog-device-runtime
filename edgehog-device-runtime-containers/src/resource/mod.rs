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

//! Resource for the service.
//!
//! Handles and generalizes the operation on the various type of resources.

use std::fmt::Display;
use std::future::Future;

use astarte_device_sdk::error::AstarteError;
use tracing::{debug, instrument, warn};
use uuid::Uuid;

use crate::{
    Client as Docker,
    error::DockerError,
    properties::{Client, PropertyError},
    service::{image_policy::ImagePolicyService, sigstore::SignatureError},
    store::{StateStore, StoreError},
};

pub(crate) mod container;
pub(crate) mod deployment;
pub(crate) mod device_mapping;
pub(crate) mod device_request;
pub(crate) mod env_file;
pub(crate) mod file_bind;
pub(crate) mod image;
pub(crate) mod network;
pub(crate) mod network_options;
pub(crate) mod secret;
pub(crate) mod secret_ref;
pub(crate) mod utils;
pub(crate) mod volume;

/// Error returned from a Resource operation.
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum ResourceError {
    /// couldn't publish resource property
    Property(#[from] PropertyError),
    /// couldn't complete the store operation
    Store(#[from] StoreError),
    /// couldn't complete docker operation
    Docker(#[source] DockerError),
    /// property operation failed
    AstarteProperty(#[source] AstarteError),
    /// couldn't fetch the {resource} with id {id}
    Missing {
        /// Id of the resource
        id: Uuid,
        /// Type of the resource
        resource: &'static str,
    },
    /// invalid {resource} with id {id}, {ctx}
    Invalid {
        /// the id of the resource
        id: Uuid,
        /// The resource type
        resource: &'static str,
        /// Reason why the resource is invalid
        ctx: &'static str,
    },
    /// failed {resource} with id {id}, {ctx}
    Failed {
        /// the id of the resource
        id: Uuid,
        /// The resource type
        resource: &'static str,
        /// Reason why the resource was failed
        ctx: &'static str,
    },
    /// image {reference} with id {id} rejected by policy
    ImageRejected {
        /// Id of the image resource
        id: Uuid,
        /// Reference of the rejected image
        reference: String,
    },
    /// signature verification failed for image {reference} with id {id}
    SignatureVerificationFailed {
        /// Id of the image resource
        id: Uuid,
        /// Reference of the image
        reference: String,
        /// Underlying signature verification failure
        #[source]
        source: Box<SignatureError>,
    },
}

impl ResourceError {
    pub(crate) fn docker<T>(error: T) -> Self
    where
        T: Into<DockerError>,
    {
        ResourceError::Docker(error.into())
    }
}

#[derive(Debug)]
pub(crate) struct Context<'a, D> {
    /// Id of the resource
    pub(crate) id: Uuid,
    pub(crate) store: &'a mut StateStore,
    pub(crate) device: &'a mut D,
    pub(crate) client: &'a Docker,
    pub(crate) store_dir: &'a std::path::Path,
    pub(crate) policies: &'a ImagePolicyService,
}

/// State of the object for the request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum State {
    // The resource was published and saved to the state file
    Missing,
    // The resource is already present on the device
    Existing,
    // The resource was created and could be recreated again
    Recreatable,
}

impl Display for State {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            State::Missing => write!(f, "Missing"),
            State::Existing => write!(f, "Existing"),
            State::Recreatable => write!(f, "Recreatable"),
        }
    }
}

type Result<T> = std::result::Result<T, ResourceError>;

pub(crate) trait Resource<D>: Sized
where
    D: Client + Send + Sync + 'static,
{
    /// Publish a resource status.
    fn publish(ctx: &mut Context<'_, D>) -> impl Future<Output = Result<()>> + Send;

    /// Check if the resource has `Missing` status in the store.
    fn is_missing(ctx: &Context<'_, D>) -> impl Future<Output = Result<bool>> + Send;

    /// Delete the resource from the store without unsetting Astarte properties.
    fn delete_store(ctx: &mut Context<'_, D>) -> impl Future<Output = Result<()>> + Send;

    /// Unset and delete the resource.
    fn unset(ctx: &mut Context<'_, D>) -> impl Future<Output = Result<()>> + Send;

    /// Clean up the resource: if missing in the store, delete from the store only;
    /// otherwise unset its Astarte property and delete from the store.
    fn clean_up(ctx: &mut Context<'_, D>) -> impl Future<Output = Result<()>> + Send {
        async {
            if Self::is_missing(ctx).await? {
                debug!("resource is missing in store, deleting from store");

                Self::delete_store(ctx).await
            } else {
                Self::unset(ctx).await
            }
        }
    }
}

pub(crate) trait Create<D>: Resource<D>
where
    D: Client + Send + Sync + 'static,
{
    const RESOURCE_NAME: &str;

    /// Fetches and updates the state of the resource
    fn fetch(
        ctx: &mut Context<'_, D>,
    ) -> impl Future<Output = Result<Option<(State, Self)>>> + Send;

    /// Set the resource into an error state and send the event to the cloud.
    fn on_error(
        _ctx: &mut Context<'_, D>,
        _error: &(dyn std::error::Error + Send + Sync),
    ) -> impl Future<Output = ()> + Send;

    fn create(&mut self, ctx: &mut Context<'_, D>) -> impl Future<Output = Result<()>> + Send;

    fn delete(&mut self, ctx: &mut Context<'_, D>) -> impl Future<Output = Result<()>> + Send;

    #[instrument(skip_all, fields(id = %ctx.id))]
    async fn refresh(ctx: &mut Context<'_, D>) -> Result<()> {
        match Self::fetch(ctx).await {
            Ok(Some(_)) => {}
            Ok(None) => {
                warn!("couldn't find {}", Self::RESOURCE_NAME);
            }
            Err(error) => {
                Self::on_error(ctx, &error).await;

                return Err(error);
            }
        }

        Ok(())
    }

    #[instrument(skip_all, fields(id = %ctx.id))]
    async fn up(mut ctx: Context<'_, D>) -> Result<Self> {
        let res = Self::fetch(&mut ctx).await.and_then(|opt| {
            opt.ok_or(ResourceError::Missing {
                id: ctx.id,
                resource: Self::RESOURCE_NAME,
            })
        });
        let (state, mut resource) = Self::handle_error(&mut ctx, res).await?;

        match state {
            State::Recreatable | State::Missing => {
                debug!(%state, "resource creatable, creating it");

                let res = resource.create(&mut ctx).await;
                Self::handle_error(&mut ctx, res).await?;
            }
            State::Existing => {
                debug!(%state, "resource already created");
            }
        }

        Ok(resource)
    }

    #[instrument(skip_all, fields(id = %ctx.id))]
    async fn remove(mut ctx: Context<'_, D>) -> Result<()> {
        let res = Self::fetch(&mut ctx).await.and_then(|opt| {
            opt.ok_or(ResourceError::Missing {
                id: ctx.id,
                resource: Self::RESOURCE_NAME,
            })
        });
        let (state, mut resource) = Self::handle_error(&mut ctx, res).await?;

        match state {
            State::Missing => {
                debug!(%state, "resource already missing");
            }
            State::Existing | State::Recreatable => {
                debug!(%state, "resource found, deleting it");

                let res = resource.delete(&mut ctx).await;
                Self::handle_error(&mut ctx, res).await?;
            }
        }

        Ok(())
    }

    #[instrument(skip_all, fields(id = %ctx.id))]
    async fn down(mut ctx: Context<'_, D>) -> Result<()> {
        Self::remove(Context {
            id: ctx.id,
            store: ctx.store,
            device: ctx.device,
            client: ctx.client,
            store_dir: ctx.store_dir,
            policies: ctx.policies,
        })
        .await?;

        let res = Self::unset(&mut ctx).await;
        Self::handle_error(&mut ctx, res).await?;

        Ok(())
    }

    async fn teardown(mut ctx: Context<'_, D>) -> Result<()> {
        if Self::is_missing(&ctx).await? {
            debug!("resource is missing in store, cleaning up");

            return Self::delete_store(&mut ctx).await;
        }

        Self::down(ctx).await
    }

    /// Utility to handle an error in an operation
    #[inline]
    async fn handle_error<T>(ctx: &mut Context<'_, D>, res: Result<T>) -> Result<T> {
        match res {
            Ok(value) => Ok(value),
            Err(error) => {
                Self::on_error(ctx, &error).await;

                Err(error)
            }
        }
    }
}
