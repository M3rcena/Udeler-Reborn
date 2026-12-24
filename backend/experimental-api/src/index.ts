export interface Env {
  DB: D1Database;
  REQUIRED_TERMS_VERSION: string;
  PUBLIC_BASE_URL: string;
  DISCORD_CLIENT_ID?: string;
  DISCORD_CLIENT_SECRET?: string;
  GITHUB_CLIENT_ID?: string;
  GITHUB_CLIENT_SECRET?: string;
  IP_HASH_SALT?: string;
}

type Provider = "discord" | "github";

const TERMS_TITLE = "Experimental Zone Terms & Liability Waiver";
const TERMS_BODY = `UDELER REBORN — EXPERIMENTAL ZONE TERMS & LIABILITY WAIVER

By enabling the Experimental Zone and using any experimental or beta feature in Udeler Reborn, you explicitly acknowledge and agree to all of the following terms:

1. SOLE USER RESPONSIBILITY
Experimental features are unfinished, unverified, and provided strictly "AS IS" without warranty of any kind. You are solely responsible for every action you take using these features.

2. ACCOUNT RISK & PLATFORM TERMS OF SERVICE
Using experimental features may trigger rate limits, violate third-party platform Terms of Service (including Udemy), or result in temporary restrictions, warnings, or permanent suspension/banning of your account(s). The author and contributors of Udeler Reborn bear zero liability and cannot recover restricted or banned accounts.

3. EDUCATIONAL & RESEARCH PURPOSES ONLY
Certain experimental features are developed and provided strictly for educational, technical research, and personal learning purposes only. Using such features against live services or in ways that violate applicable laws, platform policies, or third-party rights carries a serious risk of account suspension/banning or legal action (including lawsuits or DMCA/civil claims by Udemy or other rights holders). You choose to enable and run them entirely at your own legal and personal risk, and the author and contributors of Udeler Reborn accept no responsibility or liability for any resulting claims, bans, or damages.

4. NO LIABILITY FOR DATA LOSS OR INSTABILITY
Experimental features may fail unexpectedly, corrupt local caches or downloads, or change/disappear without notice in future releases. Back up important data before enabling them.

5. ONLINE VERIFICATION & LINKED ACCOUNT REQUIREMENT
Access to the Experimental Zone requires linking a valid Discord or GitHub account and maintaining an active internet connection so Udeler Reborn can verify your recorded agreement online. Experimental features are strictly disabled when offline or if the backend cannot verify your consent.

6. RECORDED CONSENT & REVOCATION
Your provider (Discord or GitHub), account ID, username, accepted Terms version, timestamp, app version, and a salted hash of your IP address are stored in the Udeler Reborn backend as an audit record of your agreement. Access may be revoked at any time, or re-acceptance may be required if these Terms are updated.`;

const SESSION_TTL_MS = 90 * 24 * 60 * 60 * 1000; // 90 days
const OAUTH_STATE_TTL_MS = 10 * 60 * 1000; // 10 minutes
const EXCHANGE_CODE_TTL_MS = 60 * 1000; // 60 seconds

function securityHeaders(contentType = "application/json; charset=utf-8"): Headers {
  const h = new Headers();
  h.set("Content-Type", contentType);
  h.set("Cache-Control", "no-store, max-age=0");
  h.set("Pragma", "no-cache");
  h.set("X-Content-Type-Options", "nosniff");
  h.set("Referrer-Policy", "no-referrer");
  h.set("X-Frame-Options", "DENY");
  return h;
}

function jsonResponse(body: unknown, status = 200): Response {
  return new Response(JSON.stringify(body), {
    status,
    headers: securityHeaders("application/json; charset=utf-8"),
  });
}

function escapeHtml(raw: string): string {
  return raw
    .replaceAll("&", "&amp;")
    .replaceAll("<", "&lt;")
    .replaceAll(">", "&gt;")
    .replaceAll('"', "&quot;")
    .replaceAll("'", "&#39;");
}

