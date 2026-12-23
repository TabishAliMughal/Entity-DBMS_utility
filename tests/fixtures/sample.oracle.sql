-- Oracle. Run with sqlplus as the empty sample user.
WHENEVER SQLERROR EXIT FAILURE
CREATE TABLE department (
    id NUMBER(10) PRIMARY KEY,
    name VARCHAR2(80) NOT NULL UNIQUE,
    parent_id NUMBER(10) CONSTRAINT fk_department_parent REFERENCES department (id)
);
CREATE TABLE employee (
    id NUMBER(10) PRIMARY KEY,
    department_id NUMBER(10) NOT NULL CONSTRAINT fk_employee_department REFERENCES department (id),
    manager_id NUMBER(10) CONSTRAINT fk_employee_manager REFERENCES employee (id) ON DELETE SET NULL,
    name VARCHAR2(80) NOT NULL,
    email VARCHAR2(120) NOT NULL UNIQUE,
    salary NUMBER(10,2) NOT NULL CHECK (salary > 0),
    hired DATE NOT NULL
);
CREATE INDEX ix_employee_name ON employee (name, hired DESC);
CREATE TABLE project (id NUMBER(10) PRIMARY KEY, code CHAR(6) NOT NULL UNIQUE, name VARCHAR2(80) NOT NULL);
CREATE TABLE assignment (
    employee_id NUMBER(10) NOT NULL CONSTRAINT fk_assignment_employee REFERENCES employee (id) ON DELETE CASCADE,
    project_id NUMBER(10) NOT NULL CONSTRAINT fk_assignment_project REFERENCES project (id),
    role VARCHAR2(40) DEFAULT 'member' NOT NULL,
    hours NUMBER(10) DEFAULT 0 NOT NULL,
    PRIMARY KEY (employee_id, project_id)
);
CREATE TABLE assignment_note (
    id NUMBER(10) PRIMARY KEY,
    employee_id NUMBER(10) NOT NULL,
    project_id NUMBER(10) NOT NULL,
    note CLOB,
    CONSTRAINT fk_note_assignment FOREIGN KEY (employee_id, project_id) REFERENCES assignment (employee_id, project_id)
);
CREATE TABLE event_log (id NUMBER(10) PRIMARY KEY, employee_id NUMBER(10) NOT NULL, created_at TIMESTAMP NOT NULL, message VARCHAR2(100));

INSERT INTO department VALUES (1,'Head office',NULL);
INSERT INTO department VALUES (2,'Engineering',1);
INSERT INTO department VALUES (3,'Sales',1);
INSERT INTO department VALUES (4,'Support',2);
INSERT INTO employee
SELECT LEVEL, 1 + MOD(LEVEL, 4), CASE WHEN LEVEL > 10 THEN 1 + MOD(LEVEL, 10) END, 'Employee ' || LEVEL,
       'e' || LEVEL || '@example.test', 1000 + LEVEL * 10, DATE '2020-01-01' + LEVEL
FROM dual CONNECT BY LEVEL <= 100;
INSERT INTO project SELECT LEVEL - 1, 'PRJ00' || (LEVEL - 1), 'Project ' || (LEVEL - 1) FROM dual CONNECT BY LEVEL <= 10;
INSERT INTO assignment (employee_id, project_id, hours)
SELECT e.id, p.id, e.id + p.id FROM employee e JOIN project p ON MOD(e.id + p.id, 4) = 0;
INSERT INTO assignment_note SELECT employee_id, employee_id, project_id, 'first note' FROM assignment WHERE project_id = 1;
INSERT INTO event_log
SELECT LEVEL, 1 + MOD(LEVEL, 100), TIMESTAMP '2024-01-01 00:00:00' + NUMTODSINTERVAL(LEVEL, 'MINUTE'), 'event ' || LEVEL
FROM dual CONNECT BY LEVEL <= 100000;
COMMIT;

CREATE VIEW employee_department AS
SELECT e.id, e.name, d.name AS department FROM employee e JOIN department d ON d.id = e.department_id;
CREATE FUNCTION annual_salary(monthly NUMBER) RETURN NUMBER IS BEGIN RETURN monthly * 12; END;
/
EXIT
