// This file is part of Edgehog.
//
// Copyright 2024-2026 SECO Mind Srl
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

//! Persistent stores of the request issued by Astarte and resources created.

use std::ops::Not;

use edgehog_store::db::{self, HandleError};

use crate::requests::BindingError;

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
pub(crate) mod volume;

type Result<T> = std::result::Result<T, StoreError>;

/// Error returned by the [`StateStore`].
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum StoreError {
    /// couldn't parse {ctx} key value {value}
    ParseKeyValue {
        /// Key that couldn't be parsed
        ctx: &'static str,
        /// Value that couldn't be parsed
        value: String,
    },
    /// couldn't parse container port bindings
    PortBinding(#[from] BindingError),
    /// database operation failed
    Handle(#[from] HandleError),
    /// conversion failed, {ctx}
    Conversion {
        /// Context of the error
        ctx: String,
    },
}

/// Handle to persist the state.
///
/// It's a wrapper around the SQLITE database.
#[derive(Debug, Clone)]
pub struct StateStore {
    handle: db::Handle,
}

impl StateStore {
    /// Creates a new state store
    pub fn new(handle: db::Handle) -> Self {
        Self { handle }
    }
}

fn split_key_value(value: &str) -> Option<(&str, Option<&str>)> {
    value.split_once('=').and_then(|(k, v)| {
        if k.is_empty() {
            return None;
        }

        let v = v.is_empty().not().then_some(v);

        Some((k, v))
    })
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use tempfile::TempDir;
    use uuid::Uuid;

    use crate::requests::container::tests::create_container_req;
    use crate::requests::device_mapping::tests::create_device_mapping_req;

    use crate::requests::device_request::tests::create_device_request;
    use crate::requests::env_file::tests::create_env_file_req;
    use crate::requests::file_bind::tests::create_file_bind_req;
    use crate::requests::image::tests::create_image_req;
    use crate::requests::network::tests::create_network_req;
    use crate::requests::secret::tests::create_secret_req;
    use crate::requests::secret_ref::tests::create_secret_ref_req;
    use crate::requests::volume::tests::create_volume_req;
    use crate::requests::{ReqUuid, VecReqUuid, deployment::CreateDeployment};

    use super::*;

    #[test]
    fn should_parse_key_value() {
        let cases = [
            ("device=tmpfs", ("device", Some("tmpfs"))),
            ("o=size=100m,uid=1000", ("o", Some("size=100m,uid=1000"))),
            ("type=tmpfs", ("type", Some("tmpfs"))),
        ];

        for (case, exp) in cases {
            let res = split_key_value(case).unwrap();

            assert_eq!(res, exp);
        }
    }

    #[tokio::test]
    async fn should_create_missing() {
        let tmp = TempDir::with_prefix("create_full_deployment").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let mut store = StateStore::new(handle);

        let deployment_id = ReqUuid(Uuid::new_v4());
        let image = create_image_req(deployment_id.0);
        let volume = create_volume_req(deployment_id.0);
        let network = create_network_req(deployment_id.0);
        let device_mapping = create_device_mapping_req(deployment_id.0);
        let device_request = create_device_request(deployment_id.0);
        let file_bind = create_file_bind_req(deployment_id.0);
        let env_file = create_env_file_req(deployment_id.0);
        let secret = create_secret_req(deployment_id.0);
        let container = create_container_req(
            deployment_id.0,
            &image,
            &volume,
            &network,
            &device_mapping,
            &device_request,
            &file_bind,
            &env_file,
        );
        let secret_ref = create_secret_ref_req(container.id.0, deployment_id.0, secret.id.0);

        let deployment = CreateDeployment {
            id: deployment_id,
            containers: VecReqUuid(vec![container.id]),
        };
        store.create_deployment(deployment).await.unwrap();
        store.create_secret_ref(secret_ref.clone()).await.unwrap();
        assert!(store.is_secret_missing(secret.id.0).await.unwrap());
        assert!(store.find_secret(secret.id.0).await.unwrap().is_none());
        assert!(store.load_secrets_to_publish().await.unwrap().is_empty());

        // Missing container created with Missing status and NULL fields
        assert!(store.is_container_missing(container.id.0).await.unwrap());
        assert!(!store.check_container_exists(container.id.0).await.unwrap());
        assert!(
            store
                .find_container(container.id.0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.load_containers_to_publish().await.unwrap().is_empty());
        assert!(
            store
                .load_deployment_containers(deployment_id.0)
                .await
                .unwrap()
                .unwrap()
                .is_empty()
        );

        store
            .create_container(Box::new(container.clone()))
            .await
            .unwrap();

        // Container is now Received, and all missing resources exist with Missing status
        assert!(!store.is_container_missing(container.id.0).await.unwrap());
        assert!(store.check_container_exists(container.id.0).await.unwrap());
        assert!(store.is_image_missing(image.id.0).await.unwrap());
        assert!(store.is_network_missing(network.id.0).await.unwrap());
        assert!(store.is_volume_missing(volume.id.0).await.unwrap());
        assert!(
            store
                .is_device_mapping_missing(device_mapping.id.0)
                .await
                .unwrap()
        );
        assert!(
            store
                .is_device_request_missing(device_request.id.0)
                .await
                .unwrap()
        );
        assert!(store.is_file_bind_missing(file_bind.id.0).await.unwrap());
        assert!(store.is_env_file_missing(env_file.id.0).await.unwrap());

        assert!(store.find_image(image.id.0).await.unwrap().is_none());
        assert!(store.find_network(network.id.0).await.unwrap().is_none());
        assert!(store.find_volume(volume.id.0).await.unwrap().is_none());
        assert!(!store.check_volume_exists(volume.id.0).await.unwrap());
        assert!(
            store
                .find_file_bind(file_bind.id.0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.find_env_file(env_file.id.0).await.unwrap().is_none());
        assert!(
            store
                .find_container(container.id.0)
                .await
                .unwrap()
                .is_none()
        );
        assert!(store.load_images_to_publish().await.unwrap().is_empty());
        assert!(store.load_networks_to_publish().await.unwrap().is_empty());
        assert!(store.load_volumes_to_publish().await.unwrap().is_empty());
        assert!(
            store
                .load_device_mappings_to_publish()
                .await
                .unwrap()
                .is_empty()
        );
        assert!(
            store
                .load_device_requests_to_publish()
                .await
                .unwrap()
                .is_empty()
        );
        assert!(store.load_file_binds_to_publish().await.unwrap().is_empty());
        assert!(store.load_env_files_to_publish().await.unwrap().is_empty());

        store.create_network(network.clone()).await.unwrap();
        assert!(!store.is_network_missing(network.id.0).await.unwrap());
        assert!(store.find_network(network.id.0).await.unwrap().is_some());

        store.create_volume(volume.clone()).await.unwrap();
        assert!(!store.is_volume_missing(volume.id.0).await.unwrap());
        assert!(store.find_volume(volume.id.0).await.unwrap().is_some());
        assert!(store.check_volume_exists(volume.id.0).await.unwrap());

        store.create_image(image.clone()).await.unwrap();
        assert!(!store.is_image_missing(image.id.0).await.unwrap());
        assert!(store.find_image(image.id.0).await.unwrap().is_some());

        store.create_device_mapping(device_mapping).await.unwrap();
        store.create_device_request(device_request).await.unwrap();
        store.create_file_bind(file_bind).await.unwrap();
        store.create_env_file(env_file).await.unwrap();
        store.create_secret(secret.clone()).await.unwrap();
        assert!(!store.is_secret_missing(secret.id.0).await.unwrap());
        assert!(store.find_secret(secret.id.0).await.unwrap().is_some());

        assert!(
            store
                .find_container(container.id.0)
                .await
                .unwrap()
                .is_some()
        );
        assert!(
            store
                .find_complete_deployment(deployment_id.0)
                .await
                .unwrap()
                .is_some()
        );
    }

    #[tokio::test]
    async fn should_preserve_published_resource_on_duplicate_create() {
        use edgehog_store::models::containers::image::ImageStatus;

        let tmp = TempDir::with_prefix("duplicate_create").unwrap();
        let db_file = tmp.path().join("state.db");
        let db_file = db_file.to_str().unwrap();

        let handle = db::Handle::open(db_file).await.unwrap();
        let store = StateStore::new(handle);

        let deployment_id = Uuid::new_v4();
        let mut image = create_image_req(deployment_id);
        store.create_image(image.clone()).await.unwrap();
        store
            .update_image_status(image.id.0, ImageStatus::Pulled)
            .await
            .unwrap();
        store
            .update_image_local_id(image.id.0, Some("sha256:abc".to_string()))
            .await
            .unwrap();

        // Duplicate CreateImage with different reference must not overwrite Pulled status/local_id
        image.reference = "different:tag".to_string();
        store.create_image(image.clone()).await.unwrap();

        let found = store.find_image(image.id.0).await.unwrap().unwrap();
        assert_eq!(found.image.id.as_deref(), Some("sha256:abc"));
        assert_ne!(found.image.reference, "different:tag");
        assert!(store.load_images_to_publish().await.unwrap().is_empty());
    }
}
