-- Make non-id/non-status columns nullable on resource tables

-- images
ALTER TABLE images ADD COLUMN reference_v2 TEXT;
UPDATE images SET reference_v2 = reference;
ALTER TABLE images DROP COLUMN reference;
ALTER TABLE images RENAME COLUMN reference_v2 TO reference;

ALTER TABLE images ADD COLUMN pull_policy_v2 INTEGER;
UPDATE images SET pull_policy_v2 = pull_policy;
ALTER TABLE images DROP COLUMN pull_policy;
ALTER TABLE images RENAME COLUMN pull_policy_v2 TO pull_policy;

-- networks
ALTER TABLE networks ADD COLUMN driver_v2 TEXT;
UPDATE networks SET driver_v2 = driver;
ALTER TABLE networks DROP COLUMN driver;
ALTER TABLE networks RENAME COLUMN driver_v2 TO driver;

ALTER TABLE networks ADD COLUMN internal_v2 BOOLEAN;
UPDATE networks SET internal_v2 = internal;
ALTER TABLE networks DROP COLUMN internal;
ALTER TABLE networks RENAME COLUMN internal_v2 TO internal;

ALTER TABLE networks ADD COLUMN enable_ipv6_v2 BOOLEAN;
UPDATE networks SET enable_ipv6_v2 = enable_ipv6;
ALTER TABLE networks DROP COLUMN enable_ipv6;
ALTER TABLE networks RENAME COLUMN enable_ipv6_v2 TO enable_ipv6;

-- volumes
ALTER TABLE volumes ADD COLUMN driver_v2 TEXT;
UPDATE volumes SET driver_v2 = driver;
ALTER TABLE volumes DROP COLUMN driver;
ALTER TABLE volumes RENAME COLUMN driver_v2 TO driver;

ALTER TABLE volumes ADD COLUMN reclaim_policy_v2 INTEGER;
UPDATE volumes SET reclaim_policy_v2 = reclaim_policy;
ALTER TABLE volumes DROP COLUMN reclaim_policy;
ALTER TABLE volumes RENAME COLUMN reclaim_policy_v2 TO reclaim_policy;

-- device_mappings
ALTER TABLE device_mappings ADD COLUMN path_on_host_v2 TEXT;
UPDATE device_mappings SET path_on_host_v2 = path_on_host;
ALTER TABLE device_mappings DROP COLUMN path_on_host;
ALTER TABLE device_mappings RENAME COLUMN path_on_host_v2 TO path_on_host;

ALTER TABLE device_mappings ADD COLUMN path_in_container_v2 TEXT;
UPDATE device_mappings SET path_in_container_v2 = path_in_container;
ALTER TABLE device_mappings DROP COLUMN path_in_container;
ALTER TABLE device_mappings RENAME COLUMN path_in_container_v2 TO path_in_container;

-- file_binds
ALTER TABLE file_binds ADD COLUMN target_id_v2 TEXT;
UPDATE file_binds SET target_id_v2 = target_id;
ALTER TABLE file_binds DROP COLUMN target_id;
ALTER TABLE file_binds RENAME COLUMN target_id_v2 TO target_id;

ALTER TABLE file_binds ADD COLUMN target_type_v2 INTEGER;
UPDATE file_binds SET target_type_v2 = target_type;
ALTER TABLE file_binds DROP COLUMN target_type;
ALTER TABLE file_binds RENAME COLUMN target_type_v2 TO target_type;

ALTER TABLE file_binds ADD COLUMN mountpoint_v2 TEXT;
UPDATE file_binds SET mountpoint_v2 = mountpoint;
ALTER TABLE file_binds DROP COLUMN mountpoint;
ALTER TABLE file_binds RENAME COLUMN mountpoint_v2 TO mountpoint;

-- env_files
ALTER TABLE env_files ADD COLUMN target_id_v2 TEXT;
UPDATE env_files SET target_id_v2 = target_id;
ALTER TABLE env_files DROP COLUMN target_id;
ALTER TABLE env_files RENAME COLUMN target_id_v2 TO target_id;

