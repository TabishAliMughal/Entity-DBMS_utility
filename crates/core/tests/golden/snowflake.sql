CREATE SCHEMA "shop";

CREATE TABLE "shop"."customer" (
    "id" INT AUTOINCREMENT NOT NULL,
    "name" VARCHAR(80) NOT NULL DEFAULT 'n/a' COMMENT 'Customer''s name',
    "referrer_id" INT,
    CONSTRAINT "pk_customer" PRIMARY KEY ("id"),
    CONSTRAINT "fk_customer_referrer" FOREIGN KEY ("referrer_id") REFERENCES "shop"."customer" ("id")
);

CREATE TABLE "shop"."order line" (
    "order_id" INT NOT NULL,
    "line" INT NOT NULL,
    "customer_id" INT,
    PRIMARY KEY ("order_id", "line")
);

ALTER TABLE "shop"."customer" ADD COLUMN "email" VARCHAR(80);

ALTER TABLE "shop"."customer" ALTER COLUMN "email" SET DATA TYPE VARCHAR(200);

-- not supported: changing nullability or default of a column in Snowflake

ALTER TABLE "shop"."customer" RENAME COLUMN "email" TO "mail";

ALTER TABLE "shop"."customer" DROP COLUMN "mail";

-- not supported: indexes in Snowflake

ALTER TABLE "shop"."order line" ADD CONSTRAINT "fk_line_customer" FOREIGN KEY ("customer_id") REFERENCES "shop"."customer" ("id") ON DELETE CASCADE;

ALTER TABLE "shop"."order line" DROP CONSTRAINT "fk_line_customer";

-- not supported: indexes in Snowflake

ALTER TABLE "shop"."order line" RENAME TO "shop"."order_line";

CREATE VIEW "shop"."customer_names" AS
SELECT "name" FROM "shop"."customer";

DROP VIEW "shop"."customer_names";

DROP TABLE "shop"."order_line";

DROP TABLE "shop"."customer";

DROP SCHEMA "shop";

