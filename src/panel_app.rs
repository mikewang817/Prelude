//! Building and managing the native macOS `PreludePanel.app` thin client.
//!
//! Following Superlogical's Rex client–server architecture, Prelude's global
//! launcher panel is a lightweight native AppKit floating `NSPanel` that talks
//! to `prelude server` over its Unix domain socket (`server.sock`). It uses
//! Carbon `RegisterEventHotKey` for global chords — requiring ZERO Ghostty
//! installation and ZERO Accessibility permissions.

use crate::exec::which;
use crate::paths;
use std::path::PathBuf;
use std::time::Duration;

const PANEL_SWIFT_SRC: &str = include_str!("../panel.swift");

const PANEL_PLIST: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>CFBundleExecutable</key><string>PreludePanel</string>
<key>CFBundleIdentifier</key><string>local.prelude.panel</string>
<key>CFBundleName</key><string>PreludePanel</string>
<key>CFBundlePackageType</key><string>APPL</string>
<key>CFBundleShortVersionString</key><string>1.0</string>
<key>LSMinimumSystemVersion</key><string>13.0</string>
<key>LSUIElement</key><true/>
</dict></plist>
"#;

pub fn app_bundle() -> PathBuf {
    paths::data().join("PreludePanel.app")
}

pub fn executable() -> PathBuf {
    app_bundle().join("Contents/MacOS/PreludePanel")
}

pub fn status_log_path() -> PathBuf {
    paths::cache().join("panel-hotkey.status")
}

fn source_stamp_path() -> PathBuf {
    app_bundle().join("Contents/Resources/source.hash")
}

fn source_hash() -> String {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in PANEL_SWIFT_SRC.as_bytes() {
        h ^= *b as u64;
        h = h.wrapping_mul(0x1000_0000_01b3);
    }
    format!("{:016x}-{}", h, env!("CARGO_PKG_VERSION"))
}

pub fn is_up_to_date() -> bool {
    executable().is_file()
        && std::fs::read_to_string(source_stamp_path())
            .ok()
            .is_some_and(|s| s.trim() == source_hash())
}

/// Build (or rebuild when `panel.swift` changed) `PreludePanel.app`.
pub fn ensure_built(force: bool) -> Result<PathBuf, String> {
    if !force && is_up_to_date() {
        return Ok(executable());
    }
    if which("swiftc").is_none() {
        return Err(
            "swiftc not found — install Xcode Command Line Tools (`xcode-select --install`)"
                .into(),
        );
    }
    let app = app_bundle();
    let macos = app.join("Contents/MacOS");
    let resources = app.join("Contents/Resources");
    std::fs::create_dir_all(&macos).map_err(|e| format!("could not create {}: {e}", macos.display()))?;
    std::fs::create_dir_all(&resources)
        .map_err(|e| format!("could not create {}: {e}", resources.display()))?;

    let src = std::env::temp_dir().join(format!("prelude-panel-{}.swift", std::process::id()));
    std::fs::write(&src, PANEL_SWIFT_SRC)
        .map_err(|e| format!("could not write temporary Swift source: {e}"))?;

    let bin = executable();
    let tmp_bin = macos.join(format!("PreludePanel.tmp.{}", std::process::id()));
    let out = std::process::Command::new("swiftc")
        .args([
            "-O",
            "-framework",
            "AppKit",
            "-framework",
            "Carbon",
            &src.to_string_lossy(),
            "-o",
            &tmp_bin.to_string_lossy(),
        ])
        .output();
    let _ = std::fs::remove_file(&src);

    match out {
        Ok(o) if !o.status.success() => {
            let _ = std::fs::remove_file(&tmp_bin);
            return Err(format!(
                "swiftc failed:\n{}",
                String::from_utf8_lossy(&o.stderr).trim()
            ));
        }
        Err(e) => {
            let _ = std::fs::remove_file(&tmp_bin);
            return Err(format!("could not run swiftc: {e}"));
        }
        Ok(_) => {}
    }

    std::fs::rename(&tmp_bin, &bin)
        .map_err(|e| format!("could not install {}: {e}", bin.display()))?;
    std::fs::write(app.join("Contents/Info.plist"), PANEL_PLIST)
        .map_err(|e| format!("could not write Info.plist: {e}"))?;
    let _ = crate::exec::run(
        &["codesign", "--force", "--sign", "-", &app.to_string_lossy()],
        Duration::from_secs(60),
    );
    let _ = std::fs::write(source_stamp_path(), format!("{}\n", source_hash()));
    Ok(bin)
}