function htmlResponse(title: string, message: string, status = 200): Response {
  const html = `<!doctype html>
<html lang="en">
<head>
  <meta charset="utf-8" />
  <meta name="viewport" content="width=device-width,initial-scale=1" />
  <title>${escapeHtml(title)}</title>
  <style>
    body { margin:0; font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Inter, sans-serif; background:#09090b; color:#f4f4f5; display:flex; align-items:center; justify-content:center; min-height:100vh; padding:24px; }
    .card { max-width:460px; width:100%; background:#141418; border:1px solid #27272a; border-radius:16px; padding:28px; box-shadow:0 20px 50px rgba(0,0,0,0.45); }
    h1 { margin:0 0 10px 0; font-size:19px; color:#fbbf24; }
    p { margin:0; font-size:14px; line-height:1.55; color:#d4d4d8; }
  </style>
</head>
<body>
  <div class="card">
    <h1>${escapeHtml(title)}</h1>
    <p>${escapeHtml(message)}</p>
  </div>
</body>
</html>`;
  const headers = securityHeaders("text/html; charset=utf-8");
  headers.set("Content-Security-Policy", "default-src 'none'; style-src 'unsafe-inline'");
  return new Response(html, { status, headers });
}

function bytesToHex(bytes: Uint8Array): string {
  return Array.from(bytes, (b) => b.toString(16).padStart(2, "0")).join("");
}

function randomHex(byteLen = 32): string {
  const buf = new Uint8Array(byteLen);
  crypto.getRandomValues(buf);
  return bytesToHex(buf);
}

async function sha256Hex(input: string): Promise<string> {
  const encoded = new TextEncoder().encode(input);
  const digest = await crypto.subtle.digest("SHA-256", encoded);
  return bytesToHex(new Uint8Array(digest));
}

function timingSafeEqualStr(a: string, b: string): boolean {
  if (a.length !== b.length) return false;
  let diff = 0;
  for (let i = 0; i < a.length; i++) {
    diff |= a.charCodeAt(i) ^ b.charCodeAt(i);
  }
  return diff === 0;
}

function getRequiredTermsVersion(env: Env): number {
  const parsed = Number.parseInt(env.REQUIRED_TERMS_VERSION || "1", 10);
  return Number.isFinite(parsed) && parsed >= 1 ? parsed : 1;
}

function stripTrailingSlashes(value: string): string {
  let end = value.length;
  while (end > 0 && value.charCodeAt(end - 1) === 47 /* '/' */) {
    end--;
  }
  return value.slice(0, end);
}

function getPublicBaseUrl(env: Env, reqUrl: URL): string {
  const configured = stripTrailingSlashes((env.PUBLIC_BASE_URL || "").trim());
  if (configured) return configured;
  return `${reqUrl.protocol}//${reqUrl.host}`;
}

function parseProvider(raw: string | null): Provider | null {
  if (raw === "discord" || raw === "github") return raw;
  return null;
}

function isValidAppState(s: string | null): s is string {
  return typeof s === "string" && /^[A-Za-z0-9_-]{32,128}$/.test(s);
}

function parseLoopbackPort(raw: string | null): number | null {
  if (!raw || !/^\d{4,5}$/.test(raw)) return null;
  const n = Number.parseInt(raw, 10);
  if (n < 1024 || n > 65535) return null;
  return n;
}

interface UserRow {
  id: string;
  provider: Provider;
  provider_user_id: string;
  username: string;
  display_name: string | null;
  avatar_url: string | null;
  accepted_terms_version: number;
  accepted_at: string | null;
  revoked: number;
  revoke_reason: string | null;
}

