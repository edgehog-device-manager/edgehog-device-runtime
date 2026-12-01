// This file is part of Edgehog.
//
// Copyright 2026 SECO Mind Srl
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

//! Docker system disk usage and pruning operations.

use std::collections::HashMap;
use std::path::PathBuf;

use bollard::query_parameters::{
    DataUsageOptionsBuilder, ListContainersOptionsBuilder, ListImagesOptionsBuilder,
    PruneContainersOptions, PruneImagesOptionsBuilder,
};
use tracing::{debug, instrument};

use crate::Docker;
#[cfg(feature = "__mock")]
use crate::client::*;
use crate::container::ContainerError;
use crate::error::DockerError;
use crate::image::ImageError;

impl Docker {
    /// Returns Docker's persistent root directory (`DockerRootDir`, e.g. `/var/lib/docker`).
    #[instrument(skip(self))]
    pub async fn root_dir(&self) -> Result<Option<PathBuf>, DockerError> {
        let info = self.client.info().await.map_err(DockerError::Info)?;

        Ok(info
            .docker_root_dir
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from))
    }

    /// Returns total bytes used by Docker images and containers.
    ///
    /// Uses `/system/df` (`image_usage.total_size + container_usage.total_size`), falling back to
    /// `list_images(all=true)` + `list_containers(all=true, size=true)` if both `df` fields are
    /// `None` (for compatibility with Docker API versions < 1.52).
    #[instrument(skip(self))]
    pub async fn space_used(&self) -> Result<u64, DockerError> {
        let options = DataUsageOptionsBuilder::new()
            ._type(vec!["container".to_string(), "image".to_string()])
            .build();

        let df = self
            .client
            .df(Some(options))
            .await
            .map_err(DockerError::DataUsage)?;

        if df.image_usage.is_some() || df.container_usage.is_some() {
            let images = df
                .image_usage
                .and_then(|u| u.total_size)
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0);
            let containers = df
                .container_usage
                .and_then(|u| u.total_size)
                .and_then(|v| u64::try_from(v).ok())
                .unwrap_or(0);

            return Ok(images.saturating_add(containers));
        }

        debug!("df usage fields absent, falling back to list_images and list_containers");

        let images_opts = ListImagesOptionsBuilder::new().all(true).build();
        let images = self
            .client
            .list_images(Some(images_opts))
            .await
            .map_err(ImageError::List)?;
        let images_size = images
            .into_iter()
            .filter_map(|img| u64::try_from(img.size).ok())
            .fold(0u64, u64::saturating_add);

        let containers_opts = ListContainersOptionsBuilder::new()
            .all(true)
            .size(true)
            .build();
        let containers = self
            .client
            .list_containers(Some(containers_opts))
            .await
            .map_err(DockerError::DataUsage)?;
        let containers_size = containers
            .into_iter()
            .filter_map(|c| c.size_rw.and_then(|v| u64::try_from(v).ok()))
            .fold(0u64, u64::saturating_add);

        Ok(images_size.saturating_add(containers_size))
    }

    /// Prunes stopped containers and returns reclaimed space in bytes.
    #[instrument(skip(self))]
    pub async fn prune_containers(&self) -> Result<u64, DockerError> {
        let resp = self
            .client
            .prune_containers(None::<PruneContainersOptions>)
            .await
            .map_err(ContainerError::Prune)?;

        debug!(
            deleted = resp.containers_deleted.as_ref().map_or(0, Vec::len),
            reclaimed = ?resp.space_reclaimed,
            "pruned containers"
        );

        Ok(resp
            .space_reclaimed
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(0))
    }

    /// Prunes all unused images (`dangling=false`) and returns reclaimed space in bytes.
    #[instrument(skip(self))]
    pub async fn prune_images(&self) -> Result<u64, DockerError> {
        let filters = HashMap::from([("dangling", vec!["false"])]);
        let options = PruneImagesOptionsBuilder::new().filters(&filters).build();

        let resp = self
            .client
            .prune_images(Some(options))
            .await
            .map_err(ImageError::Prune)?;

        debug!(
            deleted = resp.images_deleted.as_ref().map_or(0, Vec::len),
            reclaimed = ?resp.space_reclaimed,
            "pruned unused images"
        );

        Ok(resp
            .space_reclaimed
            .and_then(|v| u64::try_from(v).ok())
            .unwrap_or(0))
    }
}

