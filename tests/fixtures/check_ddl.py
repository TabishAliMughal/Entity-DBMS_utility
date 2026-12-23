#!/usr/bin/env python3
"""Runs the DDL golden files (crates/core/tests/golden) against real engines.

Usage: python tests/fixtures/check_ddl.py target ...   (sqlite, duckdb or a docker service)
Server targets work only inside a throwaway `sqv_ddl` database in the docker containers.
"""

import sqlite3
import sys

import load

GOLDEN = load.HERE.parents[1] / "crates" / "core" / "tests" / "golden"
DB = "sqv_ddl"


def statements(dialect):
    text = (GOLDEN / f"{dialect}.sql").read_text(encoding="utf-8")
    lines = [line for line in text.splitlines() if not line.startswith("-- ")]
    return [s.strip() for s in "\n".join(lines).split(";\n") if s.strip()]


def script(dialect):
    return "".join(f"{s};\n" for s in statements(dialect))


def check_sqlite(_):
    connection = sqlite3.connect(":memory:", isolation_level=None)
    for statement in statements("sqlite"):
        rows = connection.execute(statement).fetchall()
        assert statement != "PRAGMA foreign_key_check" or not rows, rows


def check_duckdb(_):
    import duckdb

    with duckdb.connect(":memory:") as connection:
        for statement in statements("duckdb"):
            connection.execute(statement)


def check_mysql(target):
    client, variable = ("mariadb", "MARIADB") if target == "mariadb" else ("mysql", "MYSQL")
    # The golden files use the `shop` database, which they create and drop themselves.
    load.run(target, f'MYSQL_PWD="${variable}_ROOT_PASSWORD" {client} -uroot',
             "DROP DATABASE IF EXISTS shop;\n" + script("mysql"))


def check_postgres(target):
    client = {
        "postgres": "psql -U postgres -q -v ON_ERROR_STOP=1",
        "yugabyte": "bin/ysqlsh -h yugabyte -q -v ON_ERROR_STOP=1",
        "cockroach": "cockroach sql --insecure",
    }[target]
    load.run(target, client, "DROP SCHEMA IF EXISTS shop CASCADE;\n" + script("postgres"))


def check_mssql(target):
    client = '/opt/mssql-tools18/bin/sqlcmd -C -b -S localhost -U sa -P "$MSSQL_SA_PASSWORD" -i /dev/stdin'
    reset = f"IF DB_ID('{DB}') IS NOT NULL DROP DATABASE {DB};\nGO\nCREATE DATABASE {DB};\nGO\nUSE {DB};\nGO\n"
    batches = "".join(f"{s}\nGO\n" for s in statements("mssql"))
    load.run(target, client, f"{reset}SET QUOTED_IDENTIFIER ON;\nGO\n{batches}")


def check_clickhouse(target):
    load.run(target, load.CLICKHOUSE, "DROP DATABASE IF EXISTS shop;\n" + script("clickhouse"))


def check_oracle(target):
    # Identity columns need CREATE SEQUENCE.
    reset = f"""WHENEVER SQLERROR EXIT FAILURE
BEGIN EXECUTE IMMEDIATE 'DROP USER {DB} CASCADE'; EXCEPTION WHEN OTHERS THEN IF SQLCODE != -1918 THEN RAISE; END IF; END;
/
CREATE USER {DB} IDENTIFIED BY "&1" QUOTA UNLIMITED ON users;
GRANT CREATE SESSION, CREATE TABLE, CREATE VIEW, CREATE SEQUENCE TO {DB};
EXIT
"""
    admin = 'system/"$ORACLE_PASSWORD"@//localhost/FREEPDB1'
    load.run(target, f'cat > /tmp/reset.sql && sqlplus -s -l {admin} @/tmp/reset.sql "$ORACLE_PASSWORD"', reset)
    body = f"WHENEVER SQLERROR EXIT FAILURE\nSET SQLBLANKLINES ON\n{script('oracle')}EXIT\n"
    load.run(target, f'sqlplus -s -l {DB}/"$ORACLE_PASSWORD"@//localhost/FREEPDB1', body)


CHECKS = {
    "sqlite": check_sqlite, "duckdb": check_duckdb, "mysql": check_mysql, "mariadb": check_mysql,
    "postgres": check_postgres, "cockroach": check_postgres, "yugabyte": check_postgres,
    "mssql": check_mssql, "clickhouse": check_clickhouse, "oracle": check_oracle,
}

if __name__ == "__main__":
    targets = sys.argv[1:]
    if not targets or set(targets) - set(CHECKS):
        sys.exit(__doc__)
    failed = False
    for target in targets:
        try:
            CHECKS[target](target)
            print(f"ok {target}")
        except Exception as error:  # report every target
            print(f"FAILED {target}: {error}")
            failed = True
    sys.exit(1 if failed else 0)
