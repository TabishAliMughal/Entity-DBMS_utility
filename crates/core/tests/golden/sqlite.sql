CREATE TABLE "main"."customer" (
    "id" INTEGER PRIMARY KEY AUTOINCREMENT,
    "name" VARCHAR(80) NOT NULL DEFAULT 'n/a',
    "referrer_id" INT,
    CONSTRAINT "fk_customer_referrer" FOREIGN KEY ("referrer_id") REFERENCES "customer" ("id")
);
CREATE UNIQUE INDEX "main"."ix_customer_name" ON "customer" ("name", "id" DESC);

CREATE TABLE "main"."order line" (
    "order_id" INT NOT NULL,
    "line" INT NOT NULL,
    "customer_id" INT,
    PRIMARY KEY ("order_id", "line"),
    CHECK ("line" > 0)
);

ALTER TABLE "main"."customer" ADD COLUMN "email" VARCHAR(80);

PRAGMA foreign_keys = OFF;
PRAGMA legacy_alter_table = ON;
BEGIN;
CREATE TABLE "main"."_sqv_new_customer" (
    "id" INTEGER PRIMARY KEY AUTOINCREMENT,
    "name" VARCHAR(80) NOT NULL DEFAULT 'n/a',
    "referrer_id" INT,
    "email" VARCHAR(200),
    CONSTRAINT "fk_customer_referrer" FOREIGN KEY ("referrer_id") REFERENCES "customer" ("id")
);
INSERT INTO "main"."_sqv_new_customer" ("id", "name", "referrer_id", "email")
SELECT "id", "name", "referrer_id", "email" FROM "main"."customer";
DROP TABLE "main"."customer";
ALTER TABLE "main"."_sqv_new_customer" RENAME TO "customer";
CREATE UNIQUE INDEX "main"."ix_customer_name" ON "customer" ("name", "id" DESC);
PRAGMA legacy_alter_table = OFF;
PRAGMA foreign_key_check;
COMMIT;
PRAGMA foreign_keys = ON;

PRAGMA foreign_keys = OFF;
PRAGMA legacy_alter_table = ON;
BEGIN;
CREATE TABLE "main"."_sqv_new_customer" (
    "id" INTEGER PRIMARY KEY AUTOINCREMENT,
    "name" VARCHAR(80) NOT NULL DEFAULT 'n/a',
    "referrer_id" INT,
    "email" VARCHAR(200) NOT NULL DEFAULT 'x',
    CONSTRAINT "fk_customer_referrer" FOREIGN KEY ("referrer_id") REFERENCES "customer" ("id")
);
INSERT INTO "main"."_sqv_new_customer" ("id", "name", "referrer_id", "email")
SELECT "id", "name", "referrer_id", "email" FROM "main"."customer";
DROP TABLE "main"."customer";
ALTER TABLE "main"."_sqv_new_customer" RENAME TO "customer";
CREATE UNIQUE INDEX "main"."ix_customer_name" ON "customer" ("name", "id" DESC);
PRAGMA legacy_alter_table = OFF;
PRAGMA foreign_key_check;
COMMIT;
PRAGMA foreign_keys = ON;

ALTER TABLE "main"."customer" RENAME COLUMN "email" TO "mail";

PRAGMA foreign_keys = OFF;
PRAGMA legacy_alter_table = ON;
BEGIN;
CREATE TABLE "main"."_sqv_new_customer" (
    "id" INTEGER PRIMARY KEY AUTOINCREMENT,
    "name" VARCHAR(80) NOT NULL DEFAULT 'n/a',
    "referrer_id" INT,
    CONSTRAINT "fk_customer_referrer" FOREIGN KEY ("referrer_id") REFERENCES "customer" ("id")
);
INSERT INTO "main"."_sqv_new_customer" ("id", "name", "referrer_id")
SELECT "id", "name", "referrer_id" FROM "main"."customer";
DROP TABLE "main"."customer";
ALTER TABLE "main"."_sqv_new_customer" RENAME TO "customer";
CREATE UNIQUE INDEX "main"."ix_customer_name" ON "customer" ("name", "id" DESC);
PRAGMA legacy_alter_table = OFF;
PRAGMA foreign_key_check;
COMMIT;
PRAGMA foreign_keys = ON;

CREATE INDEX "main"."ix_line_customer" ON "order line" ("customer_id");

PRAGMA foreign_keys = OFF;
PRAGMA legacy_alter_table = ON;
BEGIN;
CREATE TABLE "main"."_sqv_new_order line" (
    "order_id" INT NOT NULL,
    "line" INT NOT NULL,
    "customer_id" INT,
    PRIMARY KEY ("order_id", "line"),
    CONSTRAINT "fk_line_customer" FOREIGN KEY ("customer_id") REFERENCES "customer" ("id") ON DELETE CASCADE,
    CHECK ("line" > 0)
);
INSERT INTO "main"."_sqv_new_order line" ("order_id", "line", "customer_id")
SELECT "order_id", "line", "customer_id" FROM "main"."order line";
DROP TABLE "main"."order line";
ALTER TABLE "main"."_sqv_new_order line" RENAME TO "order line";
CREATE INDEX "main"."ix_line_customer" ON "order line" ("customer_id");
PRAGMA legacy_alter_table = OFF;
PRAGMA foreign_key_check;
COMMIT;
PRAGMA foreign_keys = ON;

PRAGMA foreign_keys = OFF;
PRAGMA legacy_alter_table = ON;
BEGIN;
CREATE TABLE "main"."_sqv_new_order line" (
    "order_id" INT NOT NULL,
    "line" INT NOT NULL,
    "customer_id" INT,
    PRIMARY KEY ("order_id", "line"),
    CHECK ("line" > 0)
);
INSERT INTO "main"."_sqv_new_order line" ("order_id", "line", "customer_id")
SELECT "order_id", "line", "customer_id" FROM "main"."order line";
DROP TABLE "main"."order line";
ALTER TABLE "main"."_sqv_new_order line" RENAME TO "order line";
CREATE INDEX "main"."ix_line_customer" ON "order line" ("customer_id");
PRAGMA legacy_alter_table = OFF;
PRAGMA foreign_key_check;
COMMIT;
PRAGMA foreign_keys = ON;

DROP INDEX "main"."ix_line_customer";

ALTER TABLE "main"."order line" RENAME TO "order_line";

CREATE VIEW "main"."customer_names" AS
SELECT "name" FROM "main"."customer";

DROP VIEW "main"."customer_names";

DROP TABLE "main"."order_line";

DROP TABLE "main"."customer";

