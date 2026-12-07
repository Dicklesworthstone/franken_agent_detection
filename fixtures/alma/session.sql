-- Alma 0.4.977 columns and message shapes documented in CASS #572.
CREATE TABLE workspaces (
    id TEXT PRIMARY KEY, path TEXT NOT NULL, name TEXT NOT NULL,
    is_temporary INTEGER NOT NULL DEFAULT 0, show_in_list INTEGER NOT NULL DEFAULT 1,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL
);
CREATE TABLE chat_threads (
    id TEXT PRIMARY KEY, title TEXT NOT NULL, model TEXT, metadata TEXT NOT NULL,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL, is_incognito INTEGER DEFAULT 0,
    workspace_id TEXT REFERENCES workspaces(id)
);
CREATE TABLE chat_messages (
    id TEXT PRIMARY KEY, thread_id TEXT NOT NULL REFERENCES chat_threads(id),
    parent_id TEXT, slot_id TEXT, depth INTEGER NOT NULL DEFAULT 0,
    message TEXT NOT NULL, timestamp TEXT NOT NULL, metadata TEXT NOT NULL,
    created_at TEXT NOT NULL, updated_at TEXT NOT NULL, parent_tool_call_id TEXT
);
CREATE TABLE channel_mappings (
    id TEXT PRIMARY KEY, platform TEXT NOT NULL, external_chat_id TEXT NOT NULL,
    external_user_id TEXT NOT NULL, thread_id TEXT NOT NULL REFERENCES chat_threads(id),
    is_active INTEGER NOT NULL DEFAULT 1, created_at TEXT NOT NULL, updated_at TEXT NOT NULL
);
CREATE TABLE secrets (id TEXT PRIMARY KEY, value TEXT);
INSERT INTO secrets VALUES ('one', 'OMIT_SECRET_TABLE');

INSERT INTO workspaces (id, path, name, created_at, updated_at)
VALUES ('work', '/work/alma', 'Alma', '2026-01-01T00:00:00Z', '2026-01-01T00:00:00Z');
INSERT INTO chat_threads VALUES
    ('visible','Which build failed?','gpt-5','{"activePath":["u","a"]}',
     '2026-01-01T00:00:00Z','2026-01-01T00:02:00Z',0,'work'),
    ('incognito','OMIT_PRIVATE_TITLE','gpt-5','{}',
     '2026-01-01T00:00:00Z','2026-01-01T00:02:00Z',1,'work');
INSERT INTO channel_mappings VALUES
    ('bridge','telegram','OMIT_EXTERNAL_CHAT','OMIT_EXTERNAL_USER','visible',1,
     '2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');

INSERT INTO chat_messages (id,thread_id,parent_id,depth,message,timestamp,metadata,created_at,updated_at)
VALUES
    ('a','visible','u',1,
     '{"id":"a","role":"assistant","parts":[{"type":"step-start"},{"type":"reasoning","text":"Check the compiler."},{"type":"tool-read_file","toolCallId":"call-1","state":"output-available","input":{"path":"build.log"},"output":{"stdout":"error E0425"}},{"type":"text","text":"The compiler rejected a name."}]}',
     '2026-01-01T00:01:00Z','{"usage":{"inputTokens":11,"outputTokens":7}}','2026-01-01T00:01:00Z','2026-01-01T00:01:00Z'),
    ('discarded','visible','u',1,'{"id":"discarded","role":"assistant","parts":[{"type":"text","text":"OMIT_REGENERATED"}]}',
     '2026-01-01T00:02:00Z','{}','2026-01-01T00:02:00Z','2026-01-01T00:02:00Z'),
    ('u','visible',NULL,0,
     '{"id":"u","role":"user","parts":[{"type":"text","text":"Read the attached build log."},{"type":"file","filename":"build.log","mediaType":"text/plain","url":"data:text/plain;base64,T01JVF9BVFRBQ0hNRU5U"}]}',
     '2026-01-01T00:00:00Z','{}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z'),
    ('p','incognito',NULL,0,'{"id":"p","role":"user","parts":[{"type":"text","text":"OMIT_PRIVATE_CONTENT"}]}',
     '2026-01-01T00:00:00Z','{}','2026-01-01T00:00:00Z','2026-01-01T00:00:00Z');
