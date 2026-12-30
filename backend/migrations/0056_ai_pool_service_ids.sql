-- A stale console may still address a deleted service. Keep SQLite from
-- assigning its id to a new service, even when the pool was emptied.
CREATE TABLE ai_pool_services_new (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  name TEXT NOT NULL,
  endpoint TEXT NOT NULL,
  nonce TEXT NOT NULL,
  ciphertext TEXT NOT NULL,
  model TEXT NOT NULL DEFAULT '',
  models TEXT NOT NULL DEFAULT '[]',
  timeout_seconds INTEGER NOT NULL DEFAULT 60,
  concurrency INTEGER NOT NULL DEFAULT 2,
  enabled INTEGER NOT NULL DEFAULT 1,
  position INTEGER NOT NULL DEFAULT 0,
  created_at TEXT NOT NULL DEFAULT (datetime('now')),
  updated_at TEXT NOT NULL DEFAULT (datetime('now')),
  provider_id INTEGER
);

INSERT INTO ai_pool_services_new (
  id, name, endpoint, nonce, ciphertext, model, models, timeout_seconds,
  concurrency, enabled, position, created_at, updated_at, provider_id
)
SELECT id, name, endpoint, nonce, ciphertext, model, models, timeout_seconds,
       concurrency, enabled, position, created_at, updated_at, provider_id
FROM ai_pool_services;

DROP TABLE ai_pool_services;
ALTER TABLE ai_pool_services_new RENAME TO ai_pool_services;
