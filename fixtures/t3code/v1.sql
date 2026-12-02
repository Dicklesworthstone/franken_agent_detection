-- T3 Code migration 005 projection columns; fixture data is synthetic.
CREATE TABLE IF NOT EXISTS projection_projects (
  project_id TEXT PRIMARY KEY,
  title TEXT NOT NULL,
  workspace_root TEXT NOT NULL,
  default_model TEXT,
  scripts_json TEXT NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  deleted_at TEXT
);
CREATE TABLE IF NOT EXISTS projection_threads (
  thread_id TEXT PRIMARY KEY,
  project_id TEXT NOT NULL,
  title TEXT NOT NULL,
  model TEXT NOT NULL,
  branch TEXT,
  worktree_path TEXT,
  latest_turn_id TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  deleted_at TEXT
);
CREATE TABLE IF NOT EXISTS projection_thread_messages (
  message_id TEXT PRIMARY KEY,
  thread_id TEXT NOT NULL,
  turn_id TEXT,
  role TEXT NOT NULL,
  text TEXT NOT NULL,
  is_streaming INTEGER NOT NULL,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL
);
INSERT INTO projection_projects VALUES
('prj','Project','/repo/t3-work',NULL,'[]','2026-01-02T03:04:05Z','2026-01-02T03:04:05Z',NULL);
INSERT INTO projection_threads VALUES
('legacy','prj','Original title','gpt-5',NULL,NULL,NULL,'2026-01-02T03:04:05Z','2026-01-02T03:04:07Z',NULL);
INSERT INTO projection_thread_messages VALUES
('second','legacy',NULL,'assistant','Legacy answer 世界',0,'2026-01-02T03:04:07.120Z','2026-01-02T03:04:07.120Z'),
('first','legacy',NULL,'user','Legacy question',0,'2026-01-02T03:04:05.001Z','2026-01-02T03:04:05.001Z');
