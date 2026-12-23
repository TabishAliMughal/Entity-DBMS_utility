CREATE SCHEMA "shop";

CREATE TABLE "shop"."customer" (
    "id" INT NOT NULL,
    "name" VARCHAR(80) NOT NULL DEFAULT 'n/a',
    "referrer_id" INT,
    CONSTRAINT "pk_customer" PRIMARY KEY ("id"),
    CONSTRAINT "fk_customer_referrer" FOREIGN KEY ("referrer_id") REFERENCES "shop"."customer" ("id")
);
CREATE UNIQUE INDEX "ix_customer_name" ON "shop"."customer" ("name", "id" DESC);
COMMENT ON COLUMN "shop"."customer"."name" IS 'Customer''s name';

CREATE TABLE "shop"."order line" (
    "order_id" INT NOT NULL,
    "line" INT NOT NULL,
    "customer_id" INT,
    PRIMARY KEY ("order_id", "line"),
    CHECK ("line" > 0)
);

ALTER TABLE "shop"."customer" ADD COLUMN "email" VARCHAR(80);

DROP INDEX "shop"."ix_customer_name";
ALTER TABLE "shop"."customer" ALTER COLUMN "email" TYPE VARCHAR(200);
CREATE UNIQUE INDEX "ix_customer_name" ON "shop"."customer" ("name", "id" DESC);

DROP INDEX "shop"."ix_customer_name";
ALTER TABLE "shop"."customer" ALTER COLUMN "email" SET NOT NULL;
ALTER TABLE "shop"."customer" ALTER COLUMN "email" SET DEFAULT 'x';
CREATE UNIQUE INDEX "ix_customer_name" ON "shop"."customer" ("name", "id" DESC);

DROP INDEX "shop"."ix_customer_name";
ALTER TABLE "shop"."customer" RENAME COLUMN "email" TO "mail";
CREATE UNIQUE INDEX "ix_customer_name" ON "shop"."customer" ("name", "id" DESC);

DROP INDEX "shop"."ix_customer_name";
ALTER TABLE "shop"."customer" DROP COLUMN "mail";
CREATE UNIQUE INDEX "ix_customer_name" ON "shop"."customer" ("name", "id" DESC);

CREATE INDEX "ix_line_customer" ON "shop"."order line" ("customer_id");

-- not supported: adding a foreign key to an existing table in DuckDb

-- not supported: dropping a foreign key in DuckDb

DROP INDEX "shop"."ix_line_customer";

ALTER TABLE "shop"."order line" RENAME TO "order_line";

CREATE VIEW "shop"."customer_names" AS
SELECT "name" FROM "shop"."customer";

DROP VIEW "shop"."customer_names";

DROP TABLE "shop"."order_line";

DROP TABLE "shop"."customer";

DROP SCHEMA "shop";

