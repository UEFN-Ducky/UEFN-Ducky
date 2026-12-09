-- How a blob's `text` is stored: 0 plain text (every row before this step), 1 zlib of
-- its UTF-8 bytes (repos/ledger.blob_put). `size` is the stored byte count from now on.
ALTER TABLE blobs ADD COLUMN codec INTEGER NOT NULL DEFAULT 0;
