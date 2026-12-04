-- Goatgan Repo schema for MySQL 8.0.19+ and MariaDB 10.6+: the same tables as
-- the SQLite migrations. Times are Unix seconds. Text compares byte by byte
-- (utf8mb4_bin), like SQLite, except project keys and e-mail addresses, which
-- ignore case. Indexed text is VARCHAR sized to fit InnoDB's 3072-byte keys;
-- the service keeps paths within 760 characters.

CREATE TABLE repositories (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  name VARCHAR(255) NOT NULL UNIQUE,
  format VARCHAR(64) NOT NULL,
  kind VARCHAR(16) NOT NULL CHECK (kind IN ('hosted','proxy','group')),
  config_json LONGTEXT NOT NULL DEFAULT ('{}'),
  created_at BIGINT NOT NULL,
  updated_at BIGINT NOT NULL,
  active BIGINT NOT NULL DEFAULT 1 CHECK (active IN (0, 1)),
  storage VARCHAR(255) NOT NULL DEFAULT 'default'
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE blobs (
  storage VARCHAR(255) NOT NULL,
  sha256 VARCHAR(64) NOT NULL,
  size BIGINT NOT NULL,
  created_at BIGINT NOT NULL,
  ref_count BIGINT NOT NULL DEFAULT 0,
  PRIMARY KEY (storage, sha256)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE assets (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  repo_id BIGINT NOT NULL,
  path VARCHAR(760) NOT NULL,
  blob_sha256 VARCHAR(64) NOT NULL,
  kind VARCHAR(64) NOT NULL DEFAULT '',
  content_type VARCHAR(255) NOT NULL DEFAULT 'application/octet-stream',
  size BIGINT NOT NULL,
  origin VARCHAR(16) NOT NULL CHECK (origin IN ('upload','proxy','import')),
  cached_at BIGINT NOT NULL,
  expires_at BIGINT,
  upstream_etag VARCHAR(1024) NOT NULL DEFAULT '',
  upstream_last_modified VARCHAR(255) NOT NULL DEFAULT '',
  last_accessed_at BIGINT NOT NULL,
  UNIQUE (repo_id, path),
  FOREIGN KEY (repo_id) REFERENCES repositories(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
CREATE INDEX idx_assets_blob ON assets(blob_sha256);

CREATE TABLE negative_cache (
  repo_id BIGINT NOT NULL,
  path VARCHAR(760) NOT NULL,
  `until` BIGINT NOT NULL,
  PRIMARY KEY (repo_id, path),
  FOREIGN KEY (repo_id) REFERENCES repositories(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE users (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  username VARCHAR(255) NOT NULL UNIQUE,
  password_hash VARCHAR(255) NOT NULL,
  role VARCHAR(16) NOT NULL DEFAULT 'reader',
  created_at BIGINT NOT NULL,
  display_name VARCHAR(255) NOT NULL DEFAULT '',
  email VARCHAR(320) COLLATE utf8mb4_general_ci NOT NULL DEFAULT '',
  -- An address belongs to one account, ignoring case; empty is no address.
  email_key VARCHAR(320) COLLATE utf8mb4_general_ci AS (NULLIF(email, '')) VIRTUAL,
  UNIQUE (email_key)
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE api_tokens (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  user_id BIGINT NOT NULL,
  token_hash VARCHAR(128) NOT NULL UNIQUE,
  name VARCHAR(255) NOT NULL,
  expires_at BIGINT,
  scopes VARCHAR(255) NOT NULL DEFAULT 'read,write',
  created_at BIGINT NOT NULL DEFAULT 0,
  last_used_at BIGINT,
  secret TEXT,
  FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE repo_permissions (
  user_id BIGINT NOT NULL,
  repo_id BIGINT NOT NULL,
  perm VARCHAR(16) NOT NULL CHECK (perm IN ('read','write','admin')),
  PRIMARY KEY (user_id, repo_id),
  FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE,
  FOREIGN KEY (repo_id) REFERENCES repositories(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE audit_log (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  at BIGINT NOT NULL,
  username VARCHAR(255) NOT NULL DEFAULT '',
  action VARCHAR(255) NOT NULL,
  target TEXT NOT NULL DEFAULT (''),
  detail_json LONGTEXT NOT NULL DEFAULT ('{}')
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
CREATE INDEX audit_log_username_id ON audit_log(username, id);

CREATE TABLE console_sessions (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  id_hash VARCHAR(128) NOT NULL UNIQUE,
  user_id BIGINT NOT NULL,
  created_at BIGINT NOT NULL,
  expires_at BIGINT NOT NULL,
  FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE password_resets (
  token_hash VARCHAR(128) PRIMARY KEY,
  user_id BIGINT NOT NULL,
  expires_at BIGINT NOT NULL,
  FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE cargo_crate_owners (
  repo_id BIGINT NOT NULL,
  crate VARCHAR(255) NOT NULL,
  user_id BIGINT NOT NULL,
  created_at BIGINT NOT NULL,
  PRIMARY KEY (repo_id, crate, user_id),
  FOREIGN KEY (repo_id) REFERENCES repositories(id) ON DELETE CASCADE,
  FOREIGN KEY (user_id) REFERENCES users(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE cargo_crates (
  repo_id BIGINT NOT NULL,
  crate VARCHAR(255) NOT NULL,
  description TEXT NOT NULL DEFAULT (''),
  PRIMARY KEY (repo_id, crate),
  FOREIGN KEY (repo_id) REFERENCES repositories(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE oci_referrers (
  asset_id BIGINT PRIMARY KEY,
  subject VARCHAR(128) NOT NULL,
  media_type VARCHAR(255) NOT NULL,
  artifact_type VARCHAR(255) NOT NULL DEFAULT '',
  size BIGINT NOT NULL,
  annotations MEDIUMTEXT NOT NULL DEFAULT (''),
  FOREIGN KEY (asset_id) REFERENCES assets(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
CREATE INDEX oci_referrers_subject ON oci_referrers(subject);

CREATE TABLE projects (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  repo_id BIGINT NOT NULL,
  project_key VARCHAR(512) COLLATE utf8mb4_general_ci NOT NULL,
  scope VARCHAR(255) NOT NULL DEFAULT '',
  name VARCHAR(512) NOT NULL,
  description MEDIUMTEXT NOT NULL DEFAULT (''),
  license VARCHAR(1024) NOT NULL DEFAULT '',
  homepage VARCHAR(2048) NOT NULL DEFAULT '',
  created_at BIGINT NOT NULL,
  updated_at BIGINT NOT NULL,
  UNIQUE (repo_id, project_key),
  FOREIGN KEY (repo_id) REFERENCES repositories(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE project_versions (
  id BIGINT AUTO_INCREMENT PRIMARY KEY,
  project_id BIGINT NOT NULL,
  version VARCHAR(255) NOT NULL,
  release_type VARCHAR(16) NOT NULL
    CHECK (release_type IN ('stable','snapshot','alpha','beta','rc','pre')),
  created_at BIGINT NOT NULL,
  updated_at BIGINT NOT NULL,
  UNIQUE (project_id, version),
  FOREIGN KEY (project_id) REFERENCES projects(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
CREATE INDEX idx_project_versions_updated ON project_versions(updated_at);

CREATE TABLE project_assets (
  asset_id BIGINT PRIMARY KEY,
  project_id BIGINT NOT NULL,
  version_id BIGINT,
  FOREIGN KEY (asset_id) REFERENCES assets(id) ON DELETE CASCADE,
  FOREIGN KEY (project_id) REFERENCES projects(id) ON DELETE CASCADE,
  FOREIGN KEY (version_id) REFERENCES project_versions(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
CREATE INDEX idx_project_assets_project ON project_assets(project_id);
CREATE INDEX idx_project_assets_version ON project_assets(version_id);

CREATE TABLE project_index_state (
  repo_id BIGINT PRIMARY KEY,
  indexed_at BIGINT NOT NULL,
  FOREIGN KEY (repo_id) REFERENCES repositories(id) ON DELETE CASCADE
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE server_settings (
  `key` VARCHAR(255) PRIMARY KEY,
  value TEXT NOT NULL,
  updated_at BIGINT NOT NULL,
  updated_by VARCHAR(255) NOT NULL DEFAULT ''
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;

CREATE TABLE server_lease (
  id BIGINT PRIMARY KEY CHECK (id = 1),
  holder VARCHAR(255) NOT NULL,
  expires_at BIGINT NOT NULL
) ENGINE=InnoDB DEFAULT CHARSET=utf8mb4 COLLATE=utf8mb4_bin;
