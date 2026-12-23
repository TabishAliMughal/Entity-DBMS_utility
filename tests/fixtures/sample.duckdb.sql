-- DuckDB. Foreign keys have no referential actions; macros stand in for routines.
CREATE TABLE department (
    id INTEGER PRIMARY KEY,
    name VARCHAR NOT NULL UNIQUE,
    parent_id INTEGER REFERENCES department (id)
);
CREATE TABLE employee (
    id INTEGER PRIMARY KEY,
    department_id INTEGER NOT NULL REFERENCES department (id),
    manager_id INTEGER REFERENCES employee (id),
    name VARCHAR NOT NULL,
    email VARCHAR NOT NULL UNIQUE,
    salary DECIMAL(10,2) NOT NULL CHECK (salary > 0),
    hired DATE NOT NULL
);
CREATE INDEX ix_employee_name ON employee (name, hired);
CREATE TABLE project (id INTEGER PRIMARY KEY, code VARCHAR NOT NULL UNIQUE, name VARCHAR NOT NULL);
CREATE TABLE assignment (
    employee_id INTEGER NOT NULL REFERENCES employee (id),
    project_id INTEGER NOT NULL REFERENCES project (id),
    role VARCHAR NOT NULL DEFAULT 'member',
    hours INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (employee_id, project_id)
);
CREATE TABLE assignment_note (
    id INTEGER PRIMARY KEY,
    employee_id INTEGER NOT NULL,
    project_id INTEGER NOT NULL,
    note VARCHAR,
    FOREIGN KEY (employee_id, project_id) REFERENCES assignment (employee_id, project_id)
);
CREATE TABLE event_log (id INTEGER PRIMARY KEY, employee_id INTEGER NOT NULL, created_at TIMESTAMP NOT NULL, message VARCHAR);

INSERT INTO department VALUES (1,'Head office',NULL);
INSERT INTO department VALUES (2,'Engineering',1),(3,'Sales',1);
INSERT INTO department VALUES (4,'Support',2);
-- Managers first: DuckDB checks a self reference against rows already committed.
INSERT INTO employee
SELECT n, 1 + n % 4, NULL, 'Employee ' || n, 'e' || n || '@example.test', 1000 + n * 10, DATE '2020-01-01' + n::INTEGER
FROM range(1, 11) AS s(n);
INSERT INTO employee
SELECT n, 1 + n % 4, 1 + n % 10, 'Employee ' || n, 'e' || n || '@example.test', 1000 + n * 10, DATE '2020-01-01' + n::INTEGER
FROM range(11, 101) AS s(n);
INSERT INTO project SELECT n, 'PRJ00' || n, 'Project ' || n FROM range(0, 10) AS s(n);
INSERT INTO assignment (employee_id, project_id, hours)
SELECT e.id, p.id, e.id + p.id FROM employee e JOIN project p ON (e.id + p.id) % 4 = 0;
INSERT INTO assignment_note SELECT employee_id, employee_id, project_id, 'first note' FROM assignment WHERE project_id = 1;
INSERT INTO event_log
SELECT n, 1 + n % 100, TIMESTAMP '2024-01-01 00:00:00' + to_minutes(n), 'event ' || n FROM range(1, 100001) AS s(n);

CREATE VIEW employee_department AS
SELECT e.id, e.name, d.name AS department FROM employee e JOIN department d ON d.id = e.department_id;
CREATE MACRO annual_salary(monthly) AS monthly * 12;