ALTER TABLE env_files ADD COLUMN target_type_v2 INTEGER;
UPDATE env_files SET target_type_v2 = target_type;
ALTER TABLE env_files DROP COLUMN target_type;
ALTER TABLE env_files RENAME COLUMN target_type_v2 TO target_type;

-- secrets
ALTER TABLE secrets ADD COLUMN content_v2 BLOB;
UPDATE secrets SET content_v2 = content;
ALTER TABLE secrets DROP COLUMN content;
ALTER TABLE secrets RENAME COLUMN content_v2 TO content;

-- Migrate missing resources into original tables and drop *_missing_* tables

-- container_missing_images -> images (Missing = 3)
INSERT OR IGNORE INTO images (id, status)
SELECT DISTINCT
    image_id,
    3 AS status
FROM container_missing_images;

UPDATE containers
SET
    image_id = (
        SELECT container_missing_images.image_id
        FROM container_missing_images
        WHERE container_missing_images.container_id = containers.id
    )
WHERE id IN (SELECT container_id FROM container_missing_images);

DROP TABLE container_missing_images;

-- container_missing_networks -> networks (Missing = 3)
INSERT OR IGNORE INTO networks (id, status)
SELECT DISTINCT
    network_id,
    3 AS status
FROM container_missing_networks;

INSERT OR IGNORE INTO container_networks (container_id, network_id)
SELECT
    container_id,
    network_id
FROM container_missing_networks;

DROP TABLE container_missing_networks;

-- container_missing_volumes -> volumes (Missing = 4)
INSERT OR IGNORE INTO volumes (id, status)
SELECT DISTINCT
    volume_id,
    4 AS status
FROM container_missing_volumes;

INSERT OR IGNORE INTO container_volumes (container_id, volume_id)
SELECT
    container_id,
    volume_id
FROM container_missing_volumes;

DROP TABLE container_missing_volumes;

-- container_missing_device_mappings -> device_mappings (Missing = 2)
INSERT OR IGNORE INTO device_mappings (id, status)
SELECT DISTINCT
    device_mapping_id,
    2 AS status
FROM container_missing_device_mappings;

INSERT OR IGNORE INTO container_device_mappings (container_id, device_mapping_id)
SELECT
    container_id,
    device_mapping_id
FROM container_missing_device_mappings;

DROP TABLE container_missing_device_mappings;

-- container_missing_device_requests -> device_requests (Missing = 2)
INSERT OR IGNORE INTO device_requests (id, status)
SELECT DISTINCT
    device_request_id,
    2 AS status
FROM container_missing_device_requests;

INSERT OR IGNORE INTO container_device_requests (container_id, device_request_id)
SELECT
    container_id,
    device_request_id
FROM container_missing_device_requests;

DROP TABLE container_missing_device_requests;

-- container_missing_file_binds -> file_binds (Missing = 2)
INSERT OR IGNORE INTO file_binds (id, status)
SELECT DISTINCT
    file_bind_id,
    2 AS status
FROM container_missing_file_binds;

INSERT OR IGNORE INTO container_file_binds (container_id, file_bind_id)
SELECT
    container_id,
    file_bind_id
FROM container_missing_file_binds;

DROP TABLE container_missing_file_binds;

-- container_missing_env_files -> env_files (Missing = 2)
INSERT OR IGNORE INTO env_files (id, status)
SELECT DISTINCT
    env_file_id,
    2 AS status
FROM container_missing_env_files;

INSERT OR IGNORE INTO container_env_files (container_id, env_file_id)
SELECT
    container_id,
    env_file_id
FROM container_missing_env_files;

DROP TABLE container_missing_env_files;

-- deployment_missing_containers -> containers (Missing = 4)
INSERT OR IGNORE INTO containers (id, status)
SELECT DISTINCT
    container_id,
    4 AS status
FROM deployment_missing_containers;

INSERT OR IGNORE INTO deployment_containers (deployment_id, container_id, idx)
SELECT
    deployment_id,
    container_id,
    idx
