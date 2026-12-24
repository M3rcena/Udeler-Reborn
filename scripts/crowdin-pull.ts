#!/usr/bin/env node
/// <reference types="node" />

/**
 * Udeler Reborn — Pull Approved Translations from Crowdin (API v2)
 *
 * Exports every language that has approved translations (including partial
 * translations — missing keys automatically fall back to EnglishUS in-app),
 * strips empty keys, and automatically injects `_meta`.
 *
 * Usage:
 *   node scripts/crowdin-pull.ts
 *   node scripts/crowdin-pull.ts --out crowdin-pulled   # export to custom folder
 *   node scripts/crowdin-pull.ts --include-unapproved   # include translated-but-unapproved strings
 *   node scripts/crowdin-pull.ts --no-meta              # omit _meta block
 *
 * Credentials (from environment or gitignored `.env.crowdin` in repo root):
 *   CROWDIN_PROJECT_ID=123456
 *   CROWDIN_TOKEN=your_personal_access_token
 */

import * as fs from "node:fs";
import * as path from "node:path";

const REPO_ROOT = path.resolve(import.meta.dirname, "..");
const DEFAULT_OUT_DIR = path.join(REPO_ROOT, "locales");
const ENV_FILE = path.join(REPO_ROOT, ".env.crowdin");
const CROWDIN_SOURCE_NAME = "EnglishUS.json";

interface LocaleMetaInfo {
  stem: string;
  name: string;
  countryCode: string;
  dir: "ltr" | "rtl";
}

