-- ClickHouse has no foreign keys or enforced constraints; relations follow the <table>_id naming.
CREATE TABLE department (id Int32, name String, parent_id Nullable(Int32)) ENGINE = MergeTree ORDER BY id;
CREATE TABLE employee (
    id Int32, department_id Int32, manager_id Nullable(Int32), name String, email String,
    salary Decimal(10,2), hired Date
) ENGINE = MergeTree ORDER BY id;
CREATE TABLE project (id Int32, code FixedString(6), name String) ENGINE = MergeTree ORDER BY id;
CREATE TABLE assignment (employee_id Int32, project_id Int32, role String DEFAULT 'member', hours Int32)
ENGINE = MergeTree ORDER BY (employee_id, project_id);
CREATE TABLE assignment_note (id Int32, employee_id Int32, project_id Int32, note Nullable(String))
ENGINE = MergeTree ORDER BY id;
CREATE TABLE event_log (id Int32, employee_id Int32, created_at DateTime, message String) ENGINE = MergeTree ORDER BY id;

INSERT INTO department VALUES (1,'Head office',NULL),(2,'Engineering',1),(3,'Sales',1),(4,'Support',2);
INSERT INTO employee
SELECT n, 1 + n % 4, if(n > 10, 1 + n % 10, NULL), concat('Employee ', toString(n)), concat('e', toString(n), '@example.test'),
       1000 + n * 10, toDate('2020-01-01') + n
FROM (SELECT toInt32(number + 1) AS n FROM numbers(100));
INSERT INTO project SELECT number, concat('PRJ00', toString(number)), concat('Project ', toString(number)) FROM numbers(10);
INSERT INTO assignment (employee_id, project_id, hours)
SELECT e.id, p.id, e.id + p.id FROM employee e CROSS JOIN project p WHERE (e.id + p.id) % 4 = 0;
INSERT INTO assignment_note SELECT employee_id, employee_id, project_id, 'first note' FROM assignment WHERE project_id = 1;
INSERT INTO event_log
SELECT n, 1 + n % 100, toDateTime('2024-01-01 00:00:00') + INTERVAL n MINUTE, concat('event ', toString(n))
FROM (SELECT toInt32(number + 1) AS n FROM numbers(100000));

CREATE VIEW employee_department AS
SELECT e.id, e.name, d.name AS department FROM employee e JOIN department d ON d.id = e.department_id;
