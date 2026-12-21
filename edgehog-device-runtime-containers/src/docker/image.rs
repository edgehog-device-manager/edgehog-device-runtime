// This file is part of Edgehog.
//
// Copyright 2023, 2024, 2026 SECO Mind Srl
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

//! Handle the calls to manage an Image.

use std::{
    fmt::{Debug, Display},
    hash::Hash,
    ops::{Deref, DerefMut},
    str::FromStr,
};

use base64::Engine;
use bollard::{
    auth::DockerCredentials,
    errors::Error as BollardError,
    models::{ImageDeleteResponseItem, ImageInspect},
    query_parameters::{
        CreateImageOptions, InspectImageOptions, RemoveImageOptions, TagImageOptions,
    },
};
use futures::{TryStreamExt, future};
use sigstore::registry::OciReference;
use tracing::{debug, error, info, instrument, trace, warn};

use crate::client::*;

/// Error for the image operations.
#[non_exhaustive]
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum ImageError {
    /// couldn't pull the image
    Pull(#[source] BollardError),
    /// couldn't tag the pulled image
    Tag(#[source] BollardError),
    /// couldn't inspect the image
    Inspect(#[source] BollardError),
    /// couldn't remove image
    Remove(#[source] BollardError),
    /// couldn't remove image in use by container
    ImageInUse(#[source] BollardError),
    /// couldn't list the images
    List(#[source] BollardError),
    /// couldn't prune unused images
    Prune(#[source] BollardError),
    /// couldn't convert container summary
    Convert(#[from] ConversionError),
    /// couldn't decode the registry auth
    RegistryAuth(#[from] RegistryAuthError),
    /// invalid OCI image reference `{0}`
    InvalidReference(String),
}

/// Error while decoding the Registry Authentication.
///
/// It should be a url safe base64 encoded JSON with padding
#[non_exhaustive]
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum RegistryAuthError {
    /// couldn't base64 decode the registry auth
    Base64(#[from] base64::DecodeError),
    /// couldn't decode the registry auth JSON
    Json(#[from] serde_json::Error),
}

/// Error for the converting a value to an [`Image`]
#[non_exhaustive]
#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum ConversionError {
    /// couldn't get tag from untagged image
    UntaggedImage,
    /// couldn't extract the tag for the image
    MissingTag,
}

/// Unique identifier for an image
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct ImageId {
    /// Id of the crated image.
    pub id: Option<String>,
    /// Reference to the image that we need to pull.
    pub reference: String,
}

impl ImageId {
    fn id_or_ref(&self) -> &str {
        match &self.id {
            Some(id) => {
                debug!("using image id {id}");

                id.as_str()
            }
            None => {
                debug!("using image reference {}", self.reference);

                self.reference.as_ref()
            }
        }
    }

    fn update(&mut self, id: String) {
        let old = self.id.replace(id);

        debug!(?old, "replaced");
    }

    pub(crate) async fn inspect(
        &mut self,
        client: &Client,
    ) -> Result<Option<ImageInspect>, ImageError> {
        // We need to account to the case that we have an incorrect id, but it exists another
        // image with the correct reference
        if let Some(id) = self.id.clone() {
            debug!("inspecting by id");

            let response = self.inspect_with(client, &id).await?;

            if response.is_some() {
                return Ok(response);
            }
        }

        self.inspect_with(client, &self.reference.to_string()).await
    }

    /// Inspect a docker image.
    ///
    /// See the [Docker API reference](https://docs.docker.com/engine/api/v1.43/#tag/Image/operation/ImageInspect)
    #[instrument(skip(self, client))]
    async fn inspect_with(
        &mut self,
        client: &Client,
        name: &str,
    ) -> Result<Option<ImageInspect>, ImageError> {
        let opt: Option<InspectImageOptions> = None;
        let res = client.inspect_image(name, opt).await;

        trace!("received response {res:?}");

        // Check if the image was not found
        let inspect = match res {
            Ok(inspect) => inspect,
            Err(BollardError::DockerResponseServerError {
                status_code: 404,
                message,
            }) => {
                trace!("image not found: {message}");

                return Ok(None);
            }
            Err(err) => return Err(ImageError::Inspect(err)),
        };

        if let Some(id) = &inspect.id {
            self.update(id.clone());
        }

        trace!("inspected image: {inspect:?}");

        Ok(Some(inspect))
    }
}

impl Display for ImageId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if let Some(id) = &self.id {
            write!(f, "id: {id}, ")?;
        }

        write!(f, "reference: {}", self.reference)
    }
}

/// Docker image struct.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) struct Image {
    image_id: ImageId,
    /// Authentication to the registry.
    ///
    /// See <https://docs.docker.com/reference/api/engine/version/v1.43/#section/Authentication>
    /// for more information.
    pub(crate) registry_auth: Option<String>,
}

impl Image {
    /// Create an image with tag and repo.
    pub fn new(
        id: Option<String>,
        reference: impl Into<String>,
        registry_auth: Option<String>,
    ) -> Self {
        Self {
            image_id: ImageId {
                id,
                reference: reference.into(),
            },
            registry_auth,
        }
    }

    pub(crate) fn docker_credentials(
        &self,
    ) -> Result<Option<DockerCredentials>, RegistryAuthError> {
        self.registry_auth
            .as_ref()
            .map(|auth| {
                trace!("decoding registry credentials");

                base64::engine::general_purpose::URL_SAFE
                    .decode(auth)
                    .map_err(RegistryAuthError::Base64)
                    .and_then(|json| {
                        trace!("deserializing registry credentials");

                        serde_json::from_slice::<DockerCredentials>(&json)
                            .map_err(RegistryAuthError::Json)
                    })
            })
            .transpose()
    }

    /// Pull the docker image struct.
    ///
    /// See the [Docker API reference](https://docs.docker.com/engine/api/v1.43/#tag/Image/operation/ImageCreate)
    #[instrument(skip_all, fields(image = self.id_or_ref()))]
    pub async fn pull(&mut self, client: &Client) -> Result<Option<ImageInspect>, ImageError> {
        let options = CreateImageOptions::from(&*self);

        debug!("Creating the {}", self);

        let auth = self.docker_credentials()?;

        client
            .create_image(Some(options), None, auth)
            .try_for_each(|create_info| {
                trace!("creating image: {:?}", create_info);

                if let Some(err) = create_info.error_detail {
                    error!(
                        "create {self} error details with code {:?} and message: {:?}",
                        err.code, err.message
                    );
                }

                future::ready(Ok(()))
            })
            .await
            .map_err(ImageError::Pull)?;

        // Set the id and check the errors
        let inspect_image = self.inspect(client).await?;

        info!("{} created", self);

        Ok(inspect_image)
    }

    /// Pulls the Docker image pinned to `verified_digest` (`sha256:...`) and tags it locally as
    /// `self.reference` when `self.reference` is a tag reference, preventing TOCTOU tag-swapping
    /// between signature verification and layer download.
    #[instrument(skip_all, fields(image = self.id_or_ref(), %verified_digest))]
    pub async fn pull_pinned(
        &mut self,
        client: &Client,
        verified_digest: &str,
    ) -> Result<Option<ImageInspect>, ImageError> {
        let parsed = OciReference::from_str(self.reference.trim())
            .map_err(|_| ImageError::InvalidReference(self.reference.clone()))?;
        let pinned_from_image = OciReference::with_digest(
            parsed.registry().to_string(),
            parsed.repository().to_string(),
            verified_digest.to_string(),
        )
        .whole();
        let local_tag = parsed.digest().is_none().then(|| parsed.tag()).flatten();

        let options = CreateImageOptions {
            from_image: Some(pinned_from_image.clone()),
            ..Default::default()
        };

        debug!(%pinned_from_image, "pulling digest-pinned image for {}", self);

        let auth = self.docker_credentials()?;

        client
            .create_image(Some(options), None, auth)
            .try_for_each(|create_info| {
                trace!("creating image: {:?}", create_info);

                if let Some(err) = create_info.error_detail {
                    error!(
                        "create {self} error details with code {:?} and message: {:?}",
                        err.code, err.message
                    );
                }

                future::ready(Ok(()))
            })
            .await
            .map_err(ImageError::Pull)?;

        if let Some(tag) = local_tag {
            let repo = format!("{}/{}", parsed.registry(), parsed.repository());
            client
                .tag_image(
                    &pinned_from_image,
                    Some(TagImageOptions {
                        repo: Some(repo),
                        tag: Some(tag.to_string()),
                    }),
                )
                .await
                .map_err(ImageError::Tag)?;
        }

        let inspect_image = self.inspect(client).await?;

        info!("{} created from verified digest {}", self, verified_digest);

        Ok(inspect_image)
    }

    /// Remove an image and it's parents.
    ///
    /// See the [Docker API reference](https://docs.docker.com/engine/api/v1.43/#tag/Image/operation/ImageDelete)
    #[instrument(skip_all, fields(image = self.id_or_ref()))]
    pub async fn remove(
        &mut self,
        client: &Client,
    ) -> Result<Option<Vec<ImageDeleteResponseItem>>, ImageError> {
        let id = self.id_or_ref();

        debug!("removing {self}");

        let res = client
            .remove_image(id, None::<RemoveImageOptions>, self.docker_credentials()?)
            .await;

        match res {
            Ok(delete_res) => {
                info!("removed {self}");

                self.image_id.id = None;

                Ok(Some(delete_res))
            }
            Err(BollardError::DockerResponseServerError {
                status_code: 404,
                message,
            }) => {
                warn!("image not found: {message}");

                Ok(None)
            }
            Err(BollardError::DockerResponseServerError {
                status_code: 409,
                message,
            }) => {
                error!("cannot remove image in use: {}", &message);

                // We need to unpack and repack the struct to access the fields
                Err(ImageError::ImageInUse(
                    BollardError::DockerResponseServerError {
                        status_code: 409,
                        message,
                    },
                ))
            }
            Err(err) => Err(ImageError::Remove(err)),
        }
    }
}

impl Deref for Image {
    type Target = ImageId;

    fn deref(&self) -> &Self::Target {
        &self.image_id
    }
}

impl DerefMut for Image {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.image_id
    }
}

impl Display for Image {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Image{{{}}}", self.image_id)
    }
}

impl From<&Image> for CreateImageOptions {
    fn from(value: &Image) -> Self {
        let mut reference = value.reference.clone();

        let image_name = reference
            .rsplit_once('/')
            .map(|(_, image_name)| image_name)
            .unwrap_or(&reference);

        if !(image_name.contains(":") || image_name.contains('@')) {
            reference += ":latest";
        }

        CreateImageOptions {
            from_image: Some(reference),
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use mockall::predicate;
    use uuid::Uuid;

    use super::*;

    use crate::docker_mock;

    #[tokio::test]
    async fn pull_hello_world() {
        let docker = docker_mock!(Client::connect_with_local_defaults().unwrap(), {
            use futures::{StreamExt, stream};
            let mut mock = Client::new();
            let mut seq = mockall::Sequence::new();

            mock.expect_create_image()
                .withf(|option, _, _| {
                    option
                        .as_ref()
                        .and_then(|opt| opt.from_image.as_ref())
                        .is_some_and(|img| img == "hello-world:latest")
                })
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _, _| stream::empty().boxed());

            mock.expect_inspect_image()
                .with(predicate::eq( "hello-world:latest"), predicate::always())
                .once()
                .in_sequence(&mut seq)
                .returning(|_,_| {
                    Ok(bollard::models::ImageInspect {
                    id: Some(
                        "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a".to_string(),
                    ),
                    ..Default::default()
                })
                });

            mock
        });

        let mut image = Image::new(None, "hello-world:latest", None);

        image
            .pull(&docker)
            .await
            .expect("error while pulling the image");
    }

    #[tokio::test]
    async fn pull_pinned_tags_when_reference_has_no_digest_and_skips_tag_when_already_pinned() {
        let verified_digest =
            "sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

        // 1. Tag reference: pulls repo@digest, calls tag_image(repo, tag), then inspects
        let docker_tag = docker_mock!(Client::connect_with_local_defaults().unwrap(), {
            use futures::{StreamExt, stream};
            let mut mock = Client::new();
            let mut seq = mockall::Sequence::new();

            let expected_from = format!("quay.io/my-org/app@{verified_digest}");
            mock.expect_create_image()
                .withf(move |option, _, _| {
                    option.as_ref().and_then(|opt| opt.from_image.as_deref())
                        == Some(expected_from.as_str())
                })
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _, _| stream::empty().boxed());

            let expected_tag_src = format!("quay.io/my-org/app@{verified_digest}");
            mock.expect_tag_image()
                .withf(move |img, opts| {
                    img == expected_tag_src
                        && opts.as_ref().and_then(|o| o.repo.as_deref())
                            == Some("quay.io/my-org/app")
                        && opts.as_ref().and_then(|o| o.tag.as_deref()) == Some("2.0")
                })
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _| Ok(()));

            mock.expect_inspect_image()
                .withf(|name, _| name == "quay.io/my-org/app:2.0")
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _| {
                    Ok(ImageInspect {
                        id: Some("sha256:pinned-local".to_string()),
                        ..Default::default()
                    })
                });

            mock
        });

        let mut tagged_image = Image::new(None, "quay.io/my-org/app:2.0", None);
        tagged_image
            .pull_pinned(&docker_tag, verified_digest)
            .await
            .unwrap();

        // 2. Digest reference: pulls repo@digest and skips tag_image
        let digest_ref = format!("quay.io/my-org/app@{verified_digest}");
        let docker_digest = docker_mock!(Client::connect_with_local_defaults().unwrap(), {
            use futures::{StreamExt, stream};
            let mut mock = Client::new();
            let mut seq = mockall::Sequence::new();

            let expected_from = digest_ref.clone();
            mock.expect_create_image()
                .withf(move |option, _, _| {
                    option.as_ref().and_then(|opt| opt.from_image.as_deref())
                        == Some(expected_from.as_str())
                })
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _, _| stream::empty().boxed());

            mock.expect_tag_image().never();

            let expected_inspect = digest_ref.clone();
            mock.expect_inspect_image()
                .withf(move |name, _| name == expected_inspect)
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _| {
                    Ok(ImageInspect {
                        id: Some("sha256:pinned-local".to_string()),
                        ..Default::default()
                    })
                });

            mock
        });

        let mut digest_image = Image::new(None, digest_ref, None);
        digest_image
            .pull_pinned(&docker_digest, verified_digest)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn inspect_hello_world() {
        let docker = docker_mock!(Client::connect_with_local_defaults().unwrap(), {
            use futures::{StreamExt, stream};
            let mut mock = Client::new();
            let mut seq = mockall::Sequence::new();

            mock.expect_create_image()
                .withf(|options, _, _| {
                    options
                        .as_ref()
                        .and_then(|opt| opt.from_image.as_ref())
                        .is_some_and(|img| img == "hello-world:latest")
                })
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _, _| stream::empty().boxed());

            mock.expect_inspect_image()
                .with(predicate::eq( "hello-world:latest"), predicate::always())
                .once()
                .in_sequence(&mut seq)
                .returning(|_,_| {
                    Ok(ImageInspect {
                        id: Some(
                            "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a".to_string(),
                        ),
                        ..Default::default()
                    })
                });

            mock.expect_inspect_image()
                .with(predicate::eq(  "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a"), predicate::always())
                .once()
                .in_sequence(&mut seq)
                .returning(|_,_| {
                    Ok(ImageInspect {
                        id: Some(
                            "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a".to_string(),
                        ),
                        ..Default::default()
                    })
                });

            mock
        });

        let mut image = Image::new(None, "hello-world:latest", None);

        image.pull(&docker).await.expect("failed to poll image");

        let inspect = image
            .inspect(&docker)
            .await
            .expect("failed to inspect image")
            .expect("image not found");

        assert_eq!(inspect.id, image.image_id.id);
    }

    #[tokio::test]
    async fn inspect_not_found() {
        // Random image name
        let name = Uuid::now_v7();

        let docker = docker_mock!(Client::connect_with_local_defaults().unwrap(), {
            let mut mock = Client::new();
            let mut seq = mockall::Sequence::new();

            mock.expect_inspect_image()
                .with(predicate::eq(name.to_string()), predicate::always())
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _| Err(crate::tests::not_found_response()));

            mock
        });

        let mut image = Image::new(None, name, None);

        let inspect = image
            .inspect(&docker)
            .await
            .expect("failed to inspect image");

        assert_eq!(inspect, None);
    }

    #[tokio::test]
    async fn remove_image() {
        let docker = docker_mock!(Client::connect_with_local_defaults().unwrap(), {
            use futures::{StreamExt, stream};

            let mut mock = Client::new();
            let mut seq = mockall::Sequence::new();

            mock.expect_create_image()
                .withf(|option, _, _| {
                    option
                        .as_ref()
                        .and_then(|opt| opt.from_image.as_ref())
                        .is_some_and(|from_image| from_image == "alpine:edge")
                })
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _, _| stream::empty().boxed());

            mock.expect_inspect_image()
                .with(predicate::eq("alpine:edge"), predicate::always())
                .once()
                .in_sequence(&mut seq)
                .returning(|_,_| {
                    Ok(ImageInspect {
                        id: Some(
                            "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a".to_string(),
                        ),
                        repo_tags: Some(vec![
                            "hello-world:latest".to_string(),
                            "hello-world:linux".to_string(),
                        ]),
                        ..Default::default()
                    })
                });

            mock.expect_remove_image()
                .withf(|name, _, _| {
                    name
                        == "sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a"
                })
                .once()
                .returning(|_, _, _| {
                    Ok(vec![
                        ImageDeleteResponseItem {
                            untagged: Some("alpine:edge".to_string()),
                            deleted: None,
                        },
                        ImageDeleteResponseItem {
                            untagged: None,
                            deleted: Some("sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a".to_string()),
                        },
                    ])
                });

            mock
        });

        let mut image = Image::new(None, "alpine:edge", None);

        image.pull(&docker).await.expect("failed to pull");

        let res = image
            .clone()
            .remove(&docker)
            .await
            .expect("error removing")
            .expect("none response");

        assert!(
            res.iter()
                .filter_map(|i| i.untagged.as_deref())
                .any(|untagged| untagged == "alpine:edge"
                    || untagged == "docker.io/library/alpine:edge"),
            "no untagged in {res:?}"
        );
        let id = image.image_id.id.unwrap();
        assert!(
            res.iter()
                .filter_map(|i| i.deleted.as_deref())
                // This is different between docker and podman
                .any(|deleted| id.ends_with(deleted)),
            "no deleted {id} in {res:?}"
        );
    }

    #[tokio::test]
    async fn remove_image_not_found() {
        // Random image name
        let name = Uuid::now_v7();

        let docker = docker_mock!(Client::connect_with_local_defaults().unwrap(), {
            let mut mock = Client::new();
            let mut seq = mockall::Sequence::new();

            mock.expect_remove_image()
                .with(
                    predicate::eq(name.to_string()),
                    predicate::eq(None),
                    predicate::eq(None),
                )
                .once()
                .in_sequence(&mut seq)
                .returning(|_, _, _| Err(crate::tests::not_found_response()));

            mock
        });

        let mut image = Image::new(None, name, None);

        let res = image.remove(&docker).await.expect("error removing");
        assert_eq!(res, None);
    }

    #[test]
    fn should_decode_auth() {
        let image = Image {
            image_id: ImageId {
                id: None,
                reference: "alpine".to_string(),
            },
            registry_auth: Some(
                "eyJ1c2VybmFtZSI6InVzZXIiLCJwYXNzd29yZCI6InBhc3N3ZCJ9Cg==".to_string(),
            ),
        };

        let exp = DockerCredentials {
            username: Some("user".to_string()),
            password: Some("passwd".to_string()),
            ..Default::default()
        };
        let cred = image.docker_credentials().unwrap().unwrap();
        assert_eq!(cred, exp)
    }

    #[test]
    fn create_image_options_from_image() {
        let cases = [
            ("alpine", "alpine:latest"),
            ("alpine:latest", "alpine:latest"),
            ("alpine:3.18", "alpine:3.18"),
            ("library/alpine", "library/alpine:latest"),
            ("library/alpine:3.18", "library/alpine:3.18"),
            (
                "registry.example.com/alpine",
                "registry.example.com/alpine:latest",
            ),
            (
                "registry.example.com:5000/alpine",
                "registry.example.com:5000/alpine:latest",
            ),
            (
                "registry.example.com:5000/alpine:3.18",
                "registry.example.com:5000/alpine:3.18",
            ),
            (
                "registry.example.com:5000/org/alpine",
                "registry.example.com:5000/org/alpine:latest",
            ),
            (
                "alpine@sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a",
                "alpine@sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a",
            ),
            (
                "registry.example.com:5000/alpine@sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a",
                "registry.example.com:5000/alpine@sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a",
            ),
            (
                "registry.example.com:5000/alpine:3.18@sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a",
                "registry.example.com:5000/alpine:3.18@sha256:d2c94e258dcb3c5ac2798d32e1249e42ef01cba4841c2234249495f87264ac5a",
            ),
        ];

        for (input, expected) in cases {
            let image = Image::new(None, input, None);
            let options = CreateImageOptions::from(&image);

            assert_eq!(
                options.from_image.unwrap(),
                expected,
                "failed for input: {input}"
            );
        }
    }
}
