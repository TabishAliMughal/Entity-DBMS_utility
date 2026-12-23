CREATE DATABASE `shop`;

CREATE TABLE `shop`.`customer` (
    `id` INT NOT NULL AUTO_INCREMENT,
    `name` VARCHAR(80) NOT NULL DEFAULT 'n/a' COMMENT 'Customer''s name',
    `referrer_id` INT NULL,
    PRIMARY KEY (`id`),
    CONSTRAINT `fk_customer_referrer` FOREIGN KEY (`referrer_id`) REFERENCES `shop`.`customer` (`id`)
);
CREATE UNIQUE INDEX `ix_customer_name` ON `shop`.`customer` (`name`, `id` DESC);

CREATE TABLE `shop`.`order line` (
    `order_id` INT NOT NULL,
    `line` INT NOT NULL,
    `customer_id` INT NULL,
    PRIMARY KEY (`order_id`, `line`),
    CHECK (`line` > 0)
);

ALTER TABLE `shop`.`customer` ADD COLUMN `email` VARCHAR(80) NULL;

ALTER TABLE `shop`.`customer` MODIFY COLUMN `email` VARCHAR(200) NULL;

ALTER TABLE `shop`.`customer` MODIFY COLUMN `email` VARCHAR(200) NOT NULL DEFAULT 'x';

ALTER TABLE `shop`.`customer` RENAME COLUMN `email` TO `mail`;

ALTER TABLE `shop`.`customer` DROP COLUMN `mail`;

CREATE INDEX `ix_line_customer` ON `shop`.`order line` (`customer_id`);

ALTER TABLE `shop`.`order line` ADD CONSTRAINT `fk_line_customer` FOREIGN KEY (`customer_id`) REFERENCES `shop`.`customer` (`id`) ON DELETE CASCADE;

ALTER TABLE `shop`.`order line` DROP FOREIGN KEY `fk_line_customer`;

DROP INDEX `ix_line_customer` ON `shop`.`order line`;

RENAME TABLE `shop`.`order line` TO `shop`.`order_line`;

CREATE VIEW `shop`.`customer_names` AS
SELECT `name` FROM `shop`.`customer`;

DROP VIEW `shop`.`customer_names`;

DROP TABLE `shop`.`order_line`;

DROP TABLE `shop`.`customer`;

DROP DATABASE `shop`;

