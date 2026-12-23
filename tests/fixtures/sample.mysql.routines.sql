-- Not loaded into TiDB, which has no stored routines.
CREATE FUNCTION annual_salary(monthly DECIMAL(10,2)) RETURNS DECIMAL(12,2) DETERMINISTIC RETURN monthly * 12;
CREATE PROCEDURE department_size(IN dept INT) SELECT COUNT(*) FROM employee WHERE department_id = dept;
