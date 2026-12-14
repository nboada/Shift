CREATE TABLE IF NOT EXISTS accounts (
  email TEXT PRIMARY KEY,
  token_enc TEXT NOT NULL,
  token_hash TEXT NOT NULL
);
CREATE TABLE IF NOT EXISTS jobs (
  account TEXT NOT NULL,
  draft_id TEXT NOT NULL,
  send_at INTEGER NOT NULL,
  claimed INTEGER,
  attempts INTEGER NOT NULL DEFAULT 0,
  first_try INTEGER,
  PRIMARY KEY (account, draft_id)
);
CREATE INDEX IF NOT EXISTS jobs_due ON jobs (send_at);
