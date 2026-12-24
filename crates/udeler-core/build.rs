use std::env;
use std::fs;
use std::path::PathBuf;

fn main() {
    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap());
    let locales_dir = manifest_dir.join("../../locales");
    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());
    let dest_path = out_dir.join("embedded_locales.rs");

    println!("cargo:rerun-if-changed={}", locales_dir.display());

    let mut entries: Vec<(String, PathBuf)> = Vec::new();
    if let Ok(rd) = fs::read_dir(&locales_dir) {
        for entry in rd.flatten() {
            let path = entry.path();
            if path.is_file() && path.extension().and_then(|e| e.to_str()) == Some("json") {
                if let Some(stem) = path.file_stem().and_then(|s| s.to_str()) {
                    println!("cargo:rerun-if-changed={}", path.display());
                    entries.push((stem.to_string(), path));
                }
            }
        }
    }

    entries.sort_by(|a, b| a.0.cmp(&b.0));

    let mut generated = String::from("const EMBEDDED_LOCALES: &[(&str, &str)] = &[\n");
    for (code, path) in &entries {
        let abs = fs::canonicalize(path).unwrap_or_else(|_| path.clone());
        let escaped_code = code.escape_default();
        let abs_str = abs.to_string_lossy().replace('\\', "/");
        generated.push_str(&format!(
            "    (\"{}\", include_str!(\"{}\")),\n",
            escaped_code,
            abs_str.escape_default()
        ));
    }
    generated.push_str("];\n");

    fs::write(&dest_path, generated).expect("Failed to write embedded_locales.rs");
}