#[cfg(all(test, feature = "__mock"))]
mod tests {
    use bollard::models::{
        ContainerPruneResponse, ContainerSummary, ContainersDiskUsage, ImagePruneResponse,
        ImageSummary, ImagesDiskUsage, SystemDataUsageResponse, SystemInfo,
    };
    use mockall::predicate;
    use pretty_assertions::assert_eq;

    use super::*;
    use crate::client::Client;
    use crate::docker_mock;

    #[tokio::test]
    async fn root_dir_returns_configured_path() {
        let docker = docker_mock!({
            let mut mock = Client::new();
            mock.expect_info().once().returning(|| {
                Ok(SystemInfo {
                    docker_root_dir: Some("/var/lib/docker".to_string()),
                    ..Default::default()
                })
            });
            mock
        });

        let dir = docker.root_dir().await.unwrap();
        assert_eq!(dir, Some(PathBuf::from("/var/lib/docker")));
    }

    #[tokio::test]
    async fn root_dir_ignores_empty_string() {
        let docker = docker_mock!({
            let mut mock = Client::new();
            mock.expect_info().once().returning(|| {
                Ok(SystemInfo {
                    docker_root_dir: Some(String::new()),
                    ..Default::default()
                })
            });
            mock
        });

        let dir = docker.root_dir().await.unwrap();
        assert_eq!(dir, None);
    }

    #[tokio::test]
    async fn space_used_from_df() {
        let docker = docker_mock!({
            let mut mock = Client::new();
            mock.expect_df()
                .once()
                .withf(|opt| {
                    opt.as_ref().is_some_and(|o| {
                        o._type.as_deref() == Some(&["container".to_string(), "image".to_string()])
                    })
                })
                .returning(|_| {
                    Ok(SystemDataUsageResponse {
                        image_usage: Some(ImagesDiskUsage {
                            total_size: Some(1_000_000),
                            ..Default::default()
                        }),
                        container_usage: Some(ContainersDiskUsage {
                            total_size: Some(250_000),
                            ..Default::default()
                        }),
                        ..Default::default()
                    })
                });
            mock
        });

        let used = docker.space_used().await.unwrap();
        assert_eq!(used, 1_250_000);
    }

    #[tokio::test]
    async fn space_used_fallback_when_df_fields_none() {
        let docker = docker_mock!({
            let mut mock = Client::new();
            mock.expect_df()
                .once()
                .returning(|_| Ok(SystemDataUsageResponse::default()));
            mock.expect_list_images()
                .once()
                .withf(|opt| opt.as_ref().is_some_and(|o| o.all))
                .returning(|_| {
                    Ok(vec![
                        ImageSummary {
                            size: 400_000,
                            ..Default::default()
                        },
                        ImageSummary {
                            size: -1,
                            ..Default::default()
                        },
                    ])
                });
            mock.expect_list_containers()
                .once()
                .withf(|opt| opt.as_ref().is_some_and(|o| o.all && o.size))
                .returning(|_| {
                    Ok(vec![
                        ContainerSummary {
                            size_rw: Some(50_000),
                            ..Default::default()
                        },
                        ContainerSummary {
                            size_rw: None,
                            ..Default::default()
                        },
                    ])
                });
            mock
        });

        let used = docker.space_used().await.unwrap();
        assert_eq!(used, 450_000);
    }

    #[tokio::test]
    async fn prune_containers_returns_reclaimed() {
        let docker = docker_mock!({
            let mut mock = Client::new();
            mock.expect_prune_containers()
                .once()
                .with(predicate::eq(None))
                .returning(|_| {
                    Ok(ContainerPruneResponse {
                        containers_deleted: Some(vec!["c1".to_string()]),
                        space_reclaimed: Some(12_345),
                    })
                });
            mock
        });

        let reclaimed = docker.prune_containers().await.unwrap();
        assert_eq!(reclaimed, 12_345);
    }

    #[tokio::test]
    async fn prune_images_sets_dangling_false_filter() {
        let docker = docker_mock!({
            let mut mock = Client::new();
            mock.expect_prune_images()
                .once()
                .withf(|opt| {
                    opt.as_ref()
                        .and_then(|o| o.filters.as_ref())
                        .and_then(|f| f.get("dangling"))
                        .is_some_and(|v| v == &["false".to_string()])
                })
                .returning(|_| {
                    Ok(ImagePruneResponse {
                        images_deleted: None,
                        space_reclaimed: Some(98_765),
                    })
                });
            mock
        });

        let reclaimed = docker.prune_images().await.unwrap();
        assert_eq!(reclaimed, 98_765);
    }
}