const LOCALE_REGISTRY: Record<string, LocaleMetaInfo> = {
  en: { stem: "EnglishUS", name: "English (US)", countryCode: "us", dir: "ltr" },
  "en-us": { stem: "EnglishUS", name: "English (US)", countryCode: "us", dir: "ltr" },
  englishus: { stem: "EnglishUS", name: "English (US)", countryCode: "us", dir: "ltr" },
  "en-gb": { stem: "EnglishUK", name: "English (UK)", countryCode: "gb", dir: "ltr" },
  el: { stem: "Greek", name: "Ελληνικά (GR)", countryCode: "gr", dir: "ltr" },
  "el-gr": { stem: "Greek", name: "Ελληνικά (GR)", countryCode: "gr", dir: "ltr" },
  greek: { stem: "Greek", name: "Ελληνικά (GR)", countryCode: "gr", dir: "ltr" },
  it: { stem: "Italian", name: "Italiano (IT)", countryCode: "it", dir: "ltr" },
  "it-it": { stem: "Italian", name: "Italiano (IT)", countryCode: "it", dir: "ltr" },
  italian: { stem: "Italian", name: "Italiano (IT)", countryCode: "it", dir: "ltr" },
  es: { stem: "Spanish", name: "Español (ES)", countryCode: "es", dir: "ltr" },
  "es-es": { stem: "Spanish", name: "Español (ES)", countryCode: "es", dir: "ltr" },
  "es-mx": { stem: "SpanishMX", name: "Español (MX)", countryCode: "mx", dir: "ltr" },
  de: { stem: "German", name: "Deutsch (DE)", countryCode: "de", dir: "ltr" },
  "de-de": { stem: "German", name: "Deutsch (DE)", countryCode: "de", dir: "ltr" },
  fr: { stem: "French", name: "Français (FR)", countryCode: "fr", dir: "ltr" },
  "fr-fr": { stem: "French", name: "Français (FR)", countryCode: "fr", dir: "ltr" },
  "pt-br": { stem: "PortugueseBR", name: "Português (BR)", countryCode: "br", dir: "ltr" },
  pt: { stem: "Portuguese", name: "Português (PT)", countryCode: "pt", dir: "ltr" },
  "pt-pt": { stem: "Portuguese", name: "Português (PT)", countryCode: "pt", dir: "ltr" },
  ru: { stem: "Russian", name: "Русский (RU)", countryCode: "ru", dir: "ltr" },
  "ru-ru": { stem: "Russian", name: "Русский (RU)", countryCode: "ru", dir: "ltr" },
  ja: { stem: "Japanese", name: "日本語 (JP)", countryCode: "jp", dir: "ltr" },
  "ja-jp": { stem: "Japanese", name: "日本語 (JP)", countryCode: "jp", dir: "ltr" },
  ko: { stem: "Korean", name: "한국어 (KR)", countryCode: "kr", dir: "ltr" },
  "ko-kr": { stem: "Korean", name: "한국어 (KR)", countryCode: "kr", dir: "ltr" },
  "zh-cn": { stem: "ChineseSimplified", name: "简体中文 (CN)", countryCode: "cn", dir: "ltr" },
  "zh-tw": { stem: "ChineseTraditional", name: "繁體中文 (TW)", countryCode: "tw", dir: "ltr" },
  tr: { stem: "Turkish", name: "Türkçe (TR)", countryCode: "tr", dir: "ltr" },
  "tr-tr": { stem: "Turkish", name: "Türkçe (TR)", countryCode: "tr", dir: "ltr" },
  pl: { stem: "Polish", name: "Polski (PL)", countryCode: "pl", dir: "ltr" },
  "pl-pl": { stem: "Polish", name: "Polski (PL)", countryCode: "pl", dir: "ltr" },
  nl: { stem: "Dutch", name: "Nederlands (NL)", countryCode: "nl", dir: "ltr" },
  "nl-nl": { stem: "Dutch", name: "Nederlands (NL)", countryCode: "nl", dir: "ltr" },
  ar: { stem: "Arabic", name: "العربية (AR)", countryCode: "sa", dir: "rtl" },
  "ar-sa": { stem: "Arabic", name: "العربية (AR)", countryCode: "sa", dir: "rtl" },
  he: { stem: "Hebrew", name: "עברית (IL)", countryCode: "il", dir: "rtl" },
  "he-il": { stem: "Hebrew", name: "עברית (IL)", countryCode: "il", dir: "rtl" },
  fa: { stem: "Persian", name: "فارسی (IR)", countryCode: "ir", dir: "rtl" },
  "fa-ir": { stem: "Persian", name: "فارسی (IR)", countryCode: "ir", dir: "rtl" },
  uk: { stem: "Ukrainian", name: "Українська (UA)", countryCode: "ua", dir: "ltr" },
  "uk-ua": { stem: "Ukrainian", name: "Українська (UA)", countryCode: "ua", dir: "ltr" },
  vi: { stem: "Vietnamese", name: "Tiếng Việt (VN)", countryCode: "vn", dir: "ltr" },
  "vi-vn": { stem: "Vietnamese", name: "Tiếng Việt (VN)", countryCode: "vn", dir: "ltr" },
  id: { stem: "Indonesian", name: "Bahasa Indonesia (ID)", countryCode: "id", dir: "ltr" },
  "id-id": { stem: "Indonesian", name: "Bahasa Indonesia (ID)", countryCode: "id", dir: "ltr" },
  hi: { stem: "Hindi", name: "हिन्दी (IN)", countryCode: "in", dir: "ltr" },
  "hi-in": { stem: "Hindi", name: "हिन्दी (IN)", countryCode: "in", dir: "ltr" },
  sv: { stem: "Swedish", name: "Svenska (SE)", countryCode: "se", dir: "ltr" },
  "sv-se": { stem: "Swedish", name: "Svenska (SE)", countryCode: "se", dir: "ltr" },
  ro: { stem: "Romanian", name: "Română (RO)", countryCode: "ro", dir: "ltr" },
  "ro-ro": { stem: "Romanian", name: "Română (RO)", countryCode: "ro", dir: "ltr" },
  cs: { stem: "Czech", name: "Čeština (CZ)", countryCode: "cz", dir: "ltr" },
  "cs-cz": { stem: "Czech", name: "Čeština (CZ)", countryCode: "cz", dir: "ltr" },
  hu: { stem: "Hungarian", name: "Magyar (HU)", countryCode: "hu", dir: "ltr" },
  "hu-hu": { stem: "Hungarian", name: "Magyar (HU)", countryCode: "hu", dir: "ltr" },
  th: { stem: "Thai", name: "ไทย (TH)", countryCode: "th", dir: "ltr" },
  "th-th": { stem: "Thai", name: "ไทย (TH)", countryCode: "th", dir: "ltr" },
  bg: { stem: "Bulgarian", name: "Български (BG)", countryCode: "bg", dir: "ltr" },
  da: { stem: "Danish", name: "Dansk (DK)", countryCode: "dk", dir: "ltr" },
  fi: { stem: "Finnish", name: "Suomi (FI)", countryCode: "fi", dir: "ltr" },
  no: { stem: "Norwegian", name: "Norsk (NO)", countryCode: "no", dir: "ltr" },
  "nb-no": { stem: "Norwegian", name: "Norsk (NO)", countryCode: "no", dir: "ltr" },
};

