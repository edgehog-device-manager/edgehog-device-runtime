-- Recreate *_missing_* tables
CREATE TABLE IF NOT EXISTS container_missing_images (
    container_id BLOB PRIMARY KEY NOT NULL REFERENCES containers (
        id
    ) ON UPDATE CASCADE ON DELETE CASCADE,
    image_id BLOB NOT NULL
);

CREATE TABLE IF NOT EXISTS container_missing_networks (
    container_id BLOB NOT NULL REFERENCES containers (
        id
    ) ON UPDATE CASCADE ON DELETE CASCADE,
    network_id BLOB NOT NULL,
    PRIMARY KEY (container_id, network_id)
);

CREATE TABLE IF NOT EXISTS container_missing_volumes (
    container_id BLOB NOT NULL REFERENCES containers (
        id
    ) ON UPDATE CASCADE ON DELETE CASCADE,
    volume_id BLOB NOT NULL,
    PRIMARY KEY (container_id, volume_id)
);

CREATE TABLE IF NOT EXISTS container_missing_device_mappings (
    container_id BLOB NOT NULL REFERENCES containers (
        id
    ) ON UPDATE CASCADE ON DELETE CASCADE,
    device_mapping_id BLOB NOT NULL,
    PRIMARY KEY (container_id, device_mapping_id)
);

CREATE TABLE IF NOT EXISTS container_missing_device_requests (
    container_id BLOB NOT NULL REFERENCES containers (
        id
    ) ON UPDATE CASCADE ON DELETE CASCADE,
    device_request_id BLOB NOT NULL,
    PRIMARY KEY (container_id, device_request_id)
);

