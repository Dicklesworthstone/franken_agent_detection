-- Sanitized projection of Bonsai's v2 SQLite layout documented in CASS #549.
CREATE TABLE durable_schema(singleton INTEGER PRIMARY KEY, version INTEGER NOT NULL);
CREATE TABLE conversations(id INTEGER PRIMARY KEY, record TEXT NOT NULL);
CREATE TABLE entries(id INTEGER PRIMARY KEY, record TEXT NOT NULL);
CREATE TABLE documents(id INTEGER PRIMARY KEY, retired_at INTEGER, record TEXT NOT NULL);
CREATE TABLE document_revisions(document_id INTEGER, seq INTEGER, kind TEXT, content TEXT, PRIMARY KEY(document_id, seq));
INSERT INTO durable_schema VALUES (1,2);
INSERT INTO conversations VALUES (1,'{"id":1}'), (2,'{"id":2,"parent":{"conversationId":1,"at":13}}');
INSERT INTO documents VALUES (20,NULL,'{"id":20,"kind":"kay.session","scope":{"kind":"session"}}');
INSERT INTO document_revisions VALUES
(20,1,'base','{"name":"Original name","cwd":"/initial","incarnation":"internal-field"}'),
(20,2,'delta','[["s",["name"],"Chosen name"]]');
INSERT INTO entries VALUES
(10,'{"id":10,"conversationId":1,"kind":"kay.context-message","model":[{"role":"user","content":"Injected workspace primer","timestamp":1700000000000}]}'),
(11,'{"id":11,"conversationId":1,"kind":"pi.user","model":[{"role":"user","content":"Investigate the index","timestamp":1700000001000}]}'),
(12,'{"id":12,"conversationId":1,"kind":"pi.assistant","model":[{"role":"assistant","content":[{"type":"text","text":"Looking now"}],"model":"sample-model","provider":"sample-provider","usage":{"input":15,"output":3,"cacheRead":2},"timestamp":1700000002000}]}'),
(13,'{"id":13,"conversationId":2,"kind":"pi.user","model":[{"role":"user","content":"Fork question","timestamp":1700000003000}]}');
