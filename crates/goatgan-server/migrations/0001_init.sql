-- Goatgan Repo schema. Times are Unix seconds.

CREATE TABLE repositories (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL UNIQUE,
  format TEXT NOT NULL,
  kind TEXT NOT NULL CHECK (kind IN ('hosted','proxy','group')),
  config_json TEXT NOT NULL DEFAULT '{}',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  -- A disabled repository refuses every request (docs/architecture.md 3.4).
  active INTEGER NOT NULL DEFAULT 1 CHECK (active IN (0, 1))
);

CREATE TABLE blobs (
  sha256 TEXT PRIMARY KEY,
  size INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  ref_count INTEGER NOT NULL DEFAULT 0
);

CREATE TABLE assets (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  repo_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
  path TEXT NOT NULL,
  blob_sha256 TEXT NOT NULL REFERENCES blobs(sha256),
  kind TEXT NOT NULL DEFAULT '',
  content_type TEXT NOT NULL DEFAULT 'application/octet-stream',
  size INTEGER NOT NULL,
  origin TEXT NOT NULL CHECK (origin IN ('upload','proxy','import')),
  cached_at INTEGER NOT NULL,
  expires_at INTEGER,
  upstream_etag TEXT NOT NULL DEFAULT '',
  upstream_last_modified TEXT NOT NULL DEFAULT '',
  last_accessed_at INTEGER NOT NULL,
  UNIQUE (repo_id, path)
);
CREATE INDEX idx_assets_blob ON assets(blob_sha256);
CREATE INDEX idx_assets_repo_path ON assets(repo_id, path);

CREATE TABLE negative_cache (
  repo_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
  path TEXT NOT NULL,
  until INTEGER NOT NULL,
  PRIMARY KEY (repo_id, path)
);

CREATE TABLE users (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  username TEXT NOT NULL UNIQUE,
  password_hash TEXT NOT NULL,
  role TEXT NOT NULL DEFAULT 'reader',
  created_at INTEGER NOT NULL,
  -- Account details (empty = not set).
  display_name TEXT NOT NULL DEFAULT '',
  email TEXT NOT NULL DEFAULT ''
);
-- A password reset mail goes to one account, so an address belongs to one.
CREATE UNIQUE INDEX idx_users_email ON users(email COLLATE NOCASE) WHERE email <> '';

-- A token's effective rights are min(owner role, scopes).
CREATE TABLE api_tokens (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  token_hash TEXT NOT NULL UNIQUE,
  name TEXT NOT NULL,
  expires_at INTEGER,
  -- Comma-separated scopes.
  scopes TEXT NOT NULL DEFAULT 'read,write',
  created_at INTEGER NOT NULL DEFAULT 0,
  -- When the token last authenticated a request, shown in the console.
  -- Updated at most once a minute per token.
  last_used_at INTEGER,
  -- The token's value sealed with the server's key (src/token_vault.rs), for
  -- tokens created to be read again. NULL: only the hash is kept.
  secret TEXT
);

CREATE TABLE repo_permissions (
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  repo_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
  perm TEXT NOT NULL CHECK (perm IN ('read','write','admin')),
  PRIMARY KEY (user_id, repo_id)
);

CREATE TABLE audit_log (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  at INTEGER NOT NULL,
  username TEXT NOT NULL DEFAULT '',
  action TEXT NOT NULL,
  target TEXT NOT NULL DEFAULT '',
  detail_json TEXT NOT NULL DEFAULT '{}'
);
-- audit.query and GET /api/admin/audit filter by user and page by id.
CREATE INDEX audit_log_username_id ON audit_log(username, id);

-- Console login sessions. The cookie holds a random id; only its SHA-256 is
-- stored, like API tokens. Rows go with their user (foreign key) and are
-- deleted on logout and on a password change.
CREATE TABLE console_sessions (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  id_hash TEXT NOT NULL UNIQUE,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  expires_at INTEGER NOT NULL
);
CREATE INDEX idx_console_sessions_user ON console_sessions(user_id);

-- Outstanding password reset links. Only the SHA-256 of a token is stored, like
-- API tokens. A row is deleted when it is used, when the password or address of
-- its user changes, and with its user (foreign key).
CREATE TABLE password_resets (
  token_hash TEXT PRIMARY KEY,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  expires_at INTEGER NOT NULL
);
CREATE INDEX idx_password_resets_user ON password_resets(user_id);

-- Cargo: crate owners (`cargo owner`) and descriptions for `cargo search`.
-- `crate` is the lowercase crate name, like the index file path.
CREATE TABLE cargo_crate_owners (
  repo_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
  crate TEXT NOT NULL,
  user_id INTEGER NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  created_at INTEGER NOT NULL,
  PRIMARY KEY (repo_id, crate, user_id)
);

CREATE TABLE cargo_crates (
  repo_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
  crate TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  PRIMARY KEY (repo_id, crate)
);

-- Manifests pushed with a `subject`, for the OCI referrers API
-- (GET /v2/<name>/referrers/<digest>). One row per manifest asset (the
-- `<image>/_manifests/sha256/<hex>` path); it goes when the asset goes.
CREATE TABLE oci_referrers (
  asset_id INTEGER PRIMARY KEY REFERENCES assets(id) ON DELETE CASCADE,
  subject TEXT NOT NULL,
  media_type TEXT NOT NULL,
  artifact_type TEXT NOT NULL DEFAULT '',
  size INTEGER NOT NULL,
  annotations TEXT NOT NULL DEFAULT ''
);
CREATE INDEX oci_referrers_subject ON oci_referrers(subject);

-- Projects and versions (docs/architecture.md chapter 5). They are derived from
-- the stored files: each file a format files under a project links to it
-- (and to a version), and a version or project goes with its last file.
CREATE TABLE projects (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  repo_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
  project_key TEXT NOT NULL COLLATE NOCASE,
  scope TEXT NOT NULL DEFAULT '',
  name TEXT NOT NULL,
  description TEXT NOT NULL DEFAULT '',
  license TEXT NOT NULL DEFAULT '',
  homepage TEXT NOT NULL DEFAULT '',
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  UNIQUE (repo_id, project_key)
);

CREATE TABLE project_versions (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  version TEXT NOT NULL,
  release_type TEXT NOT NULL
    CHECK (release_type IN ('stable','snapshot','alpha','beta','rc','pre')),
  created_at INTEGER NOT NULL,
  updated_at INTEGER NOT NULL,
  UNIQUE (project_id, version)
);
CREATE INDEX idx_project_versions_updated ON project_versions(updated_at);

-- `version_id` is NULL for files about the whole project (npm packuments).
CREATE TABLE project_assets (
  asset_id INTEGER PRIMARY KEY REFERENCES assets(id) ON DELETE CASCADE,
  project_id INTEGER NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  version_id INTEGER REFERENCES project_versions(id) ON DELETE CASCADE
);
CREATE INDEX idx_project_assets_project ON project_assets(project_id);
CREATE INDEX idx_project_assets_version ON project_assets(version_id);

-- Repositories whose files have all been indexed. A repository without a row
-- (new, or its reindex was interrupted) is indexed in the background at startup.
CREATE TABLE project_index_state (
  repo_id INTEGER PRIMARY KEY REFERENCES repositories(id) ON DELETE CASCADE,
  indexed_at INTEGER NOT NULL
);
