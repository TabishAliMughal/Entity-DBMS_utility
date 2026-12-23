CREATE SCHEMA [shop];

CREATE TABLE [shop].[customer] (
    [id] INT IDENTITY(1,1) NOT NULL,
    [name] VARCHAR(80) NOT NULL DEFAULT 'n/a',
    [referrer_id] INT NULL,
    CONSTRAINT [pk_customer] PRIMARY KEY ([id]),
    CONSTRAINT [fk_customer_referrer] FOREIGN KEY ([referrer_id]) REFERENCES [shop].[customer] ([id])
);
CREATE UNIQUE INDEX [ix_customer_name] ON [shop].[customer] ([name], [id] DESC);
EXEC sys.sp_addextendedproperty @name = N'MS_Description', @value = N'Customer''s name', @level0type = N'SCHEMA', @level0name = N'shop', @level1type = N'TABLE', @level1name = N'customer', @level2type = N'COLUMN', @level2name = N'name';

CREATE TABLE [shop].[order line] (
    [order_id] INT NOT NULL,
    [line] INT NOT NULL,
    [customer_id] INT NULL,
    PRIMARY KEY ([order_id], [line]),
    CHECK ([line] > 0)
);

ALTER TABLE [shop].[customer] ADD [email] VARCHAR(80) NULL;

ALTER TABLE [shop].[customer] ALTER COLUMN [email] VARCHAR(200) NULL;

ALTER TABLE [shop].[customer] ALTER COLUMN [email] VARCHAR(200) NOT NULL;
ALTER TABLE [shop].[customer] ADD DEFAULT 'x' FOR [email];

EXEC sp_rename N'[shop].[customer].[email]', N'mail', N'COLUMN';

DECLARE @sql nvarchar(max) = (SELECT N'ALTER TABLE [shop].[customer] DROP CONSTRAINT ' + QUOTENAME(name) FROM sys.default_constraints WHERE parent_object_id = OBJECT_ID(N'[shop].[customer]') AND COL_NAME(parent_object_id, parent_column_id) = N'mail'); EXEC (@sql);
ALTER TABLE [shop].[customer] DROP COLUMN [mail];

CREATE INDEX [ix_line_customer] ON [shop].[order line] ([customer_id]);

ALTER TABLE [shop].[order line] ADD CONSTRAINT [fk_line_customer] FOREIGN KEY ([customer_id]) REFERENCES [shop].[customer] ([id]) ON DELETE CASCADE;

ALTER TABLE [shop].[order line] DROP CONSTRAINT [fk_line_customer];

DROP INDEX [ix_line_customer] ON [shop].[order line];

EXEC sp_rename N'[shop].[order line]', N'order_line';

CREATE VIEW [shop].[customer_names] AS
SELECT [name] FROM [shop].[customer];

DROP VIEW [shop].[customer_names];

DROP TABLE [shop].[order_line];

DROP TABLE [shop].[customer];

DROP SCHEMA [shop];

