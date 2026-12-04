-- no-transaction
-- Named storages (docs/architecture.md 2.1). A repository keeps its files in
-- one storage, chosen when it is made; a blob row belongs to one storage, so
-- the same content in two storages is two rows. Existing rows go to 'default'.
--
-- blobs gets a two-column key, and assets loses its reference to blobs(sha256),
-- which is no longer unique. Both tables are rebuilt with foreign keys off so
-- dropping assets does not cascade to the tables that refer to it.
PRAGMA foreign_keys = OFF;
BEGIN;

ALTER TABLE repositories ADD COLUMN storage TEXT NOT NULL DEFAULT 'default';

CREATE TABLE blobs_new (
  storage TEXT NOT NULL,
  sha256 TEXT NOT NULL,
  size INTEGER NOT NULL,
  created_at INTEGER NOT NULL,
  ref_count INTEGER NOT NULL DEFAULT 0,
  PRIMARY KEY (storage, sha256)
);
INSERT INTO blobs_new(storage, sha256, size, created_at, ref_count)
  SELECT 'default', sha256, size, created_at, ref_count FROM blobs;
DROP TABLE blobs;
ALTER TABLE blobs_new RENAME TO blobs;

CREATE TABLE assets_new (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  repo_id INTEGER NOT NULL REFERENCES repositories(id) ON DELETE CASCADE,
  path TEXT NOT NULL,
  blob_sha256 TEXT NOT NULL,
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
INSERT INTO assets_new(id, repo_id, path, blob_sha256, kind, content_type, size, origin, cached_at,
                       expires_at, upstream_etag, upstream_last_modified, last_accessed_at)
  SELECT id, repo_id, path, blob_sha256, kind, content_type, size, origin, cached_at,
         expires_at, upstream_etag, upstream_last_modified, last_accessed_at FROM assets;
DROP TABLE assets;
ALTER TABLE assets_new RENAME TO assets;
CREATE INDEX idx_assets_blob ON assets(blob_sha256);
CREATE INDEX idx_assets_repo_path ON assets(repo_id, path);

COMMIT;
PRAGMA foreign_keys = ON;
