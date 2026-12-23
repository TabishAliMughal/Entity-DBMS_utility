-- PostgreSQL family: PostgreSQL, CockroachDB, YugabyteDB. Run inside an empty database.
CREATE TABLE department (
    id INT PRIMARY KEY,
    name VARCHAR(80) NOT NULL UNIQUE,
    parent_id INT,
    CONSTRAINT fk_department_parent FOREIGN KEY (parent_id) REFERENCES department (id)
);
CREATE TABLE employee (
    id INT PRIMARY KEY,
    department_id INT NOT NULL,
    manager_id INT,
    name VARCHAR(80) NOT NULL,
    email VARCHAR(120) NOT NULL UNIQUE,
    salary DECIMAL(10,2) NOT NULL CHECK (salary > 0),
    hired DATE NOT NULL,
    CONSTRAINT fk_employee_department FOREIGN KEY (department_id) REFERENCES department (id),
    CONSTRAINT fk_employee_manager FOREIGN KEY (manager_id) REFERENCES employee (id) ON DELETE SET NULL
);
CREATE INDEX ix_employee_name ON employee (name, hired DESC);
CREATE TABLE project (id INT PRIMARY KEY, code CHAR(6) NOT NULL UNIQUE, name VARCHAR(80) NOT NULL);
CREATE TABLE assignment (
    employee_id INT NOT NULL,
    project_id INT NOT NULL,
    role VARCHAR(40) NOT NULL DEFAULT 'member',
    hours INT NOT NULL DEFAULT 0,
    PRIMARY KEY (employee_id, project_id),
    CONSTRAINT fk_assignment_employee FOREIGN KEY (employee_id) REFERENCES employee (id) ON DELETE CASCADE,
    CONSTRAINT fk_assignment_project FOREIGN KEY (project_id) REFERENCES project (id)
);
CREATE TABLE assignment_note (
    id INT PRIMARY KEY,
    employee_id INT NOT NULL,
    project_id INT NOT NULL,
    note TEXT,
    CONSTRAINT fk_note_assignment FOREIGN KEY (employee_id, project_id) REFERENCES assignment (employee_id, project_id)
);
CREATE TABLE event_log (id INT PRIMARY KEY, employee_id INT NOT NULL, created_at TIMESTAMP NOT NULL, message VARCHAR(100));

INSERT INTO department VALUES (1,'Head office',NULL),(2,'Engineering',1),(3,'Sales',1),(4,'Support',2);
INSERT INTO employee
SELECT n, 1 + n % 4, CASE WHEN n > 10 THEN 1 + n % 10 END, 'Employee ' || n::text, 'e' || n::text || '@example.test',
       1000 + n * 10, DATE '2020-01-01' + n::int
FROM generate_series(1, 100) AS s(n);
INSERT INTO project SELECT n, 'PRJ00' || n::text, 'Project ' || n::text FROM generate_series(0, 9) AS s(n);
INSERT INTO assignment (employee_id, project_id, hours)
SELECT e.id, p.id, e.id + p.id FROM employee e JOIN project p ON (e.id + p.id) % 4 = 0;
INSERT INTO assignment_note SELECT employee_id, employee_id, project_id, 'first note' FROM assignment WHERE project_id = 1;
INSERT INTO event_log
SELECT n, 1 + n % 100, TIMESTAMP '2024-01-01 00:00:00' + n * INTERVAL '1 minute', 'event ' || n::text
FROM generate_series(1, 100000) AS s(n);

CREATE VIEW employee_department AS
SELECT e.id, e.name, d.name AS department FROM employee e JOIN department d ON d.id = e.department_id;
