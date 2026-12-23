CREATE FUNCTION annual_salary(monthly DECIMAL) RETURNS DECIMAL LANGUAGE sql AS $$ SELECT monthly * 12 $$;
CREATE PROCEDURE add_department(dept_id INT, dept_name VARCHAR) LANGUAGE sql
AS $$ INSERT INTO department (id, name) VALUES (dept_id, dept_name) $$;
