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

//! Persisted job serialization for container housekeeping requests.

use edgehog_store::conversions::SqlUuid;
use edgehog_store::models::job::Job;
use edgehog_store::models::job::job_type::JobType;
use edgehog_store::models::job::status::JobStatus;
use eyre::{Context, eyre};
use uuid::Uuid;

use super::interface::SystemPruneRequest;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Request {
    SystemPrune(SystemPrune),
}

impl TryFrom<Request> for Job {
    type Error = eyre::Report;

    fn try_from(value: Request) -> Result<Self, Self::Error> {
        match value {
            Request::SystemPrune(prune) => Job::try_from(prune),
        }
    }
}

impl TryFrom<Job> for Request {
    type Error = eyre::Report;

    fn try_from(value: Job) -> Result<Self, Self::Error> {
        match ContainerJobTag::try_from(value.tag)? {
            ContainerJobTag::SystemPrune => SystemPrune::try_from(value).map(Request::SystemPrune),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub(crate) enum ContainerJobTag {
    SystemPrune = 0,
}

impl From<ContainerJobTag> for i32 {
    fn from(value: ContainerJobTag) -> Self {
        value as i32
    }
}

impl TryFrom<i32> for ContainerJobTag {
    type Error = eyre::Report;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(ContainerJobTag::SystemPrune),
            _ => Err(eyre!("unrecognized container job tag {value}")),
        }
    }
}

/// Persisted system prune request.
#[derive(Debug, Clone, Copy, PartialEq, Eq, minicbor::Encode, minicbor::Decode)]
pub(crate) struct SystemPrune {
    #[cbor(skip)]
    pub(crate) id: Uuid,
    #[n(0)]
    pub(crate) image: bool,
    #[n(1)]
    pub(crate) container: bool,
}

impl SystemPrune {
    const SERIALIZED_VERSION: i32 = 0;
}

impl TryFrom<&SystemPruneRequest> for SystemPrune {
    type Error = eyre::Report;

    fn try_from(value: &SystemPruneRequest) -> Result<Self, Self::Error> {
        let id = Uuid::parse_str(&value.request_id).wrap_err("could not parse requestId")?;

        Ok(Self {
            id,
            image: value.image.unwrap_or(false),
            container: value.container.unwrap_or(false),
        })
    }
}

impl TryFrom<SystemPrune> for Job {
    type Error = eyre::Report;

    fn try_from(value: SystemPrune) -> Result<Self, Self::Error> {
        let data = minicbor::to_vec(value).wrap_err("couldn't encode system prune request")?;

        Ok(Job {
            id: SqlUuid::new(value.id),
            job_type: JobType::Containers,
            status: JobStatus::default(),
            version: SystemPrune::SERIALIZED_VERSION,
            tag: ContainerJobTag::SystemPrune.into(),
            data,
            schedule_at: None,
        })
    }
}

impl TryFrom<Job> for SystemPrune {
    type Error = eyre::Report;

    fn try_from(value: Job) -> Result<Self, Self::Error> {
        let Job {
            id,
            job_type,
            status,
            version,
            tag,
            data,
            schedule_at,
        } = value;

        debug_assert_eq!(job_type, JobType::Containers);
        debug_assert_eq!(status, JobStatus::InProgress);
        debug_assert_eq!(tag, i32::from(ContainerJobTag::SystemPrune));
        debug_assert_eq!(version, Self::SERIALIZED_VERSION);
        debug_assert!(schedule_at.is_none());

        let mut this: Self =
            minicbor::decode(&data).wrap_err("couldn't decode system prune request")?;

        this.id = *id;

        Ok(this)
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use rstest::{Context, rstest};

    use crate::tests::{Hexdump, with_insta};

    use super::*;

    #[test]
    fn try_from_request_event() {
        let id = "6389218e-0e05-4587-96e3-3e6e2b522a2b";
        let req = SystemPruneRequest {
            request_id: id.to_string(),
            image: Some(true),
            container: None,
        };

        let parsed = SystemPrune::try_from(&req).unwrap();

        assert_eq!(
            parsed,
            SystemPrune {
                id: id.parse().unwrap(),
                image: true,
                container: false,
            }
        );
    }

    #[test]
    fn job_roundtrip() {
        let req = SystemPrune {
            id: "6389218e-0e05-4587-96e3-3e6e2b522a2b".parse().unwrap(),
            image: true,
            container: true,
        };

        let mut job = Job::try_from(Request::SystemPrune(req)).unwrap();
        let data = job.data.clone();

        assert_eq!(job.id, req.id.into());
        assert_eq!(job.job_type, JobType::Containers);
        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.version, 0);
        assert_eq!(job.tag, i32::from(ContainerJobTag::SystemPrune));
        assert!(job.schedule_at.is_none());

        job.status = JobStatus::InProgress;

        let res = Request::try_from(job).unwrap();

        assert_eq!(res, Request::SystemPrune(req));

        with_insta!({
            insta::assert_snapshot!(Hexdump(data));
        });
    }

    #[rstest]
    #[case(ContainerJobTag::SystemPrune)]
    fn job_tag_roundtrip(#[context] ctx: Context, #[case] value: ContainerJobTag) {
        let buf = i32::from(value);

        let res = ContainerJobTag::try_from(buf).unwrap();

        assert_eq!(res, value);

        with_insta!({
            let name = format!("{}_{}", ctx.name, ctx.case.unwrap());

            insta::assert_snapshot!(name, format!("{value:?} = {}", buf));
        });
    }
}
