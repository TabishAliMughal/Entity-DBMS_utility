-- SQLite and libSQL (no stored routines). The trigger stands in for them.
PRAGMA foreign_keys = ON;
CREATE TABLE department (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL UNIQUE,
    parent_id INTEGER,
    CONSTRAINT fk_department_parent FOREIGN KEY (parent_id) REFERENCES department (id)
);
CREATE TABLE employee (
    id INTEGER PRIMARY KEY AUTOINCREMENT,
    department_id INTEGER NOT NULL,
    manager_id INTEGER,
    name TEXT NOT NULL,
    email TEXT NOT NULL UNIQUE,
    salary NUMERIC NOT NULL CHECK (salary > 0),
    hired TEXT NOT NULL,
    CONSTRAINT fk_employee_department FOREIGN KEY (department_id) REFERENCES department (id),
    CONSTRAINT fk_employee_manager FOREIGN KEY (manager_id) REFERENCES employee (id) ON DELETE SET NULL
);
CREATE INDEX ix_employee_name ON employee (name, hired DESC);
CREATE TABLE project (id INTEGER PRIMARY KEY, code TEXT NOT NULL UNIQUE, name TEXT NOT NULL);
CREATE TABLE assignment (
    employee_id INTEGER NOT NULL,
    project_id INTEGER NOT NULL,
    role TEXT NOT NULL DEFAULT 'member',
    hours INTEGER NOT NULL DEFAULT 0,
    PRIMARY KEY (employee_id, project_id),
    CONSTRAINT fk_assignment_employee FOREIGN KEY (employee_id) REFERENCES employee (id) ON DELETE CASCADE,
    CONSTRAINT fk_assignment_project FOREIGN KEY (project_id) REFERENCES project (id)
) WITHOUT ROWID;
CREATE TABLE assignment_note (
    id INTEGER PRIMARY KEY,
    employee_id INTEGER NOT NULL,
    project_id INTEGER NOT NULL,
    note TEXT,
    CONSTRAINT fk_note_assignment FOREIGN KEY (employee_id, project_id) REFERENCES assignment (employee_id, project_id)
);
CREATE TABLE event_log (id INTEGER PRIMARY KEY, employee_id INTEGER NOT NULL, created_at TEXT NOT NULL, message TEXT);

INSERT INTO department VALUES (1,'Head office',NULL),(2,'Engineering',1),(3,'Sales',1),(4,'Support',2);
WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 100)
INSERT INTO employee
SELECT n, 1 + n % 4, CASE WHEN n > 10 THEN 1 + n % 10 END, 'Employee ' || n, 'e' || n || '@example.test',
       1000 + n * 10, date('2020-01-01', '+' || n || ' days')
FROM s;
WITH RECURSIVE s(n) AS (SELECT 0 UNION ALL SELECT n + 1 FROM s WHERE n < 9)
INSERT INTO project SELECT n, 'PRJ00' || n, 'Project ' || n FROM s;
INSERT INTO assignment (employee_id, project_id, hours)
SELECT e.id, p.id, e.id + p.id FROM employee e JOIN project p ON (e.id + p.id) % 4 = 0;
INSERT INTO assignment_note SELECT employee_id, employee_id, project_id, 'first note' FROM assignment WHERE project_id = 1;
WITH RECURSIVE s(n) AS (SELECT 1 UNION ALL SELECT n + 1 FROM s WHERE n < 100000)
INSERT INTO event_log SELECT n, 1 + n % 100, datetime('2024-01-01', '+' || n || ' minutes'), 'event ' || n FROM s;

CREATE VIEW employee_department AS
SELECT e.id, e.name, d.name AS department FROM employee e JOIN department d ON d.id = e.department_id;
CREATE TRIGGER employee_left AFTER DELETE ON employee BEGIN
    INSERT INTO event_log (employee_id, created_at, message) VALUES (old.id, datetime('now'), 'left');
END;
