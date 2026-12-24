#!/usr/bin/env node
/// <reference types="node" />

/**
 * Udeler Reborn — Upload English (US) Source to Crowdin (API v2)
 *
 * Automatically strips `_meta` from `locales/EnglishUS.json` before uploading
 * so volunteer translators never see internal metadata keys.
 *
 * Usage:
 *   node scripts/crowdin-upload-source.ts
 *   node scripts/crowdin-upload-source.ts --dry-run
 *   node scripts/crowdin-upload-source.ts --with-translations <dir>  # optional one-time seed upload
 *
 * Credentials (from environment or gitignored `.env.crowdin` in repo root):
 *   CROWDIN_PROJECT_ID=123456
 *   CROWDIN_TOKEN=your_personal_access_token
 */

import * as crypto from "node:crypto";
import * as fs from "node:fs";
import * as path from "node:path";

const REPO_ROOT = path.resolve(import.meta.dirname, "..");
const SOURCE_PATH = path.join(REPO_ROOT, "locales", "EnglishUS.json");
const ENV_FILE = path.join(REPO_ROOT, ".env.crowdin");
const CACHE_FILE = path.join(REPO_ROOT, ".crowdin-upload-cache.json");
const CROWDIN_SOURCE_NAME = "EnglishUS.json";

const STEM_TO_CROWDIN_LANG: Record<string, string> = {
  greek: "el",
  italian: "it",
  spanish: "es-ES",
  spanishmx: "es-MX",
  german: "de",
  french: "fr",
  portuguesebr: "pt-BR",
  portuguese: "pt-PT",
  russian: "ru",
  japanese: "ja",
  korean: "ko",
  chinesesimplified: "zh-CN",
  chinesetraditional: "zh-TW",
  turkish: "tr",
  polish: "pl",
  dutch: "nl",
  arabic: "ar",
  hebrew: "he",
  persian: "fa",
  ukrainian: "uk",
  vietnamese: "vi",
  indonesian: "id",
  hindi: "hi",
  swedish: "sv-SE",
  romanian: "ro",
  czech: "cs",
  hungarian: "hu",
  thai: "th",
  bulgarian: "bg",
  danish: "da",
  finnish: "fi",
  norwegian: "no",
  englishuk: "en-GB",
};

