-- Udeler Reborn Experimental Zone Backend (Cloudflare D1 / SQLite)
-- Apply locally:  npx wrangler d1 execute udeler-experimental --local --file=./schema.sql
-- Apply remote:   npx wrangler d1 execute udeler-experimental --remote --file=./schema.sql

PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS users (
  id TEXT PRIMARY KEY,                          -- "<provider>:<provider_user_id>"
  provider TEXT NOT NULL CHECK (provider IN ('discord', 'github')),
  provider_user_id TEXT NOT NULL,
  username TEXT NOT NULL,
  display_name TEXT,
  avatar_url TEXT,
  accepted_terms_version INTEGER NOT NULL DEFAULT 0,
  accepted_at TEXT,
  revoked INTEGER NOT NULL DEFAULT 0,
  revoke_reason TEXT,
  created_at TEXT NOT NULL,
  updated_at TEXT NOT NULL,
  UNIQUE(provider, provider_user_id)
);

CREATE TABLE IF NOT EXISTS sessions (
  token_hash TEXT PRIMARY KEY,                  -- SHA-256 hex of opaque session token
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  created_at TEXT NOT NULL,
  last_seen_at TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  revoked INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_sessions_user_id ON sessions(user_id);
CREATE INDEX IF NOT EXISTS idx_sessions_expires_at ON sessions(expires_at);

CREATE TABLE IF NOT EXISTS oauth_states (
  state TEXT PRIMARY KEY,                       -- 256-bit random server state sent to Discord/GitHub
  provider TEXT NOT NULL CHECK (provider IN ('discord', 'github')),
  redirect_port INTEGER NOT NULL,
  app_state TEXT NOT NULL,                      -- Desktop app's 256-bit random nonce
  expires_at TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_oauth_states_expires_at ON oauth_states(expires_at);

CREATE TABLE IF NOT EXISTS exchange_codes (
  code_hash TEXT PRIMARY KEY,                   -- SHA-256 hex of 60-second single-use exchange code
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  app_state TEXT NOT NULL,
  expires_at TEXT NOT NULL,
  used INTEGER NOT NULL DEFAULT 0
);

CREATE INDEX IF NOT EXISTS idx_exchange_codes_expires_at ON exchange_codes(expires_at);

-- Immutable audit trail of every Terms & Liability Waiver agreement
CREATE TABLE IF NOT EXISTS terms_consents (
  id INTEGER PRIMARY KEY AUTOINCREMENT,
  user_id TEXT NOT NULL REFERENCES users(id) ON DELETE CASCADE,
  provider TEXT NOT NULL,
  provider_user_id TEXT NOT NULL,
  username TEXT NOT NULL,
  terms_version INTEGER NOT NULL,
  terms_sha256 TEXT NOT NULL,
  accepted_at TEXT NOT NULL,
  app_version TEXT,
  platform TEXT,
  ip_hash TEXT,                                 -- Salted SHA-256 of client IP (no raw IP stored)
  user_agent TEXT
);

CREATE INDEX IF NOT EXISTS idx_terms_consents_user_id ON terms_consents(user_id);
CREATE INDEX IF NOT EXISTS idx_terms_consents_version ON terms_consents(terms_version);
