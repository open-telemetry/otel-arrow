-- Copyright The OpenTelemetry Authors
-- SPDX-License-Identifier: Apache-2.0

CREATE DATABASE receiver_fixture CHARACTER SET utf8mb4 COLLATE utf8mb4_bin;
USE receiver_fixture;
SET time_zone = '+00:00';

CREATE TABLE scalar_events (
  event_id BIGINT NOT NULL PRIMARY KEY,
  payload VARCHAR(32) NOT NULL
);
INSERT INTO scalar_events VALUES
  (-9223372036854775808, 'minimum'), (-1, 'negative'), (0, 'zero'),
  (1, 'positive'), (9223372036854775807, 'maximum');

CREATE TABLE composite_events (
  event_ts TIMESTAMP(6) NOT NULL,
  event_id BIGINT NOT NULL,
  payload VARCHAR(32) NOT NULL,
  PRIMARY KEY (event_ts, event_id)
);
INSERT INTO composite_events VALUES
  ('2026-10-05 00:00:01.000000', -1, 'tie-negative'),
  ('2026-10-05 00:00:01.000000', 0, 'tie-zero'),
  ('2026-10-05 00:00:01.000000', 1, 'tie-positive'),
  ('2026-10-05 00:00:01.000001', 2, 'next-microsecond'),
  ('2026-10-05 00:00:02.123456', 3, 'next-second');

CREATE TABLE snapshot_rows (row_id INT PRIMARY KEY, label VARCHAR(32), value INT);
INSERT INTO snapshot_rows VALUES (1, 'duplicate', 7), (2, 'duplicate', 7), (3, NULL, NULL);

CREATE TABLE exact_types (
  row_id INT PRIMARY KEY,
  signed_value BIGINT, unsigned_value BIGINT UNSIGNED,
  decimal_value DECIMAL(65,30), bit_value BIT(9), bool_value BOOLEAN,
  text_value TEXT, binary_value VARBINARY(8), date_value DATE,
  time_value TIME(6), datetime_value DATETIME(6), timestamp_value TIMESTAMP(6),
  json_value JSON, null_value VARCHAR(8)
);
INSERT INTO exact_types VALUES (
  1, -9223372036854775808, 18446744073709551615,
  '12345678901234567890123456789012345.123456789012345678901234567890',
  b'101010101', TRUE, CONVERT(0xF09F8C8D USING utf8mb4), X'00FF800A',
  '2000-02-29', '-12:34:56.123456', '1000-01-01 00:00:00.123456',
  '2026-10-05 00:00:02.123456',
  '{"wide":18446744073709551615,"decimal":"0.12345678901234567890"}', NULL
);

CREATE TABLE oversize_rows (row_id INT PRIMARY KEY, payload LONGBLOB);
INSERT INTO oversize_rows VALUES (1, REPEAT('x', 1048577));

-- Deliberately invalid temporal values, raw bytes, and an unsupported type.
-- This changes only the provisioning session, not the server's strict defaults.
SET SESSION sql_mode = 'STRICT_TRANS_TABLES,NO_ENGINE_SUBSTITUTION';
CREATE TABLE invalid_values (
  row_id INT PRIMARY KEY, zero_date DATE, zero_datetime DATETIME(6),
  raw_bytes VARBINARY(2), geometry_value GEOMETRY
);
INSERT INTO invalid_values VALUES
  (1, '0000-00-00', '0000-00-00 00:00:00', X'FFFE', ST_GeomFromText('POINT(1 2)'));
