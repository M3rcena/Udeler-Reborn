use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocaleMeta {
    pub code: String,
    pub name: String,
    pub country_code: String,
    pub dir: String,
}

pub struct I18nManager {
    pub locales: Vec<LocaleMeta>,
    dictionaries: HashMap<String, Value>,
}

include!(concat!(env!("OUT_DIR"), "/embedded_locales.rs"));

fn default_locale_meta(code: &str) -> Option<(&'static str, &'static str, &'static str)> {
    let norm = code.to_lowercase().replace('_', "-");
    match norm.as_str() {
        "englishus" | "en" | "en-us" => Some(("English (US)", "us", "ltr")),
        "en-gb" | "englishuk" => Some(("English (UK)", "gb", "ltr")),
        "greek" | "el" | "el-gr" => Some(("Ελληνικά (GR)", "gr", "ltr")),
        "italian" | "it" | "it-it" => Some(("Italiano (IT)", "it", "ltr")),
        "spanish" | "es" | "es-es" => Some(("Español (ES)", "es", "ltr")),
        "es-mx" | "spanishmx" => Some(("Español (MX)", "mx", "ltr")),
        "german" | "de" | "de-de" => Some(("Deutsch (DE)", "de", "ltr")),
        "french" | "fr" | "fr-fr" => Some(("Français (FR)", "fr", "ltr")),
        "portuguesebr" | "pt-br" => Some(("Português (BR)", "br", "ltr")),
        "portuguese" | "pt" | "pt-pt" => Some(("Português (PT)", "pt", "ltr")),
        "russian" | "ru" | "ru-ru" => Some(("Русский (RU)", "ru", "ltr")),
        "japanese" | "ja" | "ja-jp" => Some(("日本語 (JP)", "jp", "ltr")),
        "korean" | "ko" | "ko-kr" => Some(("한국어 (KR)", "kr", "ltr")),
        "chinesesimplified" | "zh-cn" | "zh-hans" => Some(("简体中文 (CN)", "cn", "ltr")),
        "chinesetraditional" | "zh-tw" | "zh-hant" => Some(("繁體中文 (TW)", "tw", "ltr")),
        "turkish" | "tr" | "tr-tr" => Some(("Türkçe (TR)", "tr", "ltr")),
        "polish" | "pl" | "pl-pl" => Some(("Polski (PL)", "pl", "ltr")),
        "dutch" | "nl" | "nl-nl" => Some(("Nederlands (NL)", "nl", "ltr")),
        "arabic" | "ar" | "ar-sa" => Some(("العربية (AR)", "sa", "rtl")),
        "hebrew" | "he" | "he-il" => Some(("עברית (IL)", "il", "rtl")),
        "persian" | "fa" | "fa-ir" => Some(("فارسی (IR)", "ir", "rtl")),
        "ukrainian" | "uk" | "uk-ua" => Some(("Українська (UA)", "ua", "ltr")),
        "vietnamese" | "vi" | "vi-vn" => Some(("Tiếng Việt (VN)", "vn", "ltr")),
        "indonesian" | "id" | "id-id" => Some(("Bahasa Indonesia (ID)", "id", "ltr")),
        "hindi" | "hi" | "hi-in" => Some(("हिन्दी (IN)", "in", "ltr")),
        "swedish" | "sv" | "sv-se" => Some(("Svenska (SE)", "se", "ltr")),
        "romanian" | "ro" | "ro-ro" => Some(("Română (RO)", "ro", "ltr")),
        "czech" | "cs" | "cs-cz" => Some(("Čeština (CZ)", "cz", "ltr")),
        "hungarian" | "hu" | "hu-hu" => Some(("Magyar (HU)", "hu", "ltr")),
        "thai" | "th" | "th-th" => Some(("ไทย (TH)", "th", "ltr")),
        "bulgarian" | "bg" | "bg-bg" => Some(("Български (BG)", "bg", "ltr")),
        "danish" | "da" | "da-dk" => Some(("Dansk (DK)", "dk", "ltr")),
        "finnish" | "fi" | "fi-fi" => Some(("Suomi (FI)", "fi", "ltr")),
        "norwegian" | "no" | "nb-no" => Some(("Norsk (NO)", "no", "ltr")),
        _ => None,
    }
}

