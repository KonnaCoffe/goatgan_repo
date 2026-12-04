-- Goatgan Repo schema for SQL Server 2019+: the same tables as the SQLite
-- migrations. Times are Unix seconds. Text is NVARCHAR and compares code
-- unit by code unit (Latin1_General_100_BIN2), except project keys and e-mail
-- addresses, which ignore case. Indexed text is sized to fit 1700-byte keys;
-- the service keeps paths within 760 characters. SQL Server allows one
-- cascade path to a table, so project_assets cascades only from assets.

CREATE TABLE repositories (
  id BIGINT IDENTITY(1,1) PRIMARY KEY,
  name NVARCHAR(255) COLLATE Latin1_General_100_BIN2 NOT NULL UNIQUE,
  format NVARCHAR(64) COLLATE Latin1_General_100_BIN2 NOT NULL,
  kind NVARCHAR(16) COLLATE Latin1_General_100_BIN2 NOT NULL CHECK (kind IN ('hosted','proxy','group')),
  config_json NVARCHAR(MAX) NOT NULL DEFAULT '{}',
  created_at BIGINT NOT NULL,
  updated_at BIGINT NOT NULL,
  active BIGINT NOT NULL DEFAULT 1 CHECK (active IN (0, 1)),
  storage NVARCHAR(255) COLLATE Latin1_General_100_BIN2 NOT NULL DEFAULT 'default'
);
GO
CREATE TABLE blobs (
  storage NVARCHAR(255) COLLATE Latin1_General_100_BIN2 NOT NULL,
  sha256 NVARCHAR(64) COLLATE Latin1_General_100_BIN2 NOT NULL,
  size BIGINT NOT NULL,
  created_at BIGINT NOT NULL,
  ref_count BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (storage, sha256)
);
GO
CREATE TABLE assets (
  id BIGINT IDENTITY(1,1) PRIMARY KEY,
  repo_id BIGINT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
  path NVARCHAR(760) COLLATE Latin1_General_100_BIN2 NOT NULL,
  blob_sha256 NVARCHAR(64) COLLATE Latin1_General_100_BIN2 NOT NULL,
  kind NVARCHAR(64) COLLATE Latin1_General_100_BIN2 NOT NULL DEFAULT '',
  content_type NVARCHAR(255) NOT NULL DEFAULT 'application/octet-stream',
  size BIGINT NOT NULL,
  origin NVARCHAR(16) COLLATE Latin1_General_100_BIN2 NOT NULL CHECK (origin IN ('upload','proxy','import')),
  cached_at BIGINT NOT NULL,
  expires_at BIGINT,
  upstream_etag NVARCHAR(1024) NOT NULL DEFAULT '',
  upstream_last_modified NVARCHAR(255) NOT NULL DEFAULT '',
  last_accessed_at BIGINT NOT NULL,
  UNIQUE (repo_id, path)
);
GO
CREATE INDEX idx_assets_blob ON assets(blob_sha256);
GO
CREATE TABLE negative_cache (
  repo_id BIGINT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
  path NVARCHAR(760) COLLATE Latin1_General_100_BIN2 NOT NULL,
  "until" BIGINT NOT NULL,
  PRIMARY KEY NONCLUSTERED (repo_id, path)
);
GO
CREATE TABLE users (
  id BIGINT IDENTITY(1,1) PRIMARY KEY,
  username NVARCHAR(255) COLLATE Latin1_General_100_BIN2 NOT NULL UNIQUE,
  password_hash NVARCHAR(255) NOT NULL,
  role NVARCHAR(16) COLLATE Latin1_General_100_BIN2 NOT NULL DEFAULT 'reader',
  created_at BIGINT NOT NULL,
  display_name NVARCHAR(255) NOT NULL DEFAULT '',
  email NVARCHAR(320) COLLATE Latin1_General_100_CI_AS NOT NULL DEFAULT ''
);
GO
-- An address belongs to one account, ignoring case.
CREATE UNIQUE INDEX idx_users_email ON users(email) WHERE email <> '';
GO
CREATE TABLE api_tokens (
  id BIGINT IDENTITY(1,1) PRIMARY KEY,
  user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  token_hash NVARCHAR(128) COLLATE Latin1_General_100_BIN2 NOT NULL UNIQUE,
  name NVARCHAR(255) NOT NULL,
  expires_at BIGINT,
  scopes NVARCHAR(255) NOT NULL DEFAULT 'read,write',
  created_at BIGINT NOT NULL DEFAULT 0,
  last_used_at BIGINT,
  secret NVARCHAR(MAX)
);
GO
CREATE TABLE repo_permissions (
  user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  repo_id BIGINT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
  perm NVARCHAR(16) COLLATE Latin1_General_100_BIN2 NOT NULL CHECK (perm IN ('read','write','admin')),
  PRIMARY KEY (user_id, repo_id)
);
GO
CREATE TABLE audit_log (
  id BIGINT IDENTITY(1,1) PRIMARY KEY,
  at BIGINT NOT NULL,
  username NVARCHAR(255) COLLATE Latin1_General_100_BIN2 NOT NULL DEFAULT '',
  action NVARCHAR(255) COLLATE Latin1_General_100_BIN2 NOT NULL,
  target NVARCHAR(MAX) NOT NULL DEFAULT '',
  detail_json NVARCHAR(MAX) NOT NULL DEFAULT '{}'
);
GO
CREATE INDEX audit_log_username_id ON audit_log(username, id);
GO
CREATE TABLE console_sessions (
  id BIGINT IDENTITY(1,1) PRIMARY KEY,
  id_hash NVARCHAR(128) COLLATE Latin1_General_100_BIN2 NOT NULL UNIQUE,
  user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  created_at BIGINT NOT NULL,
  expires_at BIGINT NOT NULL
);
GO
CREATE INDEX idx_console_sessions_user ON console_sessions(user_id);
GO
CREATE TABLE password_resets (
  token_hash NVARCHAR(128) COLLATE Latin1_General_100_BIN2 PRIMARY KEY,
  user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  expires_at BIGINT NOT NULL
);
GO
CREATE INDEX idx_password_resets_user ON password_resets(user_id);
GO
CREATE TABLE cargo_crate_owners (
  repo_id BIGINT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
  crate NVARCHAR(255) COLLATE Latin1_General_100_BIN2 NOT NULL,
  user_id BIGINT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  created_at BIGINT NOT NULL,
  PRIMARY KEY (repo_id, crate, user_id)
);
GO
CREATE TABLE cargo_crates (
  repo_id BIGINT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
  crate NVARCHAR(255) COLLATE Latin1_General_100_BIN2 NOT NULL,
  description NVARCHAR(MAX) NOT NULL DEFAULT '',
  PRIMARY KEY (repo_id, crate)
);
GO
CREATE TABLE oci_referrers (
  asset_id BIGINT PRIMARY KEY REFERENCES assets(id) ON DELETE CASCADE,
  subject NVARCHAR(128) COLLATE Latin1_General_100_BIN2 NOT NULL,
  media_type NVARCHAR(255) NOT NULL,
  artifact_type NVARCHAR(255) NOT NULL DEFAULT '',
  size BIGINT NOT NULL,
  annotations NVARCHAR(MAX) NOT NULL DEFAULT ''
);
GO
CREATE INDEX oci_referrers_subject ON oci_referrers(subject);
GO
CREATE TABLE projects (
  id BIGINT IDENTITY(1,1) PRIMARY KEY,
  repo_id BIGINT NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
  project_key NVARCHAR(512) COLLATE Latin1_General_100_CI_AS NOT NULL,
  scope NVARCHAR(255) NOT NULL DEFAULT '',
  name NVARCHAR(512) NOT NULL,
  description NVARCHAR(MAX) NOT NULL DEFAULT '',
  license NVARCHAR(1024) NOT NULL DEFAULT '',
  homepage NVARCHAR(2048) NOT NULL DEFAULT '',
  created_at BIGINT NOT NULL,
  updated_at BIGINT NOT NULL,
  UNIQUE (repo_id, project_key)
);
GO
CREATE TABLE project_versions (
  id BIGINT IDENTITY(1,1) PRIMARY KEY,
  project_id BIGINT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
  version NVARCHAR(255) COLLATE Latin1_General_100_BIN2 NOT NULL,
  release_type NVARCHAR(16) COLLATE Latin1_General_100_BIN2 NOT NULL
    CHECK (release_type IN ('stable','snapshot','alpha','beta','rc','pre')),
  created_at BIGINT NOT NULL,
  updated_at BIGINT NOT NULL,
  UNIQUE (project_id, version)
);
GO
CREATE INDEX idx_project_versions_updated ON project_versions(updated_at);
GO
CREATE TABLE project_assets (
  asset_id BIGINT PRIMARY KEY REFERENCES assets(id) ON DELETE CASCADE,
  project_id BIGINT NOT NULL REFERENCES projects(id),
  version_id BIGINT REFERENCES project_versions(id)
);
GO
CREATE INDEX idx_project_assets_project ON project_assets(project_id);
GO
CREATE INDEX idx_project_assets_version ON project_assets(version_id);
GO
CREATE TABLE project_index_state (
  repo_id BIGINT PRIMARY KEY REFERENCES repositories(id) ON DELETE CASCADE,
  indexed_at BIGINT NOT NULL
);
GO
CREATE TABLE server_settings (
  "key" NVARCHAR(255) COLLATE Latin1_General_100_BIN2 PRIMARY KEY,
  value NVARCHAR(MAX) NOT NULL,
  updated_at BIGINT NOT NULL,
  updated_by NVARCHAR(255) NOT NULL DEFAULT ''
);
GO
CREATE TABLE server_lease (
  id BIGINT PRIMARY KEY CHECK (id = 1),
  holder NVARCHAR(255) NOT NULL,
  expires_at BIGINT NOT NULL
);