function loadCredentials(): { projectId: string; token: string } {
  const fileEnv: Record<string, string> = {};
  if (fs.existsSync(ENV_FILE)) {
    for (const rawLine of fs.readFileSync(ENV_FILE, "utf-8").split(/\r?\n/)) {
      const line = rawLine.trim();
      if (!line || line.startsWith("#") || !line.includes("=")) continue;
      const eq = line.indexOf("=");
      const key = line.slice(0, eq).trim();
      const val = line
        .slice(eq + 1)
        .trim()
        .replace(/^["']|["']$/g, "");
      fileEnv[key] = val;
    }
  }

  const projectId = process.env.CROWDIN_PROJECT_ID || fileEnv.CROWDIN_PROJECT_ID || "";
  const token =
    process.env.CROWDIN_TOKEN ||
    process.env.CROWDIN_PERSONAL_TOKEN ||
    fileEnv.CROWDIN_TOKEN ||
    fileEnv.CROWDIN_PERSONAL_TOKEN ||
    "";

  if (!projectId || !token) {
    console.error(
      "\x1b[31m✖ Missing Crowdin credentials.\x1b[0m\n" +
        "Set CROWDIN_PROJECT_ID and CROWDIN_TOKEN in your environment or in a `.env.crowdin` file:\n" +
        "  CROWDIN_PROJECT_ID=123456\n" +
        "  CROWDIN_TOKEN=your_crowdin_personal_access_token"
    );
    process.exit(1);
  }

  return { projectId, token };
}

function stripMeta(doc: Record<string, unknown>): Record<string, unknown> {
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(doc)) {
    if (k === "_meta") continue;
    out[k] = v;
  }
  return out;
}

function countLeafStrings(obj: Record<string, unknown>): number {
  let count = 0;
  for (const v of Object.values(obj)) {
    if (typeof v === "string") count++;
    else if (v && typeof v === "object" && !Array.isArray(v)) {
      count += countLeafStrings(v as Record<string, unknown>);
    }
  }
  return count;
}

function sha256(content: string): string {
  return crypto.createHash("sha256").update(content, "utf-8").digest("hex");
}

function flattenLeaves(obj: Record<string, unknown>, prefix = ""): Record<string, string> {
  const out: Record<string, string> = {};
  for (const [k, v] of Object.entries(obj)) {
    if (k === "_meta") continue;
    const key = prefix ? `${prefix}.${k}` : k;
    if (typeof v === "string") {
      out[key] = v;
    } else if (v && typeof v === "object" && !Array.isArray(v)) {
      Object.assign(out, flattenLeaves(v as Record<string, unknown>, key));
    }
  }
  return out;
}

function unflattenLeaves(flat: Record<string, string>): Record<string, unknown> {
  const root: Record<string, unknown> = {};
  for (const [dotKey, value] of Object.entries(flat)) {
    const parts = dotKey.split(".");
    let cur = root;
    for (let i = 0; i < parts.length - 1; i++) {
      const part = parts[i];
      if (!cur[part] || typeof cur[part] !== "object") {
        cur[part] = {};
      }
      cur = cur[part] as Record<string, unknown>;
    }
    cur[parts[parts.length - 1]] = value;
  }
  return root;
}

interface UploadCache {
  sourceSha256?: string;
  sourceFileId?: number;
  translations?: Record<string, { approved?: boolean; strings: Record<string, string> }>;
}

function loadCache(): UploadCache {
  if (!fs.existsSync(CACHE_FILE)) return {};
  try {
    return JSON.parse(fs.readFileSync(CACHE_FILE, "utf-8")) as UploadCache;
  } catch {
    return {};
  }
}

function saveCache(cache: UploadCache): void {
  fs.writeFileSync(CACHE_FILE, JSON.stringify(cache, null, 2) + "\n", "utf-8");
}

async function crowdinJson<T>(
  method: string,
  url: string,
  token: string,
  body?: unknown
): Promise<T> {
  const res = await fetch(url, {
    method,
    headers: {
      Authorization: `Bearer ${token}`,
      "Content-Type": "application/json",
      "User-Agent": "Udeler-Reborn-Crowdin/1.0",
    },
    body: body !== undefined ? JSON.stringify(body) : undefined,
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(`Crowdin API ${method} ${url} failed (${res.status}): ${text}`);
  }
  return (await res.json()) as T;
}

async function uploadToStorage(token: string, fileName: string, content: string): Promise<number> {
  const res = await fetch("https://api.crowdin.com/api/v2/storages", {
    method: "POST",
    headers: {
      Authorization: `Bearer ${token}`,
      "Crowdin-API-FileName": encodeURIComponent(fileName),
      "Content-Type": "application/octet-stream",
      "User-Agent": "Udeler-Reborn-Crowdin/1.0",
    },
    body: Buffer.from(content, "utf-8"),
  });
  if (!res.ok) {
    const text = await res.text();
    throw new Error(`Crowdin storage upload for ${fileName} failed (${res.status}): ${text}`);
  }
  const parsed = (await res.json()) as { data: { id: number } };
  return parsed.data.id;
}

function parseArgs(): {
  dryRun: boolean;
  translationsDir: string | null;
  autoApprove: boolean;
  onlyLang: string | null;
  force: boolean;
} {
  const args = process.argv.slice(2);
  let dryRun = false;
  let translationsDir: string | null = null;
  let autoApprove = false;
  let onlyLang: string | null = null;
  let force = false;

  for (let i = 0; i < args.length; i++) {
    if (args[i] === "--dry-run") {
      dryRun = true;
    } else if (args[i] === "--with-translations" && args[i + 1]) {
      translationsDir = path.resolve(REPO_ROOT, args[++i]);
    } else if (args[i] === "--lang" && args[i + 1]) {
      onlyLang = args[++i].trim().toLowerCase();
    } else if (args[i] === "--auto-approve") {
      autoApprove = true;
    } else if (args[i] === "--force") {
      force = true;
    } else if (args[i] === "--help" || args[i] === "-h") {
      console.log(
        "Usage: node scripts/crowdin-upload-source.ts [--dry-run] [--with-translations <dir>] [--lang <stem|code>] [--auto-approve] [--force]\n\n" +
          "  --dry-run                   Validate & strip _meta locally without calling Crowdin\n" +
          "  --with-translations <dir>   Also upload new/changed translated strings from <dir> in parallel\n" +
          "  --lang <stem|code>          Limit --with-translations to a single language (e.g. Greek or el)\n" +
          "  --auto-approve              Mark uploaded translations as approved on Crowdin\n" +
          "  --force                     Ignore local incremental cache and upload all strings"
      );
      process.exit(0);
    }
  }
  return { dryRun, translationsDir, autoApprove, onlyLang, force };
}

function matchesOnlyLang(file: string, onlyLang: string | null): boolean {
  if (!onlyLang) return true;
  const stem = path.basename(file, ".json").toLowerCase();
  const langId = (STEM_TO_CROWDIN_LANG[stem] || stem).toLowerCase();
  return stem === onlyLang || langId === onlyLang;
}

async function main(): Promise<void> {
  const { dryRun, translationsDir, autoApprove, onlyLang, force } = parseArgs();

  if (!fs.existsSync(SOURCE_PATH)) {
    throw new Error(`Source locale not found: ${SOURCE_PATH}`);
  }

  const rawSource = JSON.parse(fs.readFileSync(SOURCE_PATH, "utf-8")) as Record<string, unknown>;
  const cleanSource = stripMeta(rawSource);
  const keyCount = countLeafStrings(cleanSource);
  const payload = JSON.stringify(cleanSource, null, 2) + "\n";
  const sourceHash = sha256(payload);
  const cache = loadCache();
  cache.translations = cache.translations || {};

  if (dryRun) {
    const srcStatus =
      !force && cache.sourceSha256 === sourceHash ? "unchanged (cached)" : "would upload";
    console.log(
      `\x1b[32m✔ Dry run OK: ${CROWDIN_SOURCE_NAME} ready (${keyCount} strings, _meta stripped, ${srcStatus}).\x1b[0m`
    );
    if (translationsDir && fs.existsSync(translationsDir)) {
      const files = fs
        .readdirSync(translationsDir)
        .filter(
          (f) => f.endsWith(".json") && f !== CROWDIN_SOURCE_NAME && matchesOnlyLang(f, onlyLang)
        )
        .sort();
      for (const file of files) {
        const stem = path.basename(file, ".json");
        const langId = STEM_TO_CROWDIN_LANG[stem.toLowerCase()] || stem;
        const flat = flattenLeaves(
          JSON.parse(fs.readFileSync(path.join(translationsDir, file), "utf-8")) as Record<
            string,
            unknown
          >
        );
        const prev = cache.translations[langId];
        const needFull = force || !prev || (autoApprove && !prev.approved);
        const deltaCount = needFull
          ? Object.keys(flat).length
          : Object.entries(flat).filter(([k, v]) => prev.strings[k] !== v).length;
        console.log(
          `  • ${file} -> Crowdin '${langId}' (${deltaCount}/${Object.keys(flat).length} string(s) to upload)`
        );
      }
    }
    return;
  }

  const { projectId, token } = loadCredentials();
  const filesUrl = `https://api.crowdin.com/api/v2/projects/${projectId}/files`;

  let sourceFileId: number;
  if (!force && cache.sourceSha256 === sourceHash && typeof cache.sourceFileId === "number") {
    sourceFileId = cache.sourceFileId;
    console.log(
      `\x1b[90m↷ Skipped ${CROWDIN_SOURCE_NAME} (unchanged since last upload, fileId=${sourceFileId}). Use --force to re-upload.\x1b[0m`
    );
  } else {
    console.log(
      `\x1b[36mℹ Uploading ${CROWDIN_SOURCE_NAME} (${keyCount} strings, _meta stripped)...\x1b[0m`
    );
    const [storageId, listRes] = await Promise.all([
      uploadToStorage(token, CROWDIN_SOURCE_NAME, payload),
      crowdinJson<{ data: Array<{ data: { id: number; name: string } }> }>(
        "GET",
        `${filesUrl}?limit=100`,
        token
      ),
    ]);
    const existing = listRes.data.find((f) => f.data.name === CROWDIN_SOURCE_NAME);

    if (existing) {
      sourceFileId = existing.data.id;
      await crowdinJson("PUT", `${filesUrl}/${sourceFileId}`, token, {
        storageId,
        updateOption: "keep_translations_and_approvals",
      });
      console.log(
        `\x1b[32m✔ Updated existing Crowdin source file ${CROWDIN_SOURCE_NAME} (fileId=${sourceFileId}).\x1b[0m`
      );
    } else {
      const created = await crowdinJson<{ data: { id: number } }>("POST", filesUrl, token, {
        storageId,
        name: CROWDIN_SOURCE_NAME,
        type: "json",
      });
      sourceFileId = created.data.id;
      console.log(
        `\x1b[32m✔ Created Crowdin source file ${CROWDIN_SOURCE_NAME} (fileId=${sourceFileId}).\x1b[0m`
      );
    }

    cache.sourceSha256 = sourceHash;
    cache.sourceFileId = sourceFileId;
    saveCache(cache);
  }

  if (translationsDir) {
    if (!fs.existsSync(translationsDir)) {
      throw new Error(`Translations directory not found: ${translationsDir}`);
    }
    const files = fs
      .readdirSync(translationsDir)
      .filter(
        (f) => f.endsWith(".json") && f !== CROWDIN_SOURCE_NAME && matchesOnlyLang(f, onlyLang)
      )
      .sort();

    // Upload all changed languages in parallel (sending only new/changed strings unless --force or --auto-approve upgrade)
    await Promise.all(
      files.map(async (file) => {
        const stem = path.basename(file, ".json");
        const langId = STEM_TO_CROWDIN_LANG[stem.toLowerCase()] || stem;
        const raw = JSON.parse(
          fs.readFileSync(path.join(translationsDir, file), "utf-8")
        ) as Record<string, unknown>;
        const flat = flattenLeaves(raw);
        const totalCount = Object.keys(flat).length;
        if (totalCount === 0) return;

        const prev = cache.translations?.[langId];
        const needFull = force || !prev || (autoApprove && !prev.approved);
        const deltaFlat: Record<string, string> = {};
        if (needFull) {
          Object.assign(deltaFlat, flat);
        } else {
          for (const [k, v] of Object.entries(flat)) {
            if (prev.strings[k] !== v) {
              deltaFlat[k] = v;
            }
          }
        }

        const deltaCount = Object.keys(deltaFlat).length;
        if (deltaCount === 0) {
          console.log(
            `\x1b[90m↷ Skipped ${file} -> Crowdin '${langId}' (all ${totalCount} strings unchanged).\x1b[0m`
          );
          return;
        }

        const uploadDoc = unflattenLeaves(deltaFlat);
        const trStorageId = await uploadToStorage(
          token,
          file,
          JSON.stringify(uploadDoc, null, 2) + "\n"
        );
        await crowdinJson(
          "POST",
          `https://api.crowdin.com/api/v2/projects/${projectId}/translations/${encodeURIComponent(langId)}`,
          token,
          {
            storageId: trStorageId,
            fileId: sourceFileId,
            // Include identical brand/technical strings ("PRO", "Discord Rich Presence", "VTT → SRT", etc.)
            // so Crowdin reaches 100% instead of stopping at 99%.
            importEqSuggestions: true,
            autoApproveImported: autoApprove,
          }
        );

        cache.translations![langId] = {
          approved: autoApprove || Boolean(prev?.approved),
          strings: flat,
        };
        const modeLabel = deltaCount === totalCount ? "full" : "delta";
        const approveLabel = autoApprove ? ", auto-approved" : "";
        console.log(
          `\x1b[32m✔ Uploaded ${file} (${deltaCount}/${totalCount} strings, ${modeLabel}${approveLabel}) -> Crowdin '${langId}'\x1b[0m`
        );
      })
    );

    saveCache(cache);
  }
}

main().catch((err) => {
  console.error(
    "\x1b[31m✖ Crowdin upload failed:\x1b[0m",
    err instanceof Error ? err.message : err
  );
  process.exit(1);
});