async function buildStatusPayload(user: UserRow, env: Env) {
  const requiredTermsVersion = getRequiredTermsVersion(env);
  const termsSha256 = await sha256Hex(`v${requiredTermsVersion}:${TERMS_BODY}`);
  const isRevoked = user.revoked !== 0;
  const termsAccepted = user.accepted_terms_version >= requiredTermsVersion;
  const authorized = !isRevoked && termsAccepted;

  return {
    authorized,
    provider: user.provider,
    user_id: user.provider_user_id,
    username: user.username,
    display_name: user.display_name || user.username,
    avatar_url: user.avatar_url,
    terms_accepted: termsAccepted,
    accepted_terms_version: user.accepted_terms_version,
    accepted_at: user.accepted_at,
    required_terms_version: requiredTermsVersion,
    terms_sha256: termsSha256,
    terms_title: `${TERMS_TITLE} (v${requiredTermsVersion})`,
    terms_text: TERMS_BODY,
    revoked: isRevoked,
    revoke_reason: user.revoke_reason,
    features: [
      "audio_export",
      "video_compress",
      "subtitle_tools",
      "course_notes",
      "power_tweaks",
      "beta_updates",
    ],
  };
}

async function authenticateBearer(
  request: Request,
  env: Env
): Promise<{ user: UserRow; tokenHash: string } | Response> {
  const authHeader = request.headers.get("Authorization") || "";
  const match = /^Bearer\s+([A-Za-z0-9_-]{32,256})$/.exec(authHeader.trim());
  if (!match) {
    return jsonResponse({ error: "missing_or_invalid_bearer_token" }, 401);
  }
  const tokenHash = await sha256Hex(match[1]);
  const nowIso = new Date().toISOString();

  const row = await env.DB.prepare(
    `SELECT
       s.token_hash AS s_token_hash,
       s.expires_at AS s_expires_at,
       s.revoked AS s_revoked,
       u.id, u.provider, u.provider_user_id, u.username, u.display_name, u.avatar_url,
       u.accepted_terms_version, u.accepted_at, u.revoked, u.revoke_reason
     FROM sessions s
     INNER JOIN users u ON u.id = s.user_id
     WHERE s.token_hash = ?1`
  )
    .bind(tokenHash)
    .first<UserRow & { s_expires_at: string; s_revoked: number }>();

  if (!row || row.s_revoked !== 0 || row.s_expires_at <= nowIso) {
    return jsonResponse({ error: "session_expired_or_invalid" }, 401);
  }

  await env.DB.prepare(`UPDATE sessions SET last_seen_at = ?1 WHERE token_hash = ?2`)
    .bind(nowIso, tokenHash)
    .run();

  return { user: row, tokenHash };
}

async function cleanupExpiredEphemeralRows(env: Env): Promise<void> {
  const nowIso = new Date().toISOString();
  await env.DB.batch([
    env.DB.prepare(`DELETE FROM oauth_states WHERE expires_at <= ?1`).bind(nowIso),
    env.DB.prepare(`DELETE FROM exchange_codes WHERE expires_at <= ?1 OR used = 1`).bind(nowIso),
  ]);
}

async function exchangeDiscordOAuth(
  code: string,
  redirectUri: string,
  env: Env
): Promise<{
  providerUserId: string;
  username: string;
  displayName: string;
  avatarUrl: string | null;
}> {
  if (!env.DISCORD_CLIENT_ID || !env.DISCORD_CLIENT_SECRET) {
    throw new Error("Discord OAuth is not configured on this server.");
  }

  const tokenResp = await fetch("https://discord.com/api/oauth2/token", {
    method: "POST",
    headers: { "Content-Type": "application/x-www-form-urlencoded" },
    body: new URLSearchParams({
      client_id: env.DISCORD_CLIENT_ID,
      client_secret: env.DISCORD_CLIENT_SECRET,
      grant_type: "authorization_code",
      code,
      redirect_uri: redirectUri,
    }),
  });
  if (!tokenResp.ok) {
    throw new Error(`Discord token exchange failed (${tokenResp.status}).`);
  }
  const tokenJson = (await tokenResp.json()) as { access_token?: string };
  if (!tokenJson.access_token) {
    throw new Error("Discord did not return an access token.");
  }

  const userResp = await fetch("https://discord.com/api/users/@me", {
    headers: {
      Authorization: `Bearer ${tokenJson.access_token}`,
      "User-Agent": "Udeler-Reborn-Experimental-API/1.0",
    },
  });
  if (!userResp.ok) {
    throw new Error(`Discord profile lookup failed (${userResp.status}).`);
  }
  const profile = (await userResp.json()) as {
    id?: string;
    username?: string;
    global_name?: string | null;
    avatar?: string | null;
  };
  if (!profile.id || !profile.username) {
    throw new Error("Discord returned an incomplete user profile.");
  }

  const avatarUrl = profile.avatar
    ? `https://cdn.discordapp.com/avatars/${encodeURIComponent(profile.id)}/${encodeURIComponent(profile.avatar)}.png?size=128`
    : null;

  return {
    providerUserId: profile.id,
    username: profile.username,
    displayName: profile.global_name || profile.username,
    avatarUrl,
  };
}