interface CrowdinLanguageInfo {
  id: string;
  name: string;
  twoLettersCode?: string;
  locale?: string;
  textDirection?: string;
}

interface ProgressItem {
  data: {
    languageId: string;
    language?: CrowdinLanguageInfo;
    translationProgress: number;
    approvalProgress: number;
    phrases: {
      total: number;
      translated: number;
      approved: number;
    };
  };
}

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

function pruneEmpty(obj: unknown): Record<string, unknown> {
  if (!obj || typeof obj !== "object" || Array.isArray(obj)) return {};
  const out: Record<string, unknown> = {};
  for (const [k, v] of Object.entries(obj as Record<string, unknown>)) {
    if (k === "_meta") continue;
    if (typeof v === "string") {
      const trimmed = v.trim();
      if (trimmed.length > 0) {
        out[k] = trimmed;
      }
    } else if (v && typeof v === "object" && !Array.isArray(v)) {
      const sub = pruneEmpty(v);
      if (Object.keys(sub).length > 0) {
        out[k] = sub;
      }
    }
  }
  return out;
}

function countLeafStrings(obj: Record<string, unknown>): number {
  let count = 0;
  for (const [k, v] of Object.entries(obj)) {
    if (k === "_meta") continue;
    if (typeof v === "string") count++;
    else if (v && typeof v === "object" && !Array.isArray(v)) {
      count += countLeafStrings(v as Record<string, unknown>);
    }
  }
  return count;
}

function resolveLocaleMeta(rawCode: string, crowdinLang?: CrowdinLanguageInfo): LocaleMetaInfo {
  const candidates = [
    rawCode,
    crowdinLang?.locale ?? "",
    crowdinLang?.id ?? "",
    crowdinLang?.twoLettersCode ?? "",
  ];
  for (const cand of candidates) {
    const norm = cand.trim().toLowerCase().replace(/_/g, "-");
    if (norm && LOCALE_REGISTRY[norm]) {
      return LOCALE_REGISTRY[norm];
    }
  }

  const cleanStem = (crowdinLang?.name || rawCode).replace(/[^A-Za-z0-9_-]/g, "") || rawCode;
  const cc = (
    crowdinLang?.locale?.split("-")[1] ||
    crowdinLang?.twoLettersCode ||
    rawCode.slice(0, 2)
  ).toLowerCase();
  const dir: "ltr" | "rtl" = crowdinLang?.textDirection === "rtl" ? "rtl" : "ltr";
  return {
    stem: cleanStem,
    name: crowdinLang?.name ? `${crowdinLang.name} (${cc.toUpperCase()})` : rawCode,
    countryCode: cc,
    dir,
  };
}

function parseArgs(): { outDir: string; approvedOnly: boolean; noMeta: boolean } {
  const args = process.argv.slice(2);
  let outDir = DEFAULT_OUT_DIR;
  let approvedOnly = true;
  let noMeta = false;

  for (let i = 0; i < args.length; i++) {
    if (args[i] === "--out" && args[i + 1]) {
      outDir = path.resolve(REPO_ROOT, args[++i]);
    } else if (args[i] === "--include-unapproved") {
      approvedOnly = false;
    } else if (args[i] === "--no-meta") {
      noMeta = true;
    } else if (args[i] === "--help" || args[i] === "-h") {
      console.log(
        "Usage: node scripts/crowdin-pull.ts [--out <dir>] [--include-unapproved] [--no-meta]\n\n" +
          "  --out <dir>           Output folder (default: locales/)\n" +
          "  --include-unapproved  Include translated strings even if not yet approved\n" +
          "  --no-meta             Omit _meta block from written JSON files"
      );
      process.exit(0);
    }
  }
  return { outDir, approvedOnly, noMeta };
}

