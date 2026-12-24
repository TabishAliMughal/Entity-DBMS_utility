#!/usr/bin/env python3
"""Loads the sample schema into the docker test servers and into SQLite and DuckDB files.

Usage: python tests/fixtures/load.py [--dir OUT] [target ...]   (no target = all)
Server targets are the service names in docker/compose.yml (start them first with docker/test-db.ps1).
Each load drops and recreates the `sqv_sample` database, only inside those containers.
The `local-postgres`, `local-mysql` and `local-mssql` targets create `sqv_sample` on the servers installed
on this PC and fail if it already exists. Set PSQL, MYSQL_CLIENT or SQLCMD when a client is not on PATH.
The DuckDB file needs `pip install duckdb`.
"""

import argparse
import json
import os
import sqlite3
import subprocess
import sys
import tempfile
import urllib.request
from pathlib import Path

HERE = Path(__file__).resolve().parent
DOCKER = HERE.parents[1] / "docker"
DB = "sqv_sample"
SERVERS = ["mysql", "mariadb", "percona", "tidb", "postgres", "cockroach", "yugabyte", "mssql", "clickhouse", "oracle", "libsql"]
# The image has no shell; the client reads the user and password from the container environment.
CLICKHOUSE = ["clickhouse", "client", "--multiquery"]
RESET = f"DROP DATABASE IF EXISTS {DB};\nCREATE DATABASE {DB};\n"


def sql(name):
    return (HERE / f"sample.{name}.sql").read_text(encoding="utf-8")


