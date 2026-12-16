CREATE TABLE trajectory_meta (cascade_id TEXT);
INSERT INTO trajectory_meta VALUES ('11111111-1111-4111-8111-111111111111');
CREATE TABLE steps (idx INTEGER, step_type INTEGER, step_format INTEGER, step_payload BLOB);
-- User message: directory
INSERT INTO steps VALUES (1, 14, 0, X'080e9a010b12096469726563746f7279');
