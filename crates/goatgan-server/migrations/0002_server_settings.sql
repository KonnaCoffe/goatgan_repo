-- Server settings changed in the console (docs/architecture.md 8.2). A row wins
-- over the same setting in the configuration file; no row means the file's value.
-- Keys: 'listen' (server.listen), 'baseUrl' (server.baseUrl).
CREATE TABLE server_settings (
  key TEXT PRIMARY KEY,
  value TEXT NOT NULL,
  updated_at INTEGER NOT NULL,
  updated_by TEXT NOT NULL DEFAULT ''
);
