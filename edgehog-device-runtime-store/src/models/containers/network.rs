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

//! Container network models.

use std::fmt::Display;

use diesel::{
    AsChangeset, Associations, HasQuery, Insertable, Queryable, Selectable,
    backend::Backend,
    deserialize::{FromSql, FromSqlRow},
    dsl::exists,
    expression::AsExpression,
    select,
    serialize::{IsNull, ToSql},
    sql_types::Integer,
    sqlite::Sqlite,
};

use crate::{
    conversions::SqlUuid,
    models::{ExistsFilterById, QueryModel},
    schema::containers::networks,
};

/// Container network with driver configuration.
#[derive(Debug, Clone, Insertable, HasQuery, AsChangeset, PartialEq, Eq)]
#[diesel(table_name = crate::schema::containers::networks)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
#[diesel(treat_none_as_default_value = false)]
#[diesel(treat_none_as_null = true)]
pub struct Network {
    /// Unique id received from Edgehog.
    pub id: SqlUuid,
    /// Network id returned by the container engine.
    pub local_id: Option<String>,
    /// Status of the network.
    pub status: NetworkStatus,
    /// Driver to use for the network.
    pub driver: Option<String>,
    /// Mark the network as internal.
    pub internal: Option<bool>,
    /// Enable ipv6 for the network
    pub enable_ipv6: Option<bool>,
    /// Enable ipv4 for the network
    pub enable_ipv4: Option<bool>,
    /// Name of the IPAM driver to use
    pub ipam_driver: Option<String>,
}

impl Network {
    /// Creates a missing [`Network`] placeholder with only its id and [`NetworkStatus::Missing`].
    pub fn missing(id: SqlUuid) -> Self {
        Self {
            id,
            local_id: None,
            status: NetworkStatus::Missing,
            driver: None,
            internal: None,
            enable_ipv6: None,
            enable_ipv4: None,
            ipam_driver: None,
        }
    }
}

impl QueryModel for Network {
    type Table = networks::table;

    type Id = networks::id;

    type ExistsQuery<'a> = ExistsFilterById<'a, Self::Table, Self::Id>;

    fn exists(id: &SqlUuid) -> Self::ExistsQuery<'_> {
        select(exists(Self::find_id(id)))
    }
}

/// Container network with driver configuration.
#[derive(Debug, Clone, Insertable, Queryable, Associations, Selectable, PartialEq, Eq)]
#[diesel(table_name = crate::schema::containers::network_driver_opts)]
#[diesel(belongs_to(Network))]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
#[diesel(treat_none_as_default_value = false)]
pub struct NetworkDriverOpts {
    /// Id of the network.
    pub network_id: SqlUuid,
    /// Name of the driver option
    pub name: String,
    /// Value of the driver option
    pub value: String,
}

/// IPAM pool configuration for a container network.
#[derive(Debug, Clone, Insertable, Queryable, Associations, Selectable, PartialEq, Eq)]
#[diesel(table_name = crate::schema::containers::network_ipam_configs)]
#[diesel(belongs_to(Network))]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
#[diesel(treat_none_as_default_value = false)]
pub struct NetworkIpamConfig {
    /// Id of the network.
    pub network_id: SqlUuid,
    /// Positional index of the IPAM pool configuration.
    pub idx: i64,
    /// Subnet in CIDR format.
    pub subnet: Option<String>,
    /// IP range in CIDR format.
    pub ip_range: Option<String>,
    /// Gateway IP address.
    pub gateway: Option<String>,
}

/// IPAM driver option for a container network.
#[derive(Debug, Clone, Insertable, Queryable, Associations, Selectable, PartialEq, Eq)]
#[diesel(table_name = crate::schema::containers::network_ipam_options)]
#[diesel(belongs_to(Network))]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
#[diesel(treat_none_as_default_value = false)]
pub struct NetworkIpamOption {
    /// Id of the network.
    pub network_id: SqlUuid,
    /// Name of the IPAM driver option.
    pub name: String,
    /// Value of the IPAM driver option.
    pub value: String,
}

/// User-defined label for a container network.
#[derive(Debug, Clone, Insertable, Queryable, Associations, Selectable, PartialEq, Eq)]
#[diesel(table_name = crate::schema::containers::network_labels)]
#[diesel(belongs_to(Network))]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
#[diesel(treat_none_as_default_value = false)]
pub struct NetworkLabel {
    /// Id of the network.
    pub network_id: SqlUuid,
    /// Label key.
    pub key: String,
    /// Label value.
    pub value: String,
}

/// Status of a network.
#[repr(u8)]
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, FromSqlRow, AsExpression,
)]
#[diesel(sql_type = Integer)]
pub enum NetworkStatus {
    /// Received from Edgehog.
    #[default]
    Received = 0,
    /// The network was acknowledged
    Published = 1,
    /// Created on the runtime.
    Created = 2,
    /// Referenced by a container, but the network request has not been received yet.
    Missing = 3,
}

impl Display for NetworkStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NetworkStatus::Received => write!(f, "Received"),
            NetworkStatus::Published => write!(f, "Published"),
            NetworkStatus::Created => write!(f, "Created"),
            NetworkStatus::Missing => write!(f, "Missing"),
        }
    }
}

impl From<NetworkStatus> for i32 {
    fn from(value: NetworkStatus) -> Self {
        (value as u8).into()
    }
}

impl TryFrom<i32> for NetworkStatus {
    type Error = String;

    fn try_from(value: i32) -> Result<Self, Self::Error> {
        match value {
            0 => Ok(NetworkStatus::Received),
            1 => Ok(NetworkStatus::Published),
            2 => Ok(NetworkStatus::Created),
            3 => Ok(NetworkStatus::Missing),
            _ => Err(format!("unrecognized status value {value}")),
        }
    }
}

impl FromSql<Integer, Sqlite> for NetworkStatus {
    fn from_sql(bytes: <Sqlite as Backend>::RawValue<'_>) -> diesel::deserialize::Result<Self> {
        let value = i32::from_sql(bytes)?;

        Self::try_from(value).map_err(Into::into)
    }
}

impl ToSql<Integer, Sqlite> for NetworkStatus {
    fn to_sql<'b>(
        &'b self,
        out: &mut diesel::serialize::Output<'b, '_, Sqlite>,
    ) -> diesel::serialize::Result {
        let val = i32::from(*self);

        out.set_value(val);

        Ok(IsNull::No)
    }
}

#[cfg(test)]
mod tests {
    use super::NetworkStatus;

    #[test]
    fn should_convert_status() {
        let variants = [
            NetworkStatus::Received,
            NetworkStatus::Published,
            NetworkStatus::Created,
            NetworkStatus::Missing,
        ];

        for exp in variants {
            let val = i32::from(exp);

            let status = NetworkStatus::try_from(val).unwrap();

            assert_eq!(status, exp);
        }
    }
}
