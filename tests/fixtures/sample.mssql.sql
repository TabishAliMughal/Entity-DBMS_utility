-- SQL Server. Run inside an empty database with sqlcmd (GO separates batches).
SET QUOTED_IDENTIFIER ON;
CREATE TABLE digit (d INT PRIMARY KEY);
INSERT INTO digit VALUES (0),(1),(2),(3),(4),(5),(6),(7),(8),(9);
CREATE TABLE department (
    id INT PRIMARY KEY,
    name NVARCHAR(80) NOT NULL UNIQUE,
    parent_id INT CONSTRAINT fk_department_parent REFERENCES department (id)
);
CREATE TABLE employee (
    id INT PRIMARY KEY,
    department_id INT NOT NULL CONSTRAINT fk_employee_department REFERENCES department (id),
    manager_id INT CONSTRAINT fk_employee_manager REFERENCES employee (id),
    name NVARCHAR(80) NOT NULL,
    email NVARCHAR(120) NOT NULL UNIQUE,
    salary DECIMAL(10,2) NOT NULL CHECK (salary > 0),
    hired DATE NOT NULL
);
CREATE INDEX ix_employee_name ON employee (name, hired DESC);
CREATE TABLE project (id INT PRIMARY KEY, code CHAR(6) NOT NULL UNIQUE, name NVARCHAR(80) NOT NULL);
CREATE TABLE assignment (
    employee_id INT NOT NULL CONSTRAINT fk_assignment_employee REFERENCES employee (id) ON DELETE CASCADE,
    project_id INT NOT NULL CONSTRAINT fk_assignment_project REFERENCES project (id),
    role NVARCHAR(40) NOT NULL DEFAULT 'member',
    hours INT NOT NULL DEFAULT 0,
    PRIMARY KEY (employee_id, project_id)
);
CREATE TABLE assignment_note (
    id INT PRIMARY KEY,
    employee_id INT NOT NULL,
    project_id INT NOT NULL,
    note NVARCHAR(MAX),
    CONSTRAINT fk_note_assignment FOREIGN KEY (employee_id, project_id) REFERENCES assignment (employee_id, project_id)
);
CREATE TABLE event_log (id INT PRIMARY KEY, employee_id INT NOT NULL, created_at DATETIME2 NOT NULL, message NVARCHAR(100));

INSERT INTO department VALUES (1,'Head office',NULL),(2,'Engineering',1),(3,'Sales',1),(4,'Support',2);
INSERT INTO employee
SELECT n, 1 + n % 4, CASE WHEN n > 10 THEN 1 + n % 10 END, CONCAT('Employee ', n), CONCAT('e', n, '@example.test'),
       1000 + n * 10, DATEADD(DAY, n, '2020-01-01')
FROM (SELECT 1 + a.d + 10 * b.d AS n FROM digit a CROSS JOIN digit b) s;
INSERT INTO project SELECT d, CONCAT('PRJ00', d), CONCAT('Project ', d) FROM digit;
INSERT INTO assignment (employee_id, project_id, hours)
SELECT e.id, p.id, e.id + p.id FROM employee e JOIN project p ON (e.id + p.id) % 4 = 0;
INSERT INTO assignment_note SELECT employee_id, employee_id, project_id, 'first note' FROM assignment WHERE project_id = 1;
INSERT INTO event_log
SELECT n, 1 + n % 100, DATEADD(MINUTE, n, CAST('2024-01-01' AS DATETIME2)), CONCAT('event ', n)
FROM (SELECT 1 + a.d + 10 * b.d + 100 * c.d + 1000 * e.d + 10000 * f.d AS n
      FROM digit a CROSS JOIN digit b CROSS JOIN digit c CROSS JOIN digit e CROSS JOIN digit f) s;
DROP TABLE digit;
GO
CREATE VIEW employee_department AS
SELECT e.id, e.name, d.name AS department FROM employee e JOIN department d ON d.id = e.department_id;
GO
CREATE FUNCTION annual_salary(@monthly DECIMAL(10,2)) RETURNS DECIMAL(12,2) AS BEGIN RETURN @monthly * 12; END;
GO
CREATE PROCEDURE department_size @dept INT AS SELECT COUNT(*) FROM employee WHERE department_id = @dept;
GO