async function exchangeGitHubOAuth(
  code: string,
  redirectUri: string,
  env: Env
): Promise<{
  providerUserId: string;
  username: string;
  displayName: string;
  avatarUrl: string | null;
}> {
  if (!env.GITHUB_CLIENT_ID || !env.GITHUB_CLIENT_SECRET) {
    throw new Error("GitHub OAuth is not configured on this server.");
  }

  const tokenResp = await fetch("https://github.com/login/oauth/access_token", {
    method: "POST",
    headers: {
      Accept: "application/json",
      "Content-Type": "application/json",
      "User-Agent": "Udeler-Reborn-Experimental-API/1.0",
    },
    body: JSON.stringify({
      client_id: env.GITHUB_CLIENT_ID,
      client_secret: env.GITHUB_CLIENT_SECRET,
      code,
      redirect_uri: redirectUri,
    }),
  });
  if (!tokenResp.ok) {
    throw new Error(`GitHub token exchange failed (${tokenResp.status}).`);
  }
  const tokenJson = (await tokenResp.json()) as { access_token?: string; error?: string };
  if (!tokenJson.access_token) {
    throw new Error(`GitHub did not return an access token (${tokenJson.error || "unknown"}).`);
  }

  const userResp = await fetch("https://api.github.com/user", {
    headers: {
      Accept: "application/vnd.github+json",
      Authorization: `Bearer ${tokenJson.access_token}`,
      "User-Agent": "Udeler-Reborn-Experimental-API/1.0",
    },
  });
  if (!userResp.ok) {
    throw new Error(`GitHub profile lookup failed (${userResp.status}).`);
  }
  const profile = (await userResp.json()) as {
    id?: number | string;
    login?: string;
    name?: string | null;
    avatar_url?: string | null;
  };
  if (!profile.id || !profile.login) {
    throw new Error("GitHub returned an incomplete user profile.");
  }

  return {
    providerUserId: String(profile.id),
    username: profile.login,
    displayName: profile.name || profile.login,
    avatarUrl: profile.avatar_url || null,
  };
}

async function handleAuthStart(url: URL, env: Env): Promise<Response> {
  const provider = parseProvider(url.searchParams.get("provider"));
  const port = parseLoopbackPort(url.searchParams.get("port"));
  const appState = url.searchParams.get("state");

  if (!provider) {
    return htmlResponse("Invalid Provider", "Only Discord and GitHub linking are supported.", 400);
  }
  if (!port || !isValidAppState(appState)) {
    return htmlResponse(
      "Invalid Link Request",
      "Please initiate account linking directly from Udeler Reborn Settings → Experimental.",
      400
    );
  }

  const publicBase = getPublicBaseUrl(env, url);
  const callbackUrl = `${publicBase}/v1/auth/callback/${provider}`;
  const serverState = randomHex(32);
  const expiresAt = new Date(Date.now() + OAUTH_STATE_TTL_MS).toISOString();

  await env.DB.prepare(
    `INSERT INTO oauth_states (state, provider, redirect_port, app_state, expires_at)
     VALUES (?1, ?2, ?3, ?4, ?5)`
  )
    .bind(serverState, provider, port, appState, expiresAt)
    .run();

  if (provider === "discord") {
    if (!env.DISCORD_CLIENT_ID) {
      return htmlResponse(
        "Discord Not Configured",
        "DISCORD_CLIENT_ID is not set on this backend.",
        503
      );
    }
    const authUrl = new URL("https://discord.com/oauth2/authorize");
    authUrl.searchParams.set("client_id", env.DISCORD_CLIENT_ID);
    authUrl.searchParams.set("response_type", "code");
    authUrl.searchParams.set("redirect_uri", callbackUrl);
    authUrl.searchParams.set("scope", "identify");
    authUrl.searchParams.set("state", serverState);
    authUrl.searchParams.set("prompt", "consent");
    return Response.redirect(authUrl.toString(), 302);
  }

  if (!env.GITHUB_CLIENT_ID) {
    return htmlResponse(
      "GitHub Not Configured",
      "GITHUB_CLIENT_ID is not set on this backend.",
      503
    );
  }
  const authUrl = new URL("https://github.com/login/oauth/authorize");
  authUrl.searchParams.set("client_id", env.GITHUB_CLIENT_ID);
  authUrl.searchParams.set("redirect_uri", callbackUrl);
  authUrl.searchParams.set("scope", "read:user");
  authUrl.searchParams.set("state", serverState);
  return Response.redirect(authUrl.toString(), 302);
}

