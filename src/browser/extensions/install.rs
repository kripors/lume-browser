//! Gets extensions from the Chrome Web Store and keeps them on disk as
//! `<data>/lume/extensions/<id>/<version>/`.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result, bail, ensure};

use super::WEB_PKI;

/// The Chrome version Lume claims to the store and to extensions.
pub const CHROME_VERSION: &str = "143.0.0.0";

pub fn root() -> Option<PathBuf> {
    dirs::data_dir().map(|d| d.join("lume").join("extensions"))
}

/// Folder of the newest installed version.
pub fn installed(root: &Path, id: &str) -> Option<PathBuf> {
    versions(&root.join(id)).pop().map(|(_, path)| path)
}

/// Drop versions replaced by an update. Only safe before one is loaded.
pub fn remove_old(root: &Path, id: &str) {
    let mut all = versions(&root.join(id));
    all.pop();
    for (_, path) in all {
        let _ = std::fs::remove_dir_all(path);
    }
}

/// Oldest first.
fn versions(dir: &Path) -> Vec<(Vec<u32>, PathBuf)> {
    let entries = std::fs::read_dir(dir).into_iter().flatten().flatten();
    let mut all: Vec<_> = entries
        .filter_map(|e| Some((version_key(e.file_name().to_str()?)?, e.path())))
        .filter(|(_, path)| path.join("manifest.json").is_file())
        .collect();
    all.sort();
    all
}

/// "2026.11.3" as numbers; `None` when it is not a Chrome version.
fn version_key(version: &str) -> Option<Vec<u32>> {
    version.split('.').map(|part| part.parse().ok()).collect()
}

/// Install the store's current version unless it is already here.
/// Blocking: call it off the main thread.
pub fn install_latest(root: &Path, id: &str) -> Result<PathBuf> {
    let url = format!(
        "https://clients2.google.com/service/update2/crx?prodversion={CHROME_VERSION}\
         &acceptformat=crx3&x=id%3D{id}%26uc&response="
    );
    let answer = String::from_utf8(fetch(&format!("{url}updatecheck"))?)?;
    let version = offered_version(&answer).context("the store does not offer it")?;
    let dir = root.join(id);
    let target = dir.join(version);
    if target.join("manifest.json").is_file() {
        return Ok(target);
    }
    let package = fetch(&format!("{url}redirect"))?;
    let partial = dir.join("partial");
    let _ = std::fs::remove_dir_all(&partial);
    std::fs::create_dir_all(&partial)?;
    let zip = dir.join("partial.zip");
    std::fs::write(&zip, zip_of(&package)?)?;
    let unpacked = Command::new("/usr/bin/ditto")
        .arg("-xk")
        .args([&zip, &partial])
        .status()?;
    let _ = std::fs::remove_file(&zip);
    ensure!(unpacked.success(), "the package could not be opened");
    work_around_webkit(&partial)?;
    if id == WEB_PKI {
        add_web_pki_bridge(&partial)?;
    }
    let _ = std::fs::remove_dir_all(&target);
    std::fs::rename(&partial, &target)?;
    Ok(target)
}