def run(service, script, text):
    """Pipes `text` into a client in a compose service. `script` is a shell line or an argument list."""
    command = ["docker", "compose", "--env-file", str(DOCKER / ".env"), "-f", str(DOCKER / "compose.yml"),
               "exec", "-T", service,
               *(["sh", "-c", script] if isinstance(script, str) else script)]
    result = subprocess.run(command, input=text.encode(), stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if result.returncode:  # sqlplus reports errors on stdout
        raise RuntimeError(result.stdout.decode(errors="replace")[-2000:])


def load_mysql(target):
    routines = "" if target == "tidb" else sql("mysql.routines")
    text = f"{RESET}USE {DB};\n{sql('mysql')}{routines}"
    if target == "tidb":  # the TiDB image has no client, so the MySQL one connects to it
        run("mysql", "mysql -h tidb -P 4000 -uroot", text)
    else:
        client = "mariadb" if target == "mariadb" else "mysql"
        variable = "MARIADB_ROOT_PASSWORD" if target == "mariadb" else "MYSQL_ROOT_PASSWORD"
        run(target, f'MYSQL_PWD="${variable}" {client} -uroot', text)


def load_postgres(target):
    client = {
        "postgres": "psql -U postgres",
        "yugabyte": "bin/ysqlsh -h yugabyte",
        "cockroach": "cockroach sql --insecure",
    }[target]
    body = sql("postgres") + sql("postgres.routines")
    if target == "cockroach":
        run(target, client, f"{RESET}USE {DB};\n{body}")
        return
    stop = " -q -v ON_ERROR_STOP=1"
    # DROP and CREATE DATABASE cannot run inside one implicit transaction.
    run(target, f"{client}{stop}", f"DROP DATABASE IF EXISTS {DB};\nCREATE DATABASE {DB};\n")
    run(target, f"{client}{stop} -d {DB}", body)


def load_mssql(target):
    reset = f"IF DB_ID('{DB}') IS NOT NULL DROP DATABASE {DB};\nGO\nCREATE DATABASE {DB};\nGO\nUSE {DB};\nGO\n"
    client = '/opt/mssql-tools18/bin/sqlcmd -C -b -S localhost -U sa -P "$MSSQL_SA_PASSWORD" -i /dev/stdin'
    run(target, client, reset + sql("mssql"))


def load_clickhouse(target):
    run(target, CLICKHOUSE, f"{RESET}USE {DB};\n{sql('clickhouse')}")


def load_oracle(target):
    # The sample user owns the schema and gets the server's test password.
    reset = f"""WHENEVER SQLERROR EXIT FAILURE
BEGIN EXECUTE IMMEDIATE 'DROP USER {DB} CASCADE'; EXCEPTION WHEN OTHERS THEN IF SQLCODE != -1918 THEN RAISE; END IF; END;
/
CREATE USER {DB} IDENTIFIED BY "&1" QUOTA UNLIMITED ON users;
GRANT CREATE SESSION, CREATE TABLE, CREATE VIEW, CREATE PROCEDURE TO {DB};
EXIT
"""
    admin = 'system/"$ORACLE_PASSWORD"@//localhost/FREEPDB1'
    run(target, f'cat > /tmp/reset.sql && sqlplus -s -l {admin} @/tmp/reset.sql "$ORACLE_PASSWORD"', reset)
    run(target, f'sqlplus -s -l {DB}/"$ORACLE_PASSWORD"@//localhost/FREEPDB1', sql("oracle"))


def host(command, text):
    result = subprocess.run(command, input=text.encode(), stdout=subprocess.PIPE, stderr=subprocess.STDOUT)
    if result.returncode:
        raise RuntimeError(result.stdout.decode(errors="replace")[-2000:])


# The servers installed on this PC hold real databases: these only ever CREATE, so an existing
# sqv_sample makes the load fail instead of being dropped.
def load_local_postgres(_target):
    # Password, when the server asks: PGPASSWORD or pgpass.conf.
    psql = [os.environ.get("PSQL", "psql"), "-w", "-q", "-v", "ON_ERROR_STOP=1", "-h", "127.0.0.1", "-U", "postgres"]
    host([*psql, "-d", "postgres"], f"CREATE DATABASE {DB};\n")
    host([*psql, "-d", DB], sql("postgres") + sql("postgres.routines"))


def load_local_mysql(_target):
    # Password: MYSQL_PWD (the client reads it), or a user option file.
    client = [os.environ.get("MYSQL_CLIENT", "mysql"), "-h", "127.0.0.1", "-uroot"]
    host(client, f"CREATE DATABASE {DB};\nUSE {DB};\n{sql('mysql')}{sql('mysql.routines')}")


def load_local_mssql(_target):
    # Windows authentication on the default instance.
    client = [os.environ.get("SQLCMD", "sqlcmd"), "-C", "-b", "-E", "-S", "localhost", "-i"]
    script = Path(tempfile.mkdtemp(dir=os.environ.get("SQV_TEST_DIR"))) / "load.sql"
    script.write_text(f"CREATE DATABASE {DB};\nGO\nUSE {DB};\nGO\n{sql('mssql')}", encoding="utf-8")
    try:
        host([*client, str(script)], "")
    finally:
        script.unlink()
        script.parent.rmdir()


def statements(script):
    buffer = ""
    for line in script.splitlines(keepends=True):
        buffer += line
        if sqlite3.complete_statement(buffer):
            yield buffer.strip()
            buffer = ""


def load_libsql(_target):
    """libSQL speaks HTTP; there is one database, so the sample objects are dropped first."""
    drops = ["DROP VIEW IF EXISTS employee_department"] + [
        f"DROP TABLE IF EXISTS {t}"
        for t in ["assignment_note", "assignment", "project", "event_log", "employee", "department"]
    ]
    for sql_text in [*drops, *statements(sql("sqlite"))]:
        body = {"requests": [{"type": "execute", "stmt": {"sql": sql_text}}, {"type": "close"}]}
        request = urllib.request.Request(
            "http://127.0.0.1:18080/v2/pipeline", json.dumps(body).encode(), {"Content-Type": "application/json"}
        )
        with urllib.request.urlopen(request, timeout=120) as response:
            result = json.load(response)["results"][0]
        if result["type"] != "ok":
            raise RuntimeError(f"{result['error']['message']} in: {sql_text[:80]}")


def load_sqlite(out):
    path = out / f"{DB}.db"
    path.unlink(missing_ok=True)
    connection = sqlite3.connect(path)
    connection.executescript(f"BEGIN;\n{sql('sqlite')}\nCOMMIT;")
    connection.close()
    print(path)


def load_duckdb(out):
    import duckdb  # optional, only for this target

    path = out / f"{DB}.duckdb"
    path.unlink(missing_ok=True)
    with duckdb.connect(str(path)) as connection:
        connection.execute(sql("duckdb"))
    print(path)


LOADERS = {
    "mysql": load_mysql, "mariadb": load_mysql, "percona": load_mysql, "tidb": load_mysql,
    "postgres": load_postgres, "cockroach": load_postgres, "yugabyte": load_postgres,
    "mssql": load_mssql, "clickhouse": load_clickhouse, "oracle": load_oracle, "libsql": load_libsql,
}
# Never part of "all": they must be named.
LOCAL = {"local-postgres": load_local_postgres, "local-mysql": load_local_mysql, "local-mssql": load_local_mssql}


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("targets", nargs="*", choices=[[], *SERVERS, *LOCAL, "sqlite", "duckdb"])
    parser.add_argument("--dir", type=Path, default=HERE.parents[1] / "target", help="folder for the database files")
    args = parser.parse_args()
    args.dir.mkdir(parents=True, exist_ok=True)
    failed = []
    for target in args.targets or [*SERVERS, "sqlite", "duckdb"]:
        try:
            if target in LOADERS or target in LOCAL:
                (LOADERS | LOCAL)[target](target)
            else:
                {"sqlite": load_sqlite, "duckdb": load_duckdb}[target](args.dir)
            print(f"loaded {target}")
        except Exception as error:  # report every target instead of stopping at the first
            print(f"FAILED {target}: {error}")
            failed.append(target)
    sys.exit(1 if failed else 0)


if __name__ == "__main__":
    main()