async function handleAuthCallback(provider: Provider, url: URL, env: Env): Promise<Response> {
  const oauthError = url.searchParams.get("error");
  if (oauthError) {
    return htmlResponse(
      "Account Linking Canceled",
      "You declined or canceled authorization. You can close this tab and try again in Udeler Reborn.",
      400
    );
  }

  const code = url.searchParams.get("code");
  const serverState = url.searchParams.get("state");
  if (!code || !serverState) {
    return htmlResponse("Invalid Callback", "Missing OAuth code or state parameter.", 400);
  }

  const stateRow = await env.DB.prepare(
    `SELECT state, provider, redirect_port, app_state, expires_at
     FROM oauth_states
     WHERE state = ?1`
  )
    .bind(serverState)
    .first<{
      state: string;
      provider: Provider;
      redirect_port: number;
      app_state: string;
      expires_at: string;
    }>();

  // Always consume OAuth state immediately (one-time use)
  await env.DB.prepare(`DELETE FROM oauth_states WHERE state = ?1`).bind(serverState).run();

  const nowIso = new Date().toISOString();
  if (!stateRow || stateRow.provider !== provider || stateRow.expires_at <= nowIso) {
    return htmlResponse(
      "Link Session Expired",
      "This sign-in link expired or was already used. Please click Link again inside Udeler Reborn.",
      400
    );
  }

  const publicBase = getPublicBaseUrl(env, url);
  const callbackUrl = `${publicBase}/v1/auth/callback/${provider}`;

  let profile: {
    providerUserId: string;
    username: string;
    displayName: string;
    avatarUrl: string | null;
  };
  try {
    profile =
      provider === "discord"
        ? await exchangeDiscordOAuth(code, callbackUrl, env)
        : await exchangeGitHubOAuth(code, callbackUrl, env);
  } catch (err) {
    const msg = err instanceof Error ? err.message : "OAuth exchange failed.";
    return htmlResponse("Authentication Failed", msg, 502);
  }

  const userId = `${provider}:${profile.providerUserId}`;
  await env.DB.prepare(
    `INSERT INTO users (id, provider, provider_user_id, username, display_name, avatar_url, created_at, updated_at)
     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?7)
     ON CONFLICT(id) DO UPDATE SET
       username = excluded.username,
       display_name = excluded.display_name,
       avatar_url = excluded.avatar_url,
       updated_at = excluded.updated_at`
  )
    .bind(
      userId,
      provider,
      profile.providerUserId,
      profile.username,
      profile.displayName,
      profile.avatarUrl,
      nowIso
    )
    .run();

  // Issue a 60-second single-use exchange code so the real session token never touches browser URLs
  const exchangeCode = randomHex(32);
  const codeHash = await sha256Hex(exchangeCode);
  const codeExpiresAt = new Date(Date.now() + EXCHANGE_CODE_TTL_MS).toISOString();

  await env.DB.prepare(
    `INSERT INTO exchange_codes (code_hash, user_id, app_state, expires_at, used)
     VALUES (?1, ?2, ?3, ?4, 0)`
  )
    .bind(codeHash, userId, stateRow.app_state, codeExpiresAt)
    .run();

  const localCallback = new URL(`http://127.0.0.1:${stateRow.redirect_port}/callback`);
  localCallback.searchParams.set("code", exchangeCode);
  localCallback.searchParams.set("state", stateRow.app_state);
  return Response.redirect(localCallback.toString(), 302);
}