FROM deployment_missing_containers;

DROP TABLE deployment_missing_containers;

-- Change resource-side foreign keys from ON DELETE CASCADE to ON DELETE RESTRICT
ALTER TABLE containers ADD COLUMN image_id_v2 BLOB REFERENCES images (
    id
) ON DELETE RESTRICT ON UPDATE CASCADE;
UPDATE containers SET image_id_v2 = image_id;
ALTER TABLE containers DROP COLUMN image_id;
ALTER TABLE containers RENAME COLUMN image_id_v2 TO image_id;

CREATE TABLE container_networks_v2 (
    container_id BLOB NOT NULL REFERENCES containers (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    network_id BLOB NOT NULL REFERENCES networks (
        id
    ) ON DELETE RESTRICT ON UPDATE CASCADE,
    PRIMARY KEY (container_id, network_id)
);
INSERT INTO container_networks_v2 (container_id, network_id)
SELECT
    container_id,
    network_id
FROM container_networks;
DROP TABLE container_networks;
ALTER TABLE container_networks_v2 RENAME TO container_networks;

CREATE TABLE container_volumes_v2 (
    container_id BLOB NOT NULL REFERENCES containers (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    volume_id BLOB NOT NULL REFERENCES volumes (
        id
    ) ON DELETE RESTRICT ON UPDATE CASCADE,
    PRIMARY KEY (container_id, volume_id)
);
INSERT INTO container_volumes_v2 (container_id, volume_id)
SELECT
    container_id,
    volume_id
FROM container_volumes;
DROP TABLE container_volumes;
ALTER TABLE container_volumes_v2 RENAME TO container_volumes;

CREATE TABLE container_device_mappings_v2 (
    container_id BLOB NOT NULL REFERENCES containers (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    device_mapping_id BLOB NOT NULL REFERENCES device_mappings (
        id
    ) ON DELETE RESTRICT ON UPDATE CASCADE,
    PRIMARY KEY (container_id, device_mapping_id)
);
INSERT INTO container_device_mappings_v2 (container_id, device_mapping_id)
SELECT
    container_id,
    device_mapping_id
FROM container_device_mappings;
DROP TABLE container_device_mappings;
ALTER TABLE container_device_mappings_v2 RENAME TO container_device_mappings;

CREATE TABLE container_device_requests_v2 (
    container_id BLOB NOT NULL REFERENCES containers (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    device_request_id BLOB NOT NULL REFERENCES device_requests (
        id
    ) ON DELETE RESTRICT ON UPDATE CASCADE,
    PRIMARY KEY (container_id, device_request_id)
);
INSERT INTO container_device_requests_v2 (container_id, device_request_id)
SELECT
    container_id,
    device_request_id
FROM container_device_requests;
DROP TABLE container_device_requests;
ALTER TABLE container_device_requests_v2 RENAME TO container_device_requests;

CREATE TABLE container_file_binds_v2 (
    container_id BLOB NOT NULL REFERENCES containers (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    file_bind_id BLOB NOT NULL REFERENCES file_binds (
        id
    ) ON DELETE RESTRICT ON UPDATE CASCADE,
    PRIMARY KEY (container_id, file_bind_id)
);
INSERT INTO container_file_binds_v2 (container_id, file_bind_id)
SELECT
    container_id,
    file_bind_id
FROM container_file_binds;
DROP TABLE container_file_binds;
ALTER TABLE container_file_binds_v2 RENAME TO container_file_binds;

CREATE TABLE container_env_files_v2 (
    container_id BLOB NOT NULL REFERENCES containers (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    env_file_id BLOB NOT NULL REFERENCES env_files (
        id
    ) ON DELETE RESTRICT ON UPDATE CASCADE,
    PRIMARY KEY (container_id, env_file_id)
);
INSERT INTO container_env_files_v2 (container_id, env_file_id)
SELECT
    container_id,
    env_file_id
FROM container_env_files;
DROP TABLE container_env_files;
ALTER TABLE container_env_files_v2 RENAME TO container_env_files;
