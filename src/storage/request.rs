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

//! Housekeeping task for the FileTransfer

use std::borrow::Cow;
use std::path::Path;

use edgehog_store::conversions::SqlUuid;
use edgehog_store::models::job::Job;
use edgehog_store::models::job::job_type::JobType;
use edgehog_store::models::job::status::JobStatus;
use eyre::{Context, OptionExt, eyre};
use uuid::Uuid;

use crate::jobs::derive;
use crate::storage::interface::ActionType;

use super::StorageJobTag;
use super::interface;

/// File delete request.
#[derive(Debug, minicbor::Encode, minicbor::Decode)]
pub(crate) struct Delete {
    #[cbor(skip)]
    pub(crate) id: Uuid,
    #[cbor(n(0), with = "derive::uuid")]
    pub(crate) file_id: Uuid,
    #[n(1)]
    pub(crate) force: bool,
}

impl Delete {
    const SERIALIZED_VERSION: i32 = 0;

    pub(crate) fn id(&self) -> FileStorageId {
        FileStorageId {
            id: self.id,
            ty: ActionType::Delete,
        }
    }
}

impl TryFrom<&interface::DeleteFile> for Delete {
    type Error = eyre::Report;

    fn try_from(value: &interface::DeleteFile) -> Result<Self, Self::Error> {
        let interface::DeleteFile { id, file_id, force } = value;

        let id = Uuid::parse_str(id).wrap_err("could not parse id")?;
        let file_id = Uuid::parse_str(file_id).wrap_err("could not parse file_id")?;

        Ok(Self {
            id,
            file_id,
            force: force.unwrap_or(false),
        })
    }
}

impl TryFrom<&Job> for Delete {
    type Error = eyre::Report;

    fn try_from(value: &Job) -> Result<Self, Self::Error> {
        let Job {
            id,
            job_type,
            status,
            version,
            tag,
            schedule_at,
            data,
        } = value;

        debug_assert_eq!(*job_type, JobType::FileStorage);
        debug_assert_eq!(*status, JobStatus::InProgress);
        debug_assert_eq!(*tag, i32::from(StorageJobTag::Delete));
        debug_assert_eq!(*version, Self::SERIALIZED_VERSION);
        debug_assert_eq!(*schedule_at, None);

        let mut this: Self = minicbor::decode(data)?;

        this.id = **id;

        Ok(this)
    }
}

impl TryFrom<Delete> for Job {
    type Error = eyre::Report;

    fn try_from(value: Delete) -> Result<Self, Self::Error> {
        let data = minicbor::to_vec(&value).wrap_err("couldn't encode download request")?;

        Ok(Job {
            id: SqlUuid::new(value.id),
            job_type: JobType::FileStorage,
            status: JobStatus::default(),
            version: Delete::SERIALIZED_VERSION,
            tag: StorageJobTag::Delete.into(),
            data,
            schedule_at: None,
        })
    }
}

#[derive(Clone, Debug)]
pub(crate) struct FileStorageId {
    pub(crate) id: Uuid,
    pub(crate) ty: ActionType,
}

/// Checkpoint stage of a persisted file move job.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, minicbor::Encode, minicbor::Decode)]
#[cbor(index_only)]
pub(crate) enum MoveStage {
    /// Source has not yet been copied and published to the destination.
    #[default]
    #[n(0)]
    Copy,
    /// Destination has been updated and published; only source cleanup remains.
    #[n(1)]
    CleanupSource,
}

/// File move request.
#[derive(Debug, Clone, PartialEq, Eq, minicbor::Encode, minicbor::Decode)]
pub(crate) struct Move {
    #[cbor(skip)]
    pub(crate) id: Uuid,
    #[cbor(n(0), with = "derive::uuid")]
    pub(crate) source: Uuid,
    #[cbor(n(1), with = "derive::uuid")]
    pub(crate) destination: Uuid,
    #[n(2)]
    pub(crate) force: bool,
    #[n(3)]
    pub(crate) stage: MoveStage,
}

impl Move {
    const SERIALIZED_VERSION: i32 = 0;

    pub(crate) fn id(&self) -> FileStorageId {
        FileStorageId {
            id: self.id,
            ty: ActionType::Move,
        }
    }

    pub(crate) fn encode_data(&self) -> eyre::Result<Vec<u8>> {
        minicbor::to_vec(self).wrap_err("couldn't encode move request")
    }
}

impl TryFrom<&interface::MoveFile> for Move {
    type Error = eyre::Report;

    fn try_from(value: &interface::MoveFile) -> Result<Self, Self::Error> {
        let interface::MoveFile {
            id,
            source,
            destination,
            force,
        } = value;

        let id = Uuid::parse_str(id).wrap_err("could not parse id")?;
        let source = Uuid::parse_str(source).wrap_err("could not parse source")?;
        let destination = Uuid::parse_str(destination).wrap_err("could not parse destination")?;

        eyre::ensure!(
            source != destination,
            "source and destination file IDs must be different"
        );

        Ok(Self {
            id,
            source,
            destination,
            force: force.unwrap_or(false),
            stage: MoveStage::Copy,
        })
    }
}

impl<'a> TryFrom<&'a Job> for Move {
    type Error = eyre::Report;

    fn try_from(value: &'a Job) -> Result<Self, Self::Error> {
        let Job {
            id,
            job_type,
            status,
            version,
            tag,
            schedule_at,
            data,
        } = value;

        debug_assert_eq!(*job_type, JobType::FileStorage);
        debug_assert_eq!(*status, JobStatus::InProgress);
        debug_assert_eq!(*tag, i32::from(StorageJobTag::Move));
        debug_assert_eq!(*version, Self::SERIALIZED_VERSION);
        debug_assert_eq!(*schedule_at, None);

        let mut this: Self = minicbor::decode(data).wrap_err("couldn't decode move request")?;

        this.id = **id;

        Ok(this)
    }
}

