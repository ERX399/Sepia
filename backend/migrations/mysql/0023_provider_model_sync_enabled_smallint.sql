-- `provider_model_sync.enabled` was the only MySQL boolean column typed
-- BOOLEAN (TINYINT); every other boolean is SMALLINT, and the sqlx Any driver
-- cannot read a TINYINT column at all. A primary's configuration snapshot
-- reads each synced table with `SELECT *`, so it failed as soon as this table
-- had a row and no replica could sync from a MySQL primary. Align the column
-- with the schema's boolean convention; the stored 0/1 values are unchanged.
ALTER TABLE `provider_model_sync` MODIFY `enabled` SMALLINT NOT NULL DEFAULT 0;
