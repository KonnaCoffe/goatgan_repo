-- The database lease (docs/architecture.md 7.3): the server using the database
-- holds the one row and renews it. Servers on a database server take it; a
-- SQLite file is guarded by goatgan.lock, and the table is here so every
-- database has the same tables.
CREATE TABLE server_lease (
  id INTEGER PRIMARY KEY CHECK (id = 1),
  holder TEXT NOT NULL,
  expires_at INTEGER NOT NULL
);
