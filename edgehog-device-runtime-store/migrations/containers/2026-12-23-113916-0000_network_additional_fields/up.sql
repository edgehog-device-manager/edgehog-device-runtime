ALTER TABLE networks ADD COLUMN enable_ipv4 BOOLEAN;
ALTER TABLE networks ADD COLUMN ipam_driver TEXT;

CREATE TABLE IF NOT EXISTS network_ipam_configs (
    network_id BLOB NOT NULL REFERENCES networks (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    idx UNSIGNED BIG INT NOT NULL,
    subnet TEXT,
    ip_range TEXT,
    gateway TEXT,
    PRIMARY KEY (network_id, idx)
);

CREATE TABLE IF NOT EXISTS network_ipam_options (
    network_id BLOB NOT NULL REFERENCES networks (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    name TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (network_id, name)
);

CREATE TABLE IF NOT EXISTS network_labels (
    network_id BLOB NOT NULL REFERENCES networks (
        id
    ) ON DELETE CASCADE ON UPDATE CASCADE,
    'key' TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (network_id, 'key')
);