CREATE TABLE IF NOT EXISTS container_missing_file_binds (
    container_id BLOB NOT NULL REFERENCES containers (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    file_bind_id BLOB NOT NULL,
    PRIMARY KEY (container_id, file_bind_id)
);

CREATE TABLE IF NOT EXISTS container_missing_env_files (
    container_id BLOB NOT NULL REFERENCES containers (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    env_file_id BLOB NOT NULL,
    PRIMARY KEY (container_id, env_file_id)
);

CREATE TABLE IF NOT EXISTS deployment_missing_containers (
    deployment_id BLOB NOT NULL REFERENCES deployments (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    container_id BLOB NOT NULL,
    idx UNSIGNED BIG INT NOT NULL,
    PRIMARY KEY (deployment_id, container_id),
    UNIQUE (deployment_id, idx)
);

-- Move Missing rows back to *_missing_* tables

-- container_missing_images (Missing = 3)
INSERT OR IGNORE INTO container_missing_images (container_id, image_id)
SELECT
    c.id,
    c.image_id
FROM containers AS c
INNER JOIN images AS i ON c.image_id = i.id
WHERE i.status = 3;

-- NULL out containers.image_id BEFORE deleting from images because containers.image_id has ON DELETE CASCADE
UPDATE containers
SET image_id = NULL
WHERE image_id IN (
    SELECT id FROM images
    WHERE status = 3
);

DELETE FROM images
WHERE status = 3;

-- container_missing_networks (Missing = 3)
INSERT OR IGNORE INTO container_missing_networks (container_id, network_id)
SELECT
    cn.container_id,
    cn.network_id
FROM container_networks AS cn
INNER JOIN networks AS n ON cn.network_id = n.id
WHERE n.status = 3;

DELETE FROM container_networks
WHERE network_id IN (
    SELECT id FROM networks
    WHERE status = 3
);

-- Remove network_options referencing missing networks/containers (ON DELETE RESTRICT)
DELETE FROM network_options
WHERE
    network_id IN (
        SELECT id FROM networks
        WHERE status = 3
    )
    OR container_id IN (
        SELECT id FROM containers
        WHERE status = 4
    );

DELETE FROM networks
WHERE status = 3;

-- container_missing_volumes (Missing = 4)
INSERT OR IGNORE INTO container_missing_volumes (container_id, volume_id)
SELECT
    cv.container_id,
    cv.volume_id
FROM container_volumes AS cv
INNER JOIN volumes AS v ON cv.volume_id = v.id
WHERE v.status = 4;

DELETE FROM container_volumes
WHERE volume_id IN (
    SELECT id FROM volumes
    WHERE status = 4
);

DELETE FROM volumes
WHERE status = 4;

-- container_missing_device_mappings (Missing = 2)
INSERT OR IGNORE INTO container_missing_device_mappings (container_id, device_mapping_id)
SELECT
    cdm.container_id,
    cdm.device_mapping_id
FROM container_device_mappings AS cdm
INNER JOIN device_mappings AS dm ON cdm.device_mapping_id = dm.id
WHERE dm.status = 2;

DELETE FROM container_device_mappings
WHERE device_mapping_id IN (
    SELECT id FROM device_mappings
    WHERE status = 2
);

DELETE FROM device_mappings
WHERE status = 2;

-- container_missing_device_requests (Missing = 2)
INSERT OR IGNORE INTO container_missing_device_requests (container_id, device_request_id)
SELECT
    cdr.container_id,
    cdr.device_request_id
FROM container_device_requests AS cdr
INNER JOIN device_requests AS dr ON cdr.device_request_id = dr.id
WHERE dr.status = 2;

DELETE FROM container_device_requests
WHERE device_request_id IN (
    SELECT id FROM device_requests
    WHERE status = 2
);

DELETE FROM device_requests
WHERE status = 2;

-- container_missing_file_binds (Missing = 2)
INSERT OR IGNORE INTO container_missing_file_binds (container_id, file_bind_id)
SELECT
    cfb.container_id,
    cfb.file_bind_id
FROM container_file_binds AS cfb
INNER JOIN file_binds AS fb ON cfb.file_bind_id = fb.id
WHERE fb.status = 2;

DELETE FROM container_file_binds
WHERE file_bind_id IN (
    SELECT id FROM file_binds
    WHERE status = 2
);

DELETE FROM file_binds
WHERE status = 2;

-- container_missing_env_files (Missing = 2)
INSERT OR IGNORE INTO container_missing_env_files (container_id, env_file_id)
SELECT
    cef.container_id,
    cef.env_file_id
FROM container_env_files AS cef
INNER JOIN env_files AS ef ON cef.env_file_id = ef.id
WHERE ef.status = 2;

DELETE FROM container_env_files
WHERE env_file_id IN (
    SELECT id FROM env_files
    WHERE status = 2
);

DELETE FROM env_files
WHERE status = 2;

-- Remove secret_refs referencing missing secrets/containers (ON DELETE RESTRICT)
DELETE FROM secret_refs
WHERE
    secret_id IN (
        SELECT id FROM secrets
        WHERE status = 2
    )
    OR container_id IN (
        SELECT id FROM containers
        WHERE status = 4
    )
    OR status = 2;

DELETE FROM secrets
WHERE status = 2;

-- deployment_missing_containers (Missing = 4)
INSERT OR IGNORE INTO deployment_missing_containers (deployment_id, container_id, idx)
SELECT
    dc.deployment_id,
    dc.container_id,
    dc.idx
FROM deployment_containers AS dc
INNER JOIN containers AS c ON dc.container_id = c.id
WHERE c.status = 4;

DELETE FROM containers
WHERE status = 4;

-- Restore ON DELETE CASCADE on resource-side foreign keys
ALTER TABLE containers ADD COLUMN image_id_v2 BLOB REFERENCES images (
    id
) ON DELETE CASCADE ON UPDATE CASCADE;
UPDATE containers SET image_id_v2 = image_id;
ALTER TABLE containers DROP COLUMN image_id;
ALTER TABLE containers RENAME COLUMN image_id_v2 TO image_id;

CREATE TABLE container_networks_v2 (
    container_id BLOB NOT NULL REFERENCES containers (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    network_id BLOB NOT NULL REFERENCES networks (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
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
    ) ON DELETE CASCADE ON UPDATE CASCADE,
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
    ) ON DELETE CASCADE ON UPDATE CASCADE,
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
    ) ON DELETE CASCADE ON UPDATE CASCADE,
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
    ) ON DELETE CASCADE ON UPDATE CASCADE,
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
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    PRIMARY KEY (container_id, env_file_id)
);
INSERT INTO container_env_files_v2 (container_id, env_file_id)
SELECT
    container_id,
    env_file_id
FROM container_env_files;
DROP TABLE container_env_files;
ALTER TABLE container_env_files_v2 RENAME TO container_env_files;

-- Restore NOT NULL constraints

-- images
UPDATE images SET reference = ''
WHERE reference IS NULL;
ALTER TABLE images ADD COLUMN reference_v2 TEXT NOT NULL DEFAULT '';
UPDATE images SET reference_v2 = reference;
ALTER TABLE images DROP COLUMN reference;
ALTER TABLE images RENAME COLUMN reference_v2 TO reference;

UPDATE images SET pull_policy = 0
WHERE pull_policy IS NULL;
ALTER TABLE images ADD COLUMN pull_policy_v2 INTEGER NOT NULL DEFAULT 0;
UPDATE images SET pull_policy_v2 = pull_policy;
ALTER TABLE images DROP COLUMN pull_policy;
ALTER TABLE images RENAME COLUMN pull_policy_v2 TO pull_policy;

-- networks
UPDATE networks SET driver = ''
WHERE driver IS NULL;
ALTER TABLE networks ADD COLUMN driver_v2 TEXT NOT NULL DEFAULT '';
UPDATE networks SET driver_v2 = driver;
ALTER TABLE networks DROP COLUMN driver;
ALTER TABLE networks RENAME COLUMN driver_v2 TO driver;

UPDATE networks SET internal = FALSE
WHERE internal IS NULL;
ALTER TABLE networks ADD COLUMN internal_v2 BOOLEAN NOT NULL DEFAULT FALSE;
UPDATE networks SET internal_v2 = internal;
ALTER TABLE networks DROP COLUMN internal;
ALTER TABLE networks RENAME COLUMN internal_v2 TO internal;

UPDATE networks SET enable_ipv6 = FALSE
WHERE enable_ipv6 IS NULL;
ALTER TABLE networks ADD COLUMN enable_ipv6_v2 BOOLEAN NOT NULL DEFAULT FALSE;
UPDATE networks SET enable_ipv6_v2 = enable_ipv6;
ALTER TABLE networks DROP COLUMN enable_ipv6;
ALTER TABLE networks RENAME COLUMN enable_ipv6_v2 TO enable_ipv6;

-- volumes
UPDATE volumes SET driver = ''
WHERE driver IS NULL;
ALTER TABLE volumes ADD COLUMN driver_v2 TEXT NOT NULL DEFAULT '';
UPDATE volumes SET driver_v2 = driver;
ALTER TABLE volumes DROP COLUMN driver;
ALTER TABLE volumes RENAME COLUMN driver_v2 TO driver;

UPDATE volumes SET reclaim_policy = 0
WHERE reclaim_policy IS NULL;
ALTER TABLE volumes ADD COLUMN reclaim_policy_v2 INTEGER NOT NULL DEFAULT 0;
UPDATE volumes SET reclaim_policy_v2 = reclaim_policy;
ALTER TABLE volumes DROP COLUMN reclaim_policy;
ALTER TABLE volumes RENAME COLUMN reclaim_policy_v2 TO reclaim_policy;

-- device_mappings
UPDATE device_mappings SET path_on_host = ''
WHERE path_on_host IS NULL;
ALTER TABLE device_mappings ADD COLUMN path_on_host_v2 TEXT NOT NULL DEFAULT '';
UPDATE device_mappings SET path_on_host_v2 = path_on_host;
ALTER TABLE device_mappings DROP COLUMN path_on_host;
ALTER TABLE device_mappings RENAME COLUMN path_on_host_v2 TO path_on_host;

UPDATE device_mappings SET path_in_container = ''
WHERE path_in_container IS NULL;
ALTER TABLE device_mappings ADD COLUMN path_in_container_v2 TEXT NOT NULL DEFAULT '';
UPDATE device_mappings SET path_in_container_v2 = path_in_container;
ALTER TABLE device_mappings DROP COLUMN path_in_container;
ALTER TABLE device_mappings RENAME COLUMN path_in_container_v2 TO path_in_container;

-- file_binds
UPDATE file_binds SET target_id = ''
WHERE target_id IS NULL;
ALTER TABLE file_binds ADD COLUMN target_id_v2 TEXT NOT NULL DEFAULT '';
UPDATE file_binds SET target_id_v2 = target_id;
ALTER TABLE file_binds DROP COLUMN target_id;
ALTER TABLE file_binds RENAME COLUMN target_id_v2 TO target_id;

UPDATE file_binds SET target_type = 0
WHERE target_type IS NULL;
ALTER TABLE file_binds ADD COLUMN target_type_v2 INTEGER NOT NULL DEFAULT 0;
UPDATE file_binds SET target_type_v2 = target_type;
ALTER TABLE file_binds DROP COLUMN target_type;
ALTER TABLE file_binds RENAME COLUMN target_type_v2 TO target_type;

UPDATE file_binds SET mountpoint = ''
WHERE mountpoint IS NULL;
ALTER TABLE file_binds ADD COLUMN mountpoint_v2 TEXT NOT NULL DEFAULT '';
UPDATE file_binds SET mountpoint_v2 = mountpoint;
ALTER TABLE file_binds DROP COLUMN mountpoint;
ALTER TABLE file_binds RENAME COLUMN mountpoint_v2 TO mountpoint;

-- env_files
UPDATE env_files SET target_id = ''
WHERE target_id IS NULL;
ALTER TABLE env_files ADD COLUMN target_id_v2 TEXT NOT NULL DEFAULT '';
UPDATE env_files SET target_id_v2 = target_id;
ALTER TABLE env_files DROP COLUMN target_id;
ALTER TABLE env_files RENAME COLUMN target_id_v2 TO target_id;

UPDATE env_files SET target_type = 0
WHERE target_type IS NULL;
ALTER TABLE env_files ADD COLUMN target_type_v2 INTEGER NOT NULL DEFAULT 0;
UPDATE env_files SET target_type_v2 = target_type;
ALTER TABLE env_files DROP COLUMN target_type;
ALTER TABLE env_files RENAME COLUMN target_type_v2 TO target_type;

-- secrets
UPDATE secrets SET content = X''
WHERE content IS NULL;
ALTER TABLE secrets ADD COLUMN content_v2 BLOB NOT NULL DEFAULT X'';
UPDATE secrets SET content_v2 = content;
ALTER TABLE secrets DROP COLUMN content;
ALTER TABLE secrets RENAME COLUMN content_v2 TO content;
