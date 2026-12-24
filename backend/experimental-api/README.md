## What It Does

1. **Discord & GitHub OAuth Linking** (`identify` / `read:user` minimal scopes only; client secrets stay strictly on the server).
2. **Single-Use 60s Loopback Exchange Codes** (session tokens never appear in browser URLs or history; only SHA-256 hashes of session tokens are stored in D1).
3. **Immutable Terms & Liability Waiver Audit Log (`terms_consents`)** recording `(provider, provider_user_id, username, terms_version, terms_sha256, accepted_at, app_version, platform, salted ip_hash)`.
4. **Online-Only Verification (`GET /v1/experimental/status`)** — desktop clients fail closed whenever offline, revoked, or when `REQUIRED_TERMS_VERSION` is bumped.

---

## Free Setup & Deployment (5 Minutes)

### 1. Install dependencies & sign in to Cloudflare

```bash
cd backend/experimental-api
npm install
npx wrangler login
```

### 2. Create the free D1 SQLite database & apply schema

```bash
cp wrangler.example.toml wrangler.toml
npx wrangler d1 create udeler-experimental
```

Copy the `database_id` printed by Wrangler into `wrangler.toml` (which is gitignored so your personal database ID is never pushed to GitHub), keeping `binding = "DB"`, then apply the schema:

```bash
npm run db:migrate:remote
```

### 3. Configure Discord & GitHub OAuth Apps

Set `PUBLIC_BASE_URL` in `wrangler.toml` to either:

- your free Workers URL (e.g. `https://udeler-experimental-api.<your-subdomain>.workers.dev`), **or**
- a custom domain on Cloudflare (e.g. `https://experimental-api.udeler-reborn.ddns.net`).

Then register the two callback URLs:

- **Discord Developer Portal** → OAuth2 → Redirects:
  `<PUBLIC_BASE_URL>/v1/auth/callback/discord`
- **GitHub** → Settings → Developer settings → OAuth Apps → Authorization callback URL:
  `<PUBLIC_BASE_URL>/v1/auth/callback/github`

### 4. Set secrets (never committed to git)

```bash
npx wrangler secret put DISCORD_CLIENT_ID
npx wrangler secret put DISCORD_CLIENT_SECRET
npx wrangler secret put GITHUB_CLIENT_ID
npx wrangler secret put GITHUB_CLIENT_SECRET
npx wrangler secret put IP_HASH_SALT
```

_(For `IP_HASH_SALT`, generate any random 32-byte hex string via `openssl rand -hex 32`.)_

### 5. Deploy!

```bash
npm run deploy
```

Verify it is live:

```bash
curl https://<your-worker-url>/v1/health
# {"ok":true,"required_terms_version":1}
```

### 6. Point the desktop app to your Worker URL

Update `DEFAULT_EXPERIMENTAL_API_URL` in `crates/udeler-core/src/experimental.rs` (or pass `UDELER_EXPERIMENTAL_API_URL=https://...` at build time / runtime).

---

## Local Testing

```bash
npm run db:migrate:local
npm run dev
```

Then run Udeler Reborn locally against the dev worker:

```bash
UDELER_EXPERIMENTAL_API_URL=http://127.0.0.1:8787 cargo run -p udeler-ui
```

---

## Admin Operations (D1 SQL)

- **View all recorded Terms agreements:**
  ```bash
  npx wrangler d1 execute udeler-experimental --remote --command "SELECT user_id, username, terms_version, accepted_at, app_version, platform FROM terms_consents ORDER BY id DESC LIMIT 50;"
  ```
- **Revoke a specific user's Experimental Zone access:**
  ```bash
  npx wrangler d1 execute udeler-experimental --remote --command "UPDATE users SET revoked = 1, revoke_reason = 'Access revoked by administrator' WHERE id = 'discord:123456789';"
  ```
- **Require all users to re-accept updated Terms:**
  Edit `TERMS_BODY` in `src/index.ts`, increment `REQUIRED_TERMS_VERSION` in `wrangler.toml`, and run `npm run deploy`.
