CREATE TABLE IF NOT EXISTS network_options (
    id BLOB PRIMARY KEY NOT NULL,
    container_id BLOB NOT NULL
    REFERENCES containers (id) ON DELETE RESTRICT ON UPDATE CASCADE,
    network_id BLOB NOT NULL
    REFERENCES networks (id) ON DELETE RESTRICT ON UPDATE CASCADE,
    status INTEGER NOT NULL,
    ipv4_address TEXT,
    ipv6_address TEXT,
    mac_address TEXT,
    gw_priority BIGINT,
    gateway TEXT,
    ip_address TEXT,
    ip_prefix_len INTEGER,
    ipv6_gateway TEXT,
    global_ipv6_address TEXT,
    global_ipv6_prefix_len BIGINT,

    UNIQUE (network_id, container_id)
);

CREATE TABLE IF NOT EXISTS network_options_link_local_ips (
    network_options_id BLOB NOT NULL
    REFERENCES network_options (id) ON DELETE CASCADE ON UPDATE CASCADE,
    ip TEXT NOT NULL,
    PRIMARY KEY (network_options_id, ip)
);

CREATE TABLE IF NOT EXISTS network_options_links (
    network_options_id BLOB NOT NULL
    REFERENCES network_options (id) ON DELETE CASCADE ON UPDATE CASCADE,
    link TEXT NOT NULL,
    PRIMARY KEY (network_options_id, link)
);

CREATE TABLE IF NOT EXISTS network_options_aliases (
    network_options_id BLOB NOT NULL
    REFERENCES network_options (id) ON DELETE CASCADE ON UPDATE CASCADE,
    alias TEXT NOT NULL,
    PRIMARY KEY (network_options_id, alias)
);

CREATE TABLE IF NOT EXISTS network_options_dns_names (
    network_options_id BLOB NOT NULL
    REFERENCES network_options (id) ON DELETE CASCADE ON UPDATE CASCADE,
    dns_name TEXT NOT NULL,
    PRIMARY KEY (network_options_id, dns_name)
);

CREATE TABLE IF NOT EXISTS network_options_driver_opts (
    network_options_id BLOB NOT NULL
    REFERENCES network_options (id) ON DELETE CASCADE ON UPDATE CASCADE,
    option_key TEXT NOT NULL,
    option_value TEXT NOT NULL,
    PRIMARY KEY (network_options_id, option_key)
);