fn fetch(url: &str) -> Result<Vec<u8>> {
    let out = Command::new("/usr/bin/curl")
        .args(["-fsSL", "--proto", "=https", "--max-time", "180"])
        .args(["--max-filesize", "200000000", url])
        .output()?;
    if !out.status.success() {
        bail!("{}", String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

/// The version in the store's answer. It becomes a folder name, so
/// anything but numbers and dots is refused.
fn offered_version(answer: &str) -> Option<&str> {
    let check = answer.split("<updatecheck").nth(1)?;
    let version = check.split(" version=\"").nth(1)?.split('"').next()?;
    version_key(version).map(|_| version)
}

/// A .crx is a signed header followed by a plain zip.
fn zip_of(package: &[u8]) -> Result<&[u8]> {
    ensure!(
        package.get(..8) == Some(b"Cr24\x03\0\0\0"),
        "not an extension package"
    );
    let header = package.get(8..12).context("package cut short")?;
    let header = u32::from_le_bytes(header.try_into()?) as usize;
    package
        .get(12..)
        .and_then(|rest| rest.get(header..))
        .context("package cut short")
}

/// Sites with an older Web PKI library do not recognise Lume as Chrome and
/// talk with `postMessage`, which the Chrome edition does not listen to.
const WEB_PKI_BRIDGE: &str = r#""use strict";
(() => {
  const request = "com.lacunasoftware.WebPKI.RequestEvent";
  const response = "com.lacunasoftware.WebPKI.ResponseEvent";
  window.addEventListener("message", (e) => {
    if (e.source === window && e.data && e.data.port === request) {
      document.dispatchEvent(new CustomEvent(request, { detail: e.data.message }));
    }
  });
  document.addEventListener(response, (e) => {
    const target = location.origin === "null" ? "*" : location.origin;
    window.postMessage({ port: response, message: e.detail }, target);
  });
})();
"#;

fn add_web_pki_bridge(dir: &Path) -> Result<()> {
    let mut manifest = read_manifest(dir)?;
    manifest["content_scripts"]
        .as_array_mut()
        .context("unexpected manifest")?
        .push(serde_json::json!({
            "matches": ["http://*/*", "https://*/*"],
            "js": ["lume-bridge.js"],
            "all_frames": true
        }));
    std::fs::write(dir.join("lume-bridge.js"), WEB_PKI_BRIDGE)?;
    std::fs::write(dir.join("manifest.json"), manifest.to_string())?;
    Ok(())
}

fn read_manifest(dir: &Path) -> Result<serde_json::Value> {
    let text = std::fs::read_to_string(dir.join("manifest.json"))?;
    Ok(serde_json::from_str(text.trim_start_matches('\u{feff}'))?)
}

/// Two things Bitwarden does that WebKit cannot take (macOS 27.4):
/// - touching a window that `getViews` returned crashes the extension with
///   all its pages; without the function it takes the list for empty.
/// - asking whether it has "privacy", unknown to WebKit, throws and leaves
///   the popup blank; "nativeMessaging" is known and Lume never grants it.
const WORKAROUNDS: [(&str, &str); 2] = [
    ("chrome.extension.getViews", "globalThis.lumeHasNoViews"),
    (
        r#"permissionsGranted(["privacy"])"#,
        r#"permissionsGranted(["nativeMessaging"])"#,
    ),
];

/// `new WebSocket` in a background worker waits for the thread it runs on, so
/// the extension hangs for good (macOS 27.4). Bitwarden does it once logged
/// in; without the class it logs an error and tries again later.
/// shortcut: no live sync in Bitwarden, until WebKit fixes it.
const NO_WORKER_SOCKETS: &str = "self.WebSocket = undefined;\n";

/// Runs at every load: copies installed by an older Lume need it too.
pub fn remove_worker_sockets(dir: &Path) -> Result<()> {
    let manifest = read_manifest(dir)?;
    let Some(worker) = manifest["background"]["service_worker"].as_str() else {
        return Ok(());
    };
    let path = dir.join(worker);
    let code = std::fs::read(&path)?;
    if code.starts_with(NO_WORKER_SOCKETS.as_bytes()) {
        return Ok(());
    }
    let partial = path.with_extension("part");
    std::fs::write(&partial, [NO_WORKER_SOCKETS.as_bytes(), &code].concat())?;
    std::fs::rename(partial, path)?;
    Ok(())
}

fn work_around_webkit(dir: &Path) -> Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let path = entry?.path();
        if path.is_dir() {
            work_around_webkit(&path)?;
        } else if path.extension().is_some_and(|e| e == "js") {
            // Anything but UTF-8 has none of these.
            let Ok(code) = std::fs::read_to_string(&path) else {
                continue;
            };
            if WORKAROUNDS.iter().any(|(from, _)| code.contains(from)) {
                let fixed = WORKAROUNDS
                    .iter()
                    .fold(code, |code, (from, to)| code.replace(from, to));
                std::fs::write(path, fixed)?;
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_answer_gives_a_safe_version() {
        let ok = r#"<?xml version="1.0"?><gupdate><app status="ok"><updatecheck codebase="https://x/a.crx" status="ok" version="2.18.3"/></app></gupdate>"#;
        assert_eq!(offered_version(ok), Some("2.18.3"));
        assert_eq!(offered_version(&ok.replace("2.18.3", "../../x")), None);
        // Not offered: only the XML declaration has a version.
        let none = r#"<?xml version="1.0"?><gupdate><app status="ok"><updatecheck status="noupdate"/></app></gupdate>"#;
        assert_eq!(offered_version(none), None);
    }

    #[test]
    fn package_header_is_skipped_and_bad_packages_refused() {
        let mut package = b"Cr24\x03\0\0\0\x02\0\0\0".to_vec();
        package.extend(b"hhPK");
        assert_eq!(zip_of(&package).unwrap(), b"PK");
        assert!(zip_of(b"<html>login</html>").is_err());
        assert!(zip_of(b"Cr24\x03\0\0\0\xff\xff\xff\xffPK").is_err());
        assert!(zip_of(b"Cr24\x03\0\0\0").is_err());
    }

    #[test]
    fn package_is_adapted_to_webkit() {
        let dir = std::env::temp_dir().join(format!("lume-ext-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("popup")).unwrap();
        let manifest = "\u{feff}{\"content_scripts\":[{}]}";
        std::fs::write(dir.join("manifest.json"), manifest).unwrap();
        let code = r#"chrome.extension.getViews?1:x.permissionsGranted(["privacy"])"#;
        std::fs::write(dir.join("popup/app.js"), code).unwrap();
        std::fs::write(dir.join("odd.js"), b"\xff\xfe").unwrap();
        work_around_webkit(&dir).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("popup/app.js")).unwrap(),
            r#"globalThis.lumeHasNoViews?1:x.permissionsGranted(["nativeMessaging"])"#
        );
        add_web_pki_bridge(&dir).unwrap();
        let written = read_manifest(&dir).unwrap();
        assert_eq!(written["content_scripts"][1]["js"][0], "lume-bridge.js");
        assert!(dir.join("lume-bridge.js").is_file());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn worker_loses_websocket_once() {
        let dir = std::env::temp_dir().join(format!("lume-ext-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let manifest = r#"{"background":{"service_worker":"bg.js"}}"#;
        std::fs::write(dir.join("manifest.json"), manifest).unwrap();
        std::fs::write(dir.join("bg.js"), "start()").unwrap();
        for _ in 0..2 {
            remove_worker_sockets(&dir).unwrap();
            let code = std::fs::read_to_string(dir.join("bg.js")).unwrap();
            assert_eq!(code, "self.WebSocket = undefined;\nstart()");
        }
        std::fs::write(dir.join("manifest.json"), "{}").unwrap();
        remove_worker_sockets(&dir).unwrap();
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn newest_version_wins_by_number_and_unfinished_ones_do_not_count() {
        let root = std::env::temp_dir().join(format!("lume-ext-{}", uuid::Uuid::new_v4()));
        for version in ["2.9.0", "2.18.3", "partial"] {
            let dir = root.join("x").join(version);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("manifest.json"), "{}").unwrap();
        }
        std::fs::create_dir_all(root.join("x/3.0.0")).unwrap();
        assert_eq!(installed(&root, "x"), Some(root.join("x/2.18.3")));
        remove_old(&root, "x");
        assert!(!root.join("x/2.9.0").exists());
        assert!(root.join("x/2.18.3").exists());
        assert_eq!(installed(&root, "y"), None);
        std::fs::remove_dir_all(root).unwrap();
    }
}
