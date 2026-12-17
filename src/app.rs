//! Installs, watches, and uninstalls the Flightdeck Herdr layout and mod.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, SystemTime};

use serde_json::json;

use crate::paths;

/// Locates the repository's `app/` directory relative to the running binary or current directory.
pub fn default_app_source() -> PathBuf {
    if let Ok(exe) = std::env::current_exe().and_then(std::fs::canonicalize) {
        for anc in exe.ancestors() {
            let cand = anc.join("app");
            if cand.join("mods/flightdeck/main.js").is_file() {
                return cand;
            }
        }
    }
    let cwd = std::env::current_dir().unwrap_or_default().join("app");
    if cwd.join("mods/flightdeck/main.js").is_file() {
        return cwd;
    }
    cwd
}

fn collect_files(root: &Path, rel: &Path, out: &mut Vec<PathBuf>) {
    let dir = root.join(rel);
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.') || name_str == "jsconfig.json" || name_str.ends_with(".d.ts") {
            continue;
        }
        let next = rel.join(name);
        if entry.path().is_dir() {
            collect_files(root, &next, out);
        } else {
            out.push(next);
        }
    }
}

fn remove_any(path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.is_dir() => std::fs::remove_dir_all(path),
        Ok(_) => std::fs::remove_file(path),
        Err(_) => Ok(()),
    }
}

/// Copies `layouts/flightdeck.json` and `mods/flightdeck/` into `app_home` and writes `flightdeck.json`.
pub fn install(from: &Path, app_home: &Path, switch: bool) -> Result<Vec<String>, String> {
    let src_mod = from.join("mods/flightdeck");
    let src_layout = from.join("layouts/flightdeck.json");
    if !src_mod.join("main.js").is_file() {
        return Err(format!(
            "missing mods/flightdeck/main.js in {}",
            from.display()
        ));
    }
    if !src_layout.is_file() {
        return Err(format!(
            "missing layouts/flightdeck.json in {}",
            from.display()
        ));
    }

    let first = !app_home.join("layouts/flightdeck.json").exists();
    std::fs::create_dir_all(app_home.join("layouts")).map_err(|e| e.to_string())?;
    std::fs::create_dir_all(app_home.join("mods")).map_err(|e| e.to_string())?;

    std::fs::copy(&src_layout, app_home.join("layouts/flightdeck.json"))
        .map_err(|e| e.to_string())?;

    // Atomic directory swap so Herdr never reloads half a mod.
    let mut mod_files = Vec::new();
    collect_files(&src_mod, Path::new(""), &mut mod_files);
    let mod_dest = app_home.join("mods/flightdeck");
    let staging = app_home.join(".flightdeck-mod.new");
    let backup = app_home.join(".flightdeck-mod.old");
    remove_any(&staging).map_err(|e| e.to_string())?;
    remove_any(&backup).map_err(|e| e.to_string())?;
    for rel in &mod_files {
        let dst = staging.join(rel);
        if let Some(p) = dst.parent() {
            std::fs::create_dir_all(p).map_err(|e| e.to_string())?;
        }
        std::fs::copy(src_mod.join(rel), dst).map_err(|e| e.to_string())?;
    }
    if std::fs::symlink_metadata(&mod_dest).is_ok() {
        std::fs::rename(&mod_dest, &backup).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&staging, &mod_dest).map_err(|e| e.to_string())?;
    let _ = remove_any(&backup);

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let descriptor = json!({
        "bin": exe,
        "cache": paths::cache_dir(),
        "config": paths::config_dir(),
        "home": paths::home(),
        "version": env!("CARGO_PKG_VERSION"),
    });
    paths::write_json(&app_home.join("flightdeck.json"), &descriptor).map_err(|e| e.to_string())?;

    let mut lines = vec![format!(
        "installed flightdeck layout and mod ({} files) into {}",
        mod_files.len(),
        app_home.display()
    )];
    if (first || switch) && herdr_do("layout.switch", &json!({"name": "flightdeck"})) {
        lines.push(
            "switched Herdr window to the flightdeck layout (cmd-shift-l switches layouts)".into(),
        );
    }
    Ok(lines)
}

/// Watches `from` for modified files and syncs them into `app_home`.
pub fn watch(from: &Path, app_home: &Path) -> Result<(), String> {
    println!("watching {} -> {}", from.display(), app_home.display());
    let mut stamps = snapshot_mtimes(from);
    loop {
        std::thread::sleep(Duration::from_millis(400));
        let next = snapshot_mtimes(from);
        if next != stamps {
            match install(from, app_home, false) {
                Ok(lines) => {
                    for line in lines {
                        println!("{line}");
                    }
                }
                Err(err) => eprintln!("watch sync error: {err}"),
            }
            stamps = next;
        }
    }
}

fn snapshot_mtimes(from: &Path) -> HashMap<PathBuf, SystemTime> {
    let mut files = Vec::new();
    collect_files(from, Path::new(""), &mut files);
    let mut out = HashMap::new();
    for rel in files {
        let full = from.join(&rel);
        if let Ok(meta) = std::fs::metadata(&full)
            && let Ok(mtime) = meta.modified()
        {
            out.insert(rel, mtime);
        }
    }
    out
}

/// Removes the Flightdeck layout, mod, and descriptor from `app_home` and switches back to `main`.
pub fn uninstall(app_home: &Path) {
    let _ = remove_any(&app_home.join("layouts/flightdeck.json"));
    let _ = remove_any(&app_home.join("mods/flightdeck"));
    let _ = remove_any(&app_home.join("flightdeck.json"));
    let _ = herdr_do("layout.switch", &json!({"name": "main"}));
    println!(
        "removed flightdeck layout and mod from {}",
        app_home.display()
    );
}

fn herdr_do(cmd: &str, body: &serde_json::Value) -> bool {
    let bin = paths::herdr_app_bin();
    if !bin.exists() {
        return false;
    }
    Command::new(bin)
        .args(["do", cmd, &body.to_string()])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}
