CREATE DATABASE `shop`;

CREATE TABLE `shop`.`customer` (
    `id` Int32,
    `name` String DEFAULT 'n/a' COMMENT 'Customer''s name',
    `referrer_id` Nullable(Int32)
)
ENGINE = MergeTree
ORDER BY (`id`);

CREATE TABLE `shop`.`order line` (
    `order_id` Int32,
    `line` Int32,
    `customer_id` Nullable(Int32)
)
ENGINE = MergeTree
ORDER BY (`order_id`, `line`);

ALTER TABLE `shop`.`customer` ADD COLUMN `email` Nullable(String);

ALTER TABLE `shop`.`customer` MODIFY COLUMN `email` Nullable(FixedString(200));

ALTER TABLE `shop`.`customer` MODIFY COLUMN `email` FixedString(200) DEFAULT 'x';

ALTER TABLE `shop`.`customer` RENAME COLUMN `email` TO `mail`;

ALTER TABLE `shop`.`customer` DROP COLUMN `mail`;

-- not supported: indexes in ClickHouse

-- not supported: foreign keys in ClickHouse

-- not supported: dropping a foreign key in ClickHouse

-- not supported: indexes in ClickHouse

RENAME TABLE `shop`.`order line` TO `shop`.`order_line`;

CREATE VIEW `shop`.`customer_names` AS
SELECT `name` FROM `shop`.`customer`;

DROP VIEW `shop`.`customer_names`;

DROP TABLE `shop`.`order_line`;

DROP TABLE `shop`.`customer`;

DROP DATABASE `shop`;