async function main(): Promise<void> {
  const { outDir, approvedOnly, noMeta } = parseArgs();
  const { projectId, token } = loadCredentials();
  const base = `https://api.crowdin.com/api/v2/projects/${projectId}`;

  console.log(
    `\x1b[36mℹ Checking Crowdin project ${projectId} (${approvedOnly ? "approved translations only" : "all translated strings"})...\x1b[0m`
  );

  const [progressRes, filesRes] = await Promise.all([
    crowdinJson<{ data: ProgressItem[] }>("GET", `${base}/languages/progress?limit=500`, token),
    crowdinJson<{ data: Array<{ data: { id: number; name: string } }> }>(
      "GET",
      `${base}/files?limit=100`,
      token
    ),
  ]);

  const sourceFile =
    filesRes.data.find((f) => f.data.name === CROWDIN_SOURCE_NAME) || filesRes.data[0];
  if (!sourceFile) {
    throw new Error(`No source files found in Crowdin project ${projectId}.`);
  }
  const sourceFileId = sourceFile.data.id;

  const eligible = progressRes.data
    .map((item) => item.data)
    .filter((d) => (approvedOnly ? d.phrases.approved : d.phrases.translated) > 0);

  if (eligible.length === 0) {
    console.log(
      `\x1b[33m⚠ No languages currently have ${approvedOnly ? "approved" : "any"} translations on Crowdin.\x1b[0m`
    );
    return;
  }

  console.log(
    `\x1b[36mℹ Exporting ${eligible.length} language(s) from ${sourceFile.data.name}: ${eligible.map((e) => e.languageId).join(", ")}\x1b[0m`
  );

  fs.mkdirSync(outDir, { recursive: true });

  // Export each eligible language individually via the per-file endpoint with
  // `skipUntranslatedFiles: false` so partial languages always export even when
  // the Crowdin project has "Skip untranslated files" enabled in project settings.
  const results = await Promise.all(
    eligible.map(async (lang) => {
      const res = await fetch(`${base}/translations/builds/files/${sourceFileId}`, {
        method: "POST",
        headers: {
          Authorization: `Bearer ${token}`,
          "Content-Type": "application/json",
          "User-Agent": "Udeler-Reborn-Crowdin/1.0",
        },
        body: JSON.stringify({
          targetLanguageId: lang.languageId,
          skipUntranslatedStrings: true,
          skipUntranslatedFiles: false,
          exportApprovedOnly: approvedOnly,
        }),
      });

      const meta = resolveLocaleMeta(lang.languageId, lang.language);

      if (res.status === 204) {
        return { lang, meta, cleaned: {}, leafCount: 0 };
      }
      if (!res.ok) {
        const text = await res.text();
        throw new Error(`Crowdin export failed for ${lang.languageId} (${res.status}): ${text}`);
      }

      const buildRes = (await res.json()) as { data: { url: string } };
      const dlResp = await fetch(buildRes.data.url);
      if (!dlResp.ok) {
        throw new Error(`Failed downloading ${lang.languageId} (${dlResp.status})`);
      }

      const parsed = (await dlResp.json()) as unknown;
      const cleaned = pruneEmpty(parsed);
      const leafCount = countLeafStrings(cleaned);

      return { lang, meta, cleaned, leafCount };
    })
  );

  results.sort((a, b) => a.meta.stem.localeCompare(b.meta.stem));

  let written = 0;
  console.log("");
  console.log(`${"Language".padEnd(24)} ${"File".padEnd(24)} ${"Strings".padEnd(12)} Status`);
  console.log("-".repeat(74));

  for (const { lang, meta, cleaned, leafCount } of results) {
    if (meta.stem === "EnglishUS") continue;

    const total = lang.phrases.total || 240;
    const countLabel = `${leafCount}/${total}`;

    if (leafCount === 0) {
      console.log(
        `${meta.name.padEnd(24)} ${(meta.stem + ".json").padEnd(24)} ${countLabel.padEnd(12)} SKIPPED (empty)`
      );
      continue;
    }

    const finalDoc: Record<string, unknown> = noMeta
      ? cleaned
      : {
          _meta: {
            name: meta.name,
            countryCode: meta.countryCode,
            dir: meta.dir,
          },
          ...cleaned,
        };

    const targetPath = path.join(outDir, `${meta.stem}.json`);
    fs.writeFileSync(targetPath, JSON.stringify(finalDoc, null, 2) + "\n", "utf-8");
    console.log(
      `${meta.name.padEnd(24)} ${(meta.stem + ".json").padEnd(24)} ${countLabel.padEnd(12)} EXPORTED`
    );
    written++;
  }

  console.log(
    `\n\x1b[32m✔ Exported ${written} language file(s) with _meta ${noMeta ? "omitted" : "automatically injected"} -> ${path.relative(REPO_ROOT, outDir)}\x1b[0m`
  );
}

main().catch((err) => {
  console.error("\x1b[31m✖ Crowdin pull failed:\x1b[0m", err instanceof Error ? err.message : err);
  process.exit(1);
});