async function handleAuthExchange(request: Request, env: Env): Promise<Response> {
  let body: { code?: string; state?: string };
  try {
    body = (await request.json()) as { code?: string; state?: string };
  } catch {
    return jsonResponse({ error: "invalid_json" }, 400);
  }

  const rawCode = (body.code || "").trim();
  const appState = (body.state || "").trim();
  if (!/^[a-f0-9]{64}$/i.test(rawCode) || !isValidAppState(appState)) {
    return jsonResponse({ error: "invalid_exchange_parameters" }, 400);
  }

  const codeHash = await sha256Hex(rawCode);
  const nowIso = new Date().toISOString();

  const codeRow = await env.DB.prepare(
    `SELECT code_hash, user_id, app_state, expires_at, used
     FROM exchange_codes
     WHERE code_hash = ?1`
  )
    .bind(codeHash)
    .first<{
      code_hash: string;
      user_id: string;
      app_state: string;
      expires_at: string;
      used: number;
    }>();

  if (
    !codeRow ||
    codeRow.used !== 0 ||
    codeRow.expires_at <= nowIso ||
    !timingSafeEqualStr(codeRow.app_state, appState)
  ) {
    return jsonResponse({ error: "exchange_code_invalid_or_expired" }, 400);
  }

  const markRes = await env.DB.prepare(
    `UPDATE exchange_codes SET used = 1 WHERE code_hash = ?1 AND used = 0`
  )
    .bind(codeHash)
    .run();
  if ((markRes.meta?.changes ?? 0) === 0) {
    return jsonResponse({ error: "exchange_code_already_used" }, 400);
  }

  const user = await env.DB.prepare(
    `SELECT id, provider, provider_user_id, username, display_name, avatar_url,
            accepted_terms_version, accepted_at, revoked, revoke_reason
     FROM users WHERE id = ?1`
  )
    .bind(codeRow.user_id)
    .first<UserRow>();
  if (!user) {
    return jsonResponse({ error: "user_not_found" }, 404);
  }

  const sessionToken = randomHex(32);
  const tokenHash = await sha256Hex(sessionToken);
  const expiresAt = new Date(Date.now() + SESSION_TTL_MS).toISOString();

  await env.DB.prepare(
    `INSERT INTO sessions (token_hash, user_id, created_at, last_seen_at, expires_at, revoked)
     VALUES (?1, ?2, ?3, ?3, ?4, 0)`
  )
    .bind(tokenHash, user.id, nowIso, expiresAt)
    .run();

  const status = await buildStatusPayload(user, env);
  return jsonResponse({
    session_token: sessionToken,
    status,
  });
}

async function handleExperimentalStatus(request: Request, env: Env): Promise<Response> {
  const auth = await authenticateBearer(request, env);
  if (auth instanceof Response) return auth;

  const status = await buildStatusPayload(auth.user, env);
  if (status.revoked) {
    return jsonResponse(status, 403);
  }
  return jsonResponse(status, 200);
}