impl TryFrom<Move> for Job {
    type Error = eyre::Report;

    fn try_from(value: Move) -> Result<Self, Self::Error> {
        let data = value.encode_data()?;

        Ok(Job {
            id: SqlUuid::new(value.id),
            job_type: JobType::FileStorage,
            status: JobStatus::default(),
            version: Move::SERIALIZED_VERSION,
            tag: StorageJobTag::Move.into(),
            data,
            schedule_at: None,
        })
    }
}

#[derive(Debug)]
pub(crate) enum StorageJob {
    Delete(Delete),
    Move(Move),
}

impl StorageJob {
    pub(crate) fn id(&self) -> FileStorageId {
        match self {
            StorageJob::Delete(delete) => delete.id(),
            StorageJob::Move(mv) => mv.id(),
        }
    }
}

impl<'a> TryFrom<&'a Job> for StorageJob {
    type Error = eyre::Report;

    fn try_from(value: &'a Job) -> Result<Self, Self::Error> {
        match StorageJobTag::try_from(value.tag)? {
            StorageJobTag::CleanUp => Err(eyre!("cleanup job shouldn't be handled here")),
            StorageJobTag::Delete => Delete::try_from(value).map(StorageJob::Delete),
            StorageJobTag::Move => Move::try_from(value).map(StorageJob::Move),
        }
    }
}

/// File cleanup job.
#[derive(Debug, minicbor::Encode, minicbor::Decode)]
pub(crate) struct CleanUp<'a> {
    #[cbor(skip)]
    pub(crate) id: Uuid,
    #[cbor(skip)]
    pub(crate) schedule_at: i64,
    #[n(0)]
    pub(crate) file_path: Cow<'a, Path>,
}

impl<'a> CleanUp<'a> {
    const SERIALIZED_VERSION: i32 = 0;
}

impl<'a> TryFrom<&'a Job> for CleanUp<'a> {
    type Error = eyre::Report;

    fn try_from(value: &'a Job) -> Result<Self, Self::Error> {
        let Job {
            id,
            job_type,
            status,
            version,
            tag,
            schedule_at,
            data,
        } = value;

        debug_assert_eq!(*job_type, JobType::FileStorage);
        debug_assert_eq!(*status, JobStatus::InProgress);
        debug_assert_eq!(*tag, i32::from(StorageJobTag::CleanUp));
        debug_assert_eq!(*version, Self::SERIALIZED_VERSION);

        let mut this: Self = minicbor::decode(data)?;

        this.id = **id;
        this.schedule_at = schedule_at.ok_or_eyre("missing schedule_at field")?;

        Ok(this)
    }
}

impl<'a> TryFrom<CleanUp<'a>> for Job {
    type Error = eyre::Report;

    fn try_from(value: CleanUp) -> Result<Self, Self::Error> {
        let data = minicbor::to_vec(&value)?;

        Ok(Job {
            id: SqlUuid::from(value.id),
            job_type: JobType::FileStorage,
            status: JobStatus::Pending,
            version: CleanUp::SERIALIZED_VERSION,
            tag: StorageJobTag::CleanUp.into(),
            schedule_at: Some(value.schedule_at),
            data,
        })
    }
}

#[cfg(test)]
mod tests {
    use pretty_assertions::assert_eq;
    use rstest::{Context, rstest};

    use crate::tests::{Hexdump, with_insta};

    use super::*;

    #[test]
    fn move_try_from_event() {
        let req = interface::MoveFile {
            id: Uuid::from_u128(0).to_string(),
            source: Uuid::from_u128(1).to_string(),
            destination: Uuid::from_u128(2).to_string(),
            force: None,
        };

        let mv = Move::try_from(&req).unwrap();
        assert_eq!(
            mv,
            Move {
                id: Uuid::from_u128(0),
                source: Uuid::from_u128(1),
                destination: Uuid::from_u128(2),
                force: false,
                stage: MoveStage::Copy,
            }
        );

        let same_ids = interface::MoveFile {
            id: Uuid::from_u128(0).to_string(),
            source: Uuid::from_u128(1).to_string(),
            destination: Uuid::from_u128(1).to_string(),
            force: Some(true),
        };
        let _ = Move::try_from(&same_ids).unwrap_err();

        let bad_uuid = interface::MoveFile {
            id: "not-a-uuid".to_string(),
            source: Uuid::from_u128(1).to_string(),
            destination: Uuid::from_u128(2).to_string(),
            force: Some(false),
        };
        let _ = Move::try_from(&bad_uuid).unwrap_err();
    }

    #[rstest]
    #[case(MoveStage::Copy)]
    #[case(MoveStage::CleanupSource)]
    fn move_job_roundtrip(#[context] ctx: Context, #[case] stage: MoveStage) {
        let mv = Move {
            id: Uuid::from_u128(0),
            source: Uuid::from_u128(1),
            destination: Uuid::from_u128(2),
            force: true,
            stage,
        };

        let mut job = Job::try_from(mv.clone()).unwrap();
        assert_eq!(job.id, mv.id.into());
        assert_eq!(job.job_type, JobType::FileStorage);
        assert_eq!(job.status, JobStatus::Pending);
        assert_eq!(job.version, 0);
        assert_eq!(job.tag, i32::from(StorageJobTag::Move));
        assert!(job.schedule_at.is_none());

        job.status = JobStatus::InProgress;
        let decoded = Move::try_from(&job).unwrap();
        assert_eq!(decoded, mv);

        with_insta!({
            let name = format!("{}_{}", ctx.name, ctx.case.unwrap());

            insta::assert_snapshot!(name, Hexdump(job.data));
        });
    }
}
