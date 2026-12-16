CREATE TABLE conversation_summaries (
    conversation_id TEXT PRIMARY KEY, title TEXT, workspace_uris TEXT,
    last_modified_time TEXT, parent_conversation_id TEXT, nesting_depth INTEGER
);
INSERT INTO conversation_summaries VALUES (
    '11111111-1111-4111-8111-111111111111', 'Fixture', '["file:///workspace"]',
    '2026-01-02 03:04:05+00:00', '', 0
);
