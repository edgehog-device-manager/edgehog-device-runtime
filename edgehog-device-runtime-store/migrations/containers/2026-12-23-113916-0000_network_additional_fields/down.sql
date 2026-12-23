DROP TABLE network_labels;
DROP TABLE network_ipam_options;
DROP TABLE network_ipam_configs;

ALTER TABLE networks DROP COLUMN ipam_driver;
ALTER TABLE networks DROP COLUMN enable_ipv4;