async function handleExperimentalConsent(request: Request, env: Env): Promise<Response> {
  const auth = await authenticateBearer(request, env);
  if (auth instanceof Response) return auth;

  if (auth.user.revoked !== 0) {
    return jsonResponse(
      {
        error: "account_revoked",
        revoke_reason: auth.user.revoke_reason || "Experimental access has been revoked.",
      },
      403
    );
  }

  let body: {
    terms_version?: number;
    terms_sha256?: string;
    accepted?: boolean;
    app_version?: string;
    platform?: string;
  };
  try {
    body = (await request.json()) as typeof body;
  } catch {
    return jsonResponse({ error: "invalid_json" }, 400);
  }

  const requiredTermsVersion = getRequiredTermsVersion(env);
  const expectedSha256 = await sha256Hex(`v${requiredTermsVersion}:${TERMS_BODY}`);

  if (body.accepted !== true) {
    return jsonResponse({ error: "consent_must_be_true" }, 400);
  }
  if (body.terms_version !== requiredTermsVersion) {
    return jsonResponse(
      {
        error: "terms_version_mismatch",
        required_terms_version: requiredTermsVersion,
      },
      409
    );
  }
  if (
    typeof body.terms_sha256 !== "string" ||
    !timingSafeEqualStr(body.terms_sha256.toLowerCase(), expectedSha256)
  ) {
    return jsonResponse({ error: "terms_hash_mismatch" }, 409);
  }

  const nowIso = new Date().toISOString();
  const clientIp = request.headers.get("CF-Connecting-IP") || "unknown";
  const ipHash = await sha256Hex(`${env.IP_HASH_SALT || "udeler-salt"}:${clientIp}`);
  const appVersion = String(body.app_version || "").slice(0, 64);
  const platform = String(body.platform || "").slice(0, 64);
  const userAgent = (request.headers.get("User-Agent") || "").slice(0, 200);

  await env.DB.batch([
    env.DB.prepare(
      `INSERT INTO terms_consents
        (user_id, provider, provider_user_id, username, terms_version, terms_sha256,
         accepted_at, app_version, platform, ip_hash, user_agent)
       VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)`
    ).bind(
      auth.user.id,
      auth.user.provider,
      auth.user.provider_user_id,
      auth.user.username,
      requiredTermsVersion,
      expectedSha256,
      nowIso,
      appVersion,
      platform,
      ipHash,
      userAgent
    ),
    env.DB.prepare(
      `UPDATE users
       SET accepted_terms_version = ?1, accepted_at = ?2, updated_at = ?2
       WHERE id = ?3`
    ).bind(requiredTermsVersion, nowIso, auth.user.id),
  ]);

  const updatedUser: UserRow = {
    ...auth.user,
    accepted_terms_version: requiredTermsVersion,
    accepted_at: nowIso,
  };
  return jsonResponse(await buildStatusPayload(updatedUser, env), 200);
}

async function handleAuthLogout(request: Request, env: Env): Promise<Response> {
  const auth = await authenticateBearer(request, env);
  if (auth instanceof Response) return auth;

  await env.DB.prepare(`UPDATE sessions SET revoked = 1 WHERE token_hash = ?1`)
    .bind(auth.tokenHash)
    .run();

  return jsonResponse({ ok: true }, 200);
}

export default {
  async fetch(request: Request, env: Env, ctx: ExecutionContext): Promise<Response> {
    const url = new URL(request.url);
    const path = stripTrailingSlashes(url.pathname) || "/";

    // Opportunistic cleanup of expired ephemeral rows without adding response latency
    ctx.waitUntil(cleanupExpiredEphemeralRows(env).catch(() => {}));

    if (request.method === "GET" && path === "/v1/health") {
      return jsonResponse({
        ok: true,
        required_terms_version: getRequiredTermsVersion(env),
      });
    }

    if (request.method === "GET" && path === "/v1/auth/start") {
      return handleAuthStart(url, env);
    }

    if (request.method === "GET" && path === "/v1/auth/callback/discord") {
      return handleAuthCallback("discord", url, env);
    }

    if (request.method === "GET" && path === "/v1/auth/callback/github") {
      return handleAuthCallback("github", url, env);
    }

    if (request.method === "POST" && path === "/v1/auth/exchange") {
      return handleAuthExchange(request, env);
    }

    if (request.method === "GET" && path === "/v1/experimental/status") {
      return handleExperimentalStatus(request, env);
    }

    if (request.method === "POST" && path === "/v1/experimental/consent") {
      return handleExperimentalConsent(request, env);
    }

    if (request.method === "POST" && path === "/v1/auth/logout") {
      return handleAuthLogout(request, env);
    }

    return jsonResponse({ error: "not_found" }, 404);
  },
};