impl I18nManager {
    fn register_locale_json(
        code: String,
        parsed_json: Value,
        locales: &mut Vec<LocaleMeta>,
        dictionaries: &mut HashMap<String, Value>,
    ) {
        let meta_obj = parsed_json.get("_meta");
        let defaults = default_locale_meta(&code);
        let default_name = defaults.map(|d| d.0).unwrap_or(&code);
        let default_cc = defaults.map(|d| d.1).unwrap_or("us");
        let default_dir = defaults.map(|d| d.2).unwrap_or("ltr");

        let raw_name = meta_obj
            .and_then(|m| m.get("name"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty());
        // Guard against Crowdin exports copying EnglishUS's _meta into another language
        let name = match raw_name {
            Some(n) if code != "EnglishUS" && n == "English (US)" => default_name.to_string(),
            Some(n) => n.to_string(),
            None => default_name.to_string(),
        };

        let raw_cc = meta_obj
            .and_then(|m| m.get("countryCode"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty());
        let country_code = match raw_cc {
            Some(cc) if code != "EnglishUS" && cc.eq_ignore_ascii_case("us") => {
                default_cc.to_lowercase()
            }
            Some(cc) => cc.to_lowercase(),
            None => default_cc.to_lowercase(),
        };

        let dir = meta_obj
            .and_then(|m| m.get("dir"))
            .and_then(|v| v.as_str())
            .filter(|s| *s == "ltr" || *s == "rtl")
            .unwrap_or(default_dir)
            .to_string();

        dictionaries.insert(code.clone(), parsed_json);

        if let Some(existing) = locales.iter_mut().find(|l| l.code == code) {
            existing.name = name;
            existing.country_code = country_code;
            existing.dir = dir;
        } else {
            locales.push(LocaleMeta {
                code,
                name,
                country_code,
                dir,
            });
        }
    }

    pub fn load_from_dir(locales_dir: &Path) -> Self {
        let mut dictionaries = HashMap::new();
        let mut locales = vec![LocaleMeta {
            code: "EnglishUS".to_string(),
            name: "English (US)".to_string(),
            country_code: "us".to_string(),
            dir: "ltr".to_string(),
        }];

        // Seed all locales auto-embedded at compile time by build.rs so standalone binaries,
        // AppImages, and macOS .app bundles always include every Crowdin language automatically.
        for (code, raw) in EMBEDDED_LOCALES {
            if let Ok(parsed) = serde_json::from_str::<Value>(raw) {
                Self::register_locale_json(
                    (*code).to_string(),
                    parsed,
                    &mut locales,
                    &mut dictionaries,
                );
            }
        }

        // Overlay or add any external locale JSON files from disk (supports user custom locales)
        if let Ok(entries) = fs::read_dir(locales_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                if path.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let code = stem.to_string();

                let Ok(raw_text) = fs::read_to_string(&path) else {
                    continue;
                };
                let Ok(parsed_json) = serde_json::from_str::<Value>(&raw_text) else {
                    continue;
                };

                Self::register_locale_json(code, parsed_json, &mut locales, &mut dictionaries);
            }
        }

        if locales.len() > 1 {
            locales[1..].sort_by_key(|a| a.name.to_lowercase());
        }

        Self {
            locales,
            dictionaries,
        }
    }

    pub fn translate(&self, locale_code: &str, dot_path: &str, fallback: &str) -> String {
        if let Some(dict) = self.dictionaries.get(locale_code) {
            if let Some(val) = Self::resolve_path(dict, dot_path) {
                if !val.trim().is_empty() {
                    return val;
                }
            }
        }
        if locale_code != "EnglishUS" {
            if let Some(en_dict) = self.dictionaries.get("EnglishUS") {
                if let Some(val) = Self::resolve_path(en_dict, dot_path) {
                    if !val.trim().is_empty() {
                        return val;
                    }
                }
            }
        }
        fallback.to_string()
    }

    fn resolve_path(root: &Value, path: &str) -> Option<String> {
        let mut current = root;
        for segment in path.split('.') {
            current = current.get(segment)?;
        }
        current.as_str().map(|s| s.to_string())
    }

    /// Resolves external locale overlays strictly preferring executable-relative, OS package,
    /// and user-config directories before ever consulting the current working directory (and
    /// restricting cwd fallback to debug builds so release binaries never load untrusted locales
    /// from an arbitrary launch folder).
    pub fn resolve_locales_dir() -> PathBuf {
        let mut candidates: Vec<PathBuf> = Vec::new();

        if let Ok(exe) = std::env::current_exe() {
            if let Some(exe_dir) = exe.parent() {
                candidates.push(exe_dir.join("locales"));
                // macOS .app bundle: Contents/MacOS/exe -> Contents/Resources/locales
                candidates.push(exe_dir.join("../Resources/locales"));
                // Linux FHS / AppImage layout: usr/bin/exe -> usr/share/udeler-reborn/locales
                candidates.push(exe_dir.join("../share/udeler-reborn/locales"));
            }
        }

        if let Some(appdir) = std::env::var_os("APPDIR") {
            let base = PathBuf::from(appdir);
            candidates.push(base.join("usr/share/udeler-reborn/locales"));
            candidates.push(base.join("locales"));
        }

        #[cfg(target_os = "linux")]
        candidates.push(PathBuf::from("/usr/share/udeler-reborn/locales"));

        let user_locales = crate::vault::Vault::get_storage_path().join("locales");
        candidates.push(user_locales.clone());

        #[cfg(debug_assertions)]
        {
            candidates.push(PathBuf::from("locales"));
            candidates.push(PathBuf::from("src/renderer/src/locales"));
        }

        for cand in &candidates {
            if cand.is_dir() {
                return cand.clone();
            }
        }

        user_locales
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_i18n_discovery_and_fallback() {
        let temp_dir = std::env::temp_dir().join("udeler_i18n_test");
        let _ = fs::remove_dir_all(&temp_dir);
        fs::create_dir_all(&temp_dir).unwrap();

        let greek_json = r#"{
            "_meta": {
                "name": "Ελληνικά (GR)",
                "countryCode": "gr",
                "dir": "ltr"
            },
            "views": {
                "login": {
                    "whosLearning": "Ποιος συνδέεται σήμερα;"
                }
            }
        }"#;
        fs::write(temp_dir.join("Greek.json"), greek_json).unwrap();

        let manager = I18nManager::load_from_dir(&temp_dir);
        assert!(manager.locales.len() >= 2);
        assert_eq!(manager.locales[0].code, "EnglishUS");
        let greek = manager
            .locales
            .iter()
            .find(|l| l.code == "Greek")
            .expect("Greek locale should be registered");
        assert_eq!(greek.country_code, "gr");

        // External override key in Greek
        assert_eq!(
            manager.translate("Greek", "views.login.whosLearning", "Who's learning today?"),
            "Ποιος συνδέεται σήμερα;"
        );

        // Missing key in Greek falls back to embedded EnglishUS, or default fallback if absent everywhere
        assert_eq!(
            manager.translate("Greek", "views.login.missingKey", "Default Fallback"),
            "Default Fallback"
        );

        let _ = fs::remove_dir_all(&temp_dir);
    }
}
