//! Production macOS global hotkey integration.
//!
//! The latency-sensitive launcher remains a terminal program. This module is
//! reached through `prelude global ...` and panel/update startup. It manages
//! the hidden Ghostty instance and the marked ordinary-Ghostty key block that
//! keeps both launcher entry points identical. No GUI framework or hotkey
//! dependency is linked into the Prelude binary itself.
//!
//! There is no terminal backend to choose. There was, while a press built a
//! window to leave a command in; the panel copies instead, so the only
//! terminal in this module is the one the panel itself is.

use serde::Serialize;
use std::ffi::OsStr;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const LABEL: &str = "app.prelude.hotkey";
const DEFAULT_HOTKEY: &str = "cmd+shift+space";
const LEGACY_DEFAULT_HOTKEY: &str = "cmd+space";
/// The launcher panel is a Ghostty quick terminal: a real macOS panel, hidden
/// from the Dock and the app switcher, hosting one long-lived `prelude _panel`
/// loop. Ghostty registers the chord itself, so nothing of Prelude's runs at
/// press time and there is no terminal to build.
const QUICK_CONFIG: &str = "quick-terminal.ghostty";
const TERMINAL_BINDINGS_START: &str = "# >>> Prelude launcher keys >>>";
const TERMINAL_BINDINGS_END: &str = "# <<< Prelude launcher keys <<<";
const TERMINAL_BINDINGS: &str = "# >>> Prelude launcher keys >>>\n\
# Keep Prelude opened from a terminal identical to its Quick Terminal.\n\
keybind = ctrl+enter=text:\\x07\n\
keybind = ctrl+shift+enter=text:\\x1d\n\
keybind = ctrl+alt+enter=text:\\x19\n\
# <<< Prelude launcher keys <<<\n";

#[derive(Clone, Debug, PartialEq, Eq)]
struct Hotkey {
    cmd: bool,
    option: bool,
    ctrl: bool,
    shift: bool,
    key: String,
    key_code: u32,
}

impl Hotkey {
    fn parse(value: &str) -> Result<Self, String> {
        let mut cmd = false;
        let mut option = false;
        let mut ctrl = false;
        let mut shift = false;
        let mut key = None;
        for raw in value.split('+') {
            let part = raw.trim().to_ascii_lowercase();
            let slot = match part.as_str() {
                "cmd" | "command" => Some(&mut cmd),
                "option" | "alt" => Some(&mut option),
                "ctrl" | "control" => Some(&mut ctrl),
                "shift" => Some(&mut shift),
                _ => None,
            };
            if let Some(slot) = slot {
                if *slot {
                    return Err(format!("duplicate hotkey modifier {part:?}"));
                }
                *slot = true;
                continue;
            }
            if key.is_some() || part.is_empty() {
                return Err(format!(
                    "invalid hotkey {value:?}; use modifiers joined to one space, letter or digit"
                ));
            }
            key = Some(part);
        }
        if !(cmd || option || ctrl || shift) {
            return Err("a global hotkey needs cmd, option, ctrl or shift".into());
        }
        let key =
            key.ok_or_else(|| "a global hotkey needs a key after its modifiers".to_string())?;
        let key_code = key_code(&key).ok_or_else(|| {
            format!("unsupported hotkey key {key:?}; choose space, a letter or a digit")
        })?;
        Ok(Self {
            cmd,
            option,
            ctrl,
            shift,
            key,
            key_code,
        })
    }

    fn canonical(&self) -> String {
        let mut parts = Vec::new();
        if self.cmd {
            parts.push("cmd");
        }
        if self.option {
            parts.push("option");
        }
        if self.ctrl {
            parts.push("ctrl");
        }
        if self.shift {
            parts.push("shift");
        }
        parts.push(&self.key);
        parts.join("+")
    }

    /// The chord as macOS records it in its own shortcut table: Cocoa event
    /// flags, not the Carbon bits `RegisterEventHotKey` takes.
    fn cocoa_mask(&self) -> u32 {
        let mut mask = 0;
        if self.shift {
            mask |= COCOA_SHIFT;
        }
        if self.ctrl {
            mask |= COCOA_CONTROL;
        }
        if self.option {
            mask |= COCOA_OPTION;
        }
        if self.cmd {
            mask |= COCOA_COMMAND;
        }
        mask
    }

    fn matches_raycast(&self, value: &str) -> bool {
        let mut command = false;
        let mut option = false;
        let mut control = false;
        let mut shift = false;
        let mut code = None;
        for part in value.split('-') {
            match part.to_ascii_lowercase().as_str() {
                "command" => command = true,
                "option" => option = true,
                "control" => control = true,
                "shift" => shift = true,
                number => code = number.parse::<u32>().ok(),
            }
        }
        command == self.cmd
            && option == self.option
            && control == self.ctrl
            && shift == self.shift
            && code == Some(self.key_code)
    }
}

fn key_code(key: &str) -> Option<u32> {
    Some(match key {
        "a" => 0,
        "s" => 1,
        "d" => 2,
        "f" => 3,
        "h" => 4,
        "g" => 5,
        "z" => 6,
        "x" => 7,
        "c" => 8,
        "v" => 9,
        "b" => 11,
        "q" => 12,
        "w" => 13,
        "e" => 14,
        "r" => 15,
        "y" => 16,
        "t" => 17,
        "1" => 18,
        "2" => 19,
        "3" => 20,
        "4" => 21,
        "6" => 22,
        "5" => 23,
        "9" => 25,
        "7" => 26,
        "8" => 28,
        "0" => 29,
        "o" => 31,
        "u" => 32,
        "i" => 34,
        "p" => 35,
        "l" => 37,
        "j" => 38,
        "k" => 40,
        "n" => 45,
        "m" => 46,
        "space" => 49,
        _ => return None,
    })
}

#[derive(Clone, Debug)]
struct GlobalConfig {
    hotkey: Hotkey,
    /// Where the panel itself stands. `None` is `$HOME`, and stays unwritten
    /// so the config carries no personal path until somebody asks for one.
    directory: Option<PathBuf>,
}

impl Default for GlobalConfig {
    fn default() -> Self {
        Self {
            // Cmd+Space belongs to Spotlight on a stock Mac. Requiring a
            // second configuration command made the advertised default an
            // installation that could never work, so fresh installs start on
            // the intentionally free Cmd+Shift+Space chord.
            hotkey: Hotkey::parse(DEFAULT_HOTKEY).expect("default hotkey"),
            directory: None,
        }
    }
}

/// A configured directory reaches a process argument on one path and an Apple
/// Event on the other, so it is held to one rule strict enough for both rather
/// than escaped twice. Existence is deliberately not checked here: a directory
/// that is removed later must not make every `prelude global` command fail.
fn parse_directory(value: &str) -> Result<PathBuf, String> {
    let value = value.trim();
    let expanded = match value.strip_prefix("~/") {
        Some(rest) => crate::paths::home().join(rest),
        None => PathBuf::from(value),
    };
    if !expanded.is_absolute() {
        return Err(format!(
            "the launcher directory must be an absolute path; got {value:?}"
        ));
    }
    let text = expanded.to_string_lossy();
    if let Some(bad) = text.chars().find(|c| "\"'`$\\\n\r".contains(*c)) {
        return Err(format!(
            "the launcher directory may not contain {bad:?}; it has to be safe as both a process argument and an Apple Event"
        ));
    }
    Ok(expanded)
}

fn effective_directory(config: &GlobalConfig) -> PathBuf {
    config
        .directory
        .clone()
        .unwrap_or_else(crate::paths::home)
}

fn available_directory(config: &GlobalConfig) -> PathBuf {
    let directory = effective_directory(config);
    if directory.is_dir() {
        directory
    } else {
        crate::paths::home()
    }
}

#[derive(Debug, Serialize)]
pub struct GlobalStatus {
    pub schema: u8,
    pub backend: &'static str,
    pub server_running: bool,
    pub app_installed: bool,
    pub launch_agent_installed: bool,
    pub helper_supervised: bool,
    pub helper_running: bool,
    /// Native Carbon `RegisterEventHotKey` needs no Accessibility permission,
    /// so `Some(true)` once the panel reports its chord registered.
    pub accessibility_granted: Option<bool>,
    pub hotkey_registered: bool,
    pub selected_hotkey: String,
    /// The macOS shortcut or application known to hold the chord.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hotkey_owner: Option<String>,
    /// False when a source could not be read, so an absent owner means none
    /// was found rather than none exists.
    pub owner_checks_complete: bool,
    /// Where both launcher entry points stand, and whether it is still there.
    pub launch_directory: String,
    pub launch_directory_exists: bool,
    pub ghostty_available: Option<bool>,
    pub terminal_bindings_installed: bool,
    pub zsh_widget_available: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_event: Option<serde_json::Value>,
}

pub(crate) fn ghostty_app() -> Option<PathBuf> {
    [
        PathBuf::from("/Applications/Ghostty.app"),
        crate::paths::home().join("Applications/Ghostty.app"),
    ]
    .into_iter()
    .find(|path| path.is_dir())
}

fn ghostty_executable() -> Option<PathBuf> {
    ghostty_app().map(|app| app.join("Contents/MacOS/ghostty"))
}

/// Open a terminal standing in `directory` — a tab where there is a window to
/// put one in, a new instance only when there is not.
///
/// A tab, because a new instance is not what the chord means. `Open terminal
/// in containing folder` is asked of a launcher by somebody who already has a
/// terminal open; answering it with a second copy of the application leaves
/// them to find the new window among their own, and leaves a process behind
/// that outlives the question. It also compounds: every press was another
/// instance, and instances are exactly what makes the rest of this file hard —
/// they all share Ghostty's bundle identity.
///
/// **A tab has to be asked for by pid, and that is the whole difficulty.**
/// Ghostty 1.3 answers `new tab` over AppleScript, but an Apple Event is
/// addressed to a *bundle*, and macOS then picks an instance — measured here
/// picking the hidden panel, which has no windows and is the one instance a
/// tab must never land in. Neither activating the intended instance first nor
/// asking for its front window changes that choice. So the event is built by
/// hand and addressed with `descriptorWithProcessIdentifier`, which is the
/// only form that says *which* Ghostty.
///
/// Which leaves picking the pid, and that is `ordinary_pids`: every Ghostty
/// except the panel, named the way `instance_pids` already names it.
///
/// The fallback below is the old behaviour and stays exactly as it was,
/// because it is also the recovery path: `-n` forces a new instance so macOS
/// cannot deliver the launch to the panel, and nothing here passes
/// `--config-file`, so the window reads the person's own configuration rather
/// than the panel's.
/// Open a terminal standing in `directory` — completely terminal-agnostic.
///
/// Respects `PRELUDE_TERMINAL` if set (`rex`, `ghostty`, `iterm`, `wezterm`,
/// `kitty`, `warp`, `alacritty`, `terminal`). Otherwise prefers Rex when
/// available, then Ghostty, iTerm, WezTerm, Kitty, Warp, Alacritty, and
/// always falls back to macOS Terminal.app.
pub fn open_directory(directory: &Path) -> Result<(), String> {
    if !directory.is_dir() {
        return Err(format!(
            "{} is not a folder any more",
            crate::paths::tilde(&directory.to_string_lossy())
        ));
    }
    let dir_s = directory.to_string_lossy().into_owned();
    let pref = std::env::var("PRELUDE_TERMINAL")
        .ok()
        .map(|s| s.trim().to_ascii_lowercase())
        .unwrap_or_default();

    let order: Vec<&str> = if pref.is_empty() {
        vec!["rex", "ghostty", "iterm", "wezterm", "kitty", "warp", "alacritty", "terminal"]
    } else {
        vec![pref.as_str(), "terminal"]
    };

    for term in order {
        match term {
            "rex" => {
                if open_in_rex(directory) {
                    return Ok(());
                }
            }
            "ghostty" => {
                if let Some(app) = ghostty_app() {
                    if open_tab(directory) {
                        return Ok(());
                    }
                    let ok = Command::new("/usr/bin/open")
                        .args(["-a"])
                        .arg(&app)
                        .arg("--args")
                        .arg(format!("--working-directory={dir_s}"))
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success());
                    if ok {
                        return Ok(());
                    }
                }
            }
            "iterm" | "iterm2" => {
                if let Some(app) = installed_app("iTerm.app") {
                    if open_app_with_dir(&app, &dir_s) {
                        return Ok(());
                    }
                }
            }
            "wezterm" => {
                if let Some(app) = installed_app("WezTerm.app") {
                    if open_app_with_dir(&app, &dir_s) {
                        return Ok(());
                    }
                }
            }
            "kitty" => {
                if let Some(app) = installed_app("kitty.app") {
                    let ok = Command::new("/usr/bin/open")
                        .args(["-a"])
                        .arg(&app)
                        .args(["--args", "--directory", &dir_s])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success());
                    if ok {
                        return Ok(());
                    }
                }
            }
            "warp" => {
                if let Some(app) = installed_app("Warp.app") {
                    if open_app_with_dir(&app, &dir_s) {
                        return Ok(());
                    }
                }
            }
            "alacritty" => {
                if let Some(app) = installed_app("Alacritty.app") {
                    let ok = Command::new("/usr/bin/open")
                        .args(["-a"])
                        .arg(&app)
                        .args(["--args", "--working-directory", &dir_s])
                        .stdin(Stdio::null())
                        .stdout(Stdio::null())
                        .stderr(Stdio::null())
                        .status()
                        .is_ok_and(|s| s.success());
                    if ok {
                        return Ok(());
                    }
                }
            }
            _ => {
                let ok = Command::new("/usr/bin/open")
                    .args(["-a", "Terminal", &dir_s])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .is_ok_and(|s| s.success());
                if ok {
                    return Ok(());
                }
            }
        }
    }
    Err("could not open any terminal in that folder".into())
}

fn installed_app(bundle: &str) -> Option<PathBuf> {
    [
        PathBuf::from("/Applications").join(bundle),
        crate::paths::home().join("Applications").join(bundle),
    ]
    .into_iter()
    .find(|p| p.is_dir())
}

fn open_app_with_dir(app: &Path, dir: &str) -> bool {
    Command::new("/usr/bin/open")
        .arg("-a")
        .arg(app)
        .arg(dir)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Open a new tab or session in Superlogical Rex standing in `directory`.
fn open_in_rex(directory: &Path) -> bool {
    let Some(rex) = crate::exec::which("rex") else {
        return false;
    };
    let dir_s = directory.to_string_lossy().into_owned();
    let rex_s = rex.to_string_lossy().into_owned();
    let session = std::env::var("REX_SESSION").ok().filter(|s| !s.is_empty()).or_else(|| {
        let out = crate::exec::run(&[&rex_s, "ls", "--json"], Duration::from_secs(2));
        let v: serde_json::Value = serde_json::from_str(&out).ok()?;
        let arr = v.as_array().or_else(|| v.get("sessions")?.as_array())?;
        arr.first()?
            .get("session_id")
            .or_else(|| arr.first()?.get("id"))
            .and_then(|s| s.as_str())
            .map(str::to_string)
    });
    let ok = match session {
        Some(sid) => Command::new(&rex)
            .args(["run", "-s", &sid, "-c", &dir_s])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success()),
        None => {
            let name = directory
                .file_name()
                .and_then(|n| n.to_str())
                .filter(|n| !n.is_empty())
                .unwrap_or("prelude");
            Command::new(&rex)
                .args(["new", name, "-c", &dir_s])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        }
    };
    if ok {
        let _ = Command::new("/usr/bin/open")
            .args(["-a", "Rex"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    ok
}

/// Launch an interactive agent CLI in a new terminal tab (preferring Superlogical Rex
/// via IPC with zero TCC prompts; otherwise opening the user's terminal with the
/// command ready on the clipboard).
pub fn open_command_in_terminal(cmd: &str, cwd: Option<&Path>) -> Result<String, String> {
    let dir = cwd
        .filter(|p| p.is_dir())
        .map(Path::to_path_buf)
        .unwrap_or_else(launch_directory);
    let dir_s = dir.to_string_lossy().into_owned();

    if let Some(rex) = crate::exec::which("rex") {
        let rex_s = rex.to_string_lossy().into_owned();
        let session = std::env::var("REX_SESSION")
            .ok()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let out = crate::exec::run(&[&rex_s, "ls", "--json"], Duration::from_secs(2));
                let v: serde_json::Value = serde_json::from_str(&out).ok()?;
                let arr = v.as_array().or_else(|| v.get("sessions")?.as_array())?;
                arr.first()?
                    .get("session_id")
                    .or_else(|| arr.first()?.get("id"))
                    .and_then(|s| s.as_str())
                    .map(str::to_string)
            });
        let ok = match session {
            Some(sid) => Command::new(&rex)
                .args(["run", "-s", &sid, "-c", &dir_s, "--", cmd])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success()),
            None => Command::new(&rex)
                .args(["new", cmd, "-c", &dir_s, "--", cmd])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success()),
        };
        if ok {
            let _ = Command::new("/usr/bin/open")
                .args(["-a", "Rex"])
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            return Ok(format!("started {cmd} in Rex"));
        }
    }

    crate::ui::copy(cmd);
    let _ = open_directory(&dir);
    Ok(format!("copied `{cmd}` and opened terminal"))
}

/// Ask each ordinary Ghostty for a tab, and stop at the first that answers.
///
/// False means there was nobody to ask, or nobody who could — never that the
/// person now has a tab somewhere they were not told about.
fn open_tab(directory: &Path) -> bool {
    let panel = instance_pids();
    // `-a` again, and here it is the *ordinary* instance it would hide: the
    // zsh widget runs inside the terminal the person is working in, so the one
    // Ghostty this is looking for is Prelude's own ancestor exactly when the
    // launcher was opened with Ctrl+R.
    let all = crate::exec::run(&["/usr/bin/pgrep", "-a", "-x", "ghostty"], Duration::from_secs(2));
    ordinary_pids(&all, &panel)
        .into_iter()
        .any(|pid| tab_in(pid, directory))
}

/// The Ghostty instances a person actually works in: all of them, minus the
/// dedicated panel.
///
/// Split out from the two subprocesses that feed it so the one rule worth
/// getting wrong — *never the panel* — is testable without a machine that
/// happens to be running Ghostty.
fn ordinary_pids(pgrep_output: &str, panel: &[u32]) -> Vec<u32> {
    pgrep_output
        .lines()
        .filter_map(|line| line.trim().parse::<u32>().ok())
        .filter(|pid| !panel.contains(pid))
        .collect()
}

/// One `new tab`, addressed to one process.
///
/// `NWin` is the second attempt rather than a different feature: `NTab`
/// answers `errAEEventNotHandled` when the instance has no window to put a tab
/// into, which is indistinguishable from the command being unimplemented and
/// is why the first version of this looked like Ghostty refusing pid-addressed
/// events altogether.
///
/// The path travels as an argument, never inside the script. Everything Prelude
/// hands to AppleScript has to survive being a quotation mark or a newline, and
/// a folder name may hold either.
fn tab_in(pid: u32, directory: &Path) -> bool {
    let pid = pid.to_string();
    let directory = directory.to_string_lossy();
    let out = crate::exec::capture(
        &["/usr/bin/osascript", "-l", "JavaScript", "-e", NEW_TAB_JS, "--", &pid, &directory],
        Duration::from_secs(10),
    );
    out.status == Some(0) && String::from_utf8_lossy(&out.stdout).trim() == "ok"
}

/// `new tab in window 1 with configuration {initial working directory: …}`,
/// addressed to one pid, then that window brought to the front.
///
/// The four-character codes are Ghostty's own, from its scripting dictionary:
/// `Ghst` is the suite, `NTab`/`NWin`/`AcWn` the three commands, `GNtW` the
/// window a tab goes in, `GNtS`/`GNwS` the surface configuration and `GScD`
/// the directory inside it.
///
/// Activation is asked for twice on purpose. `AcWn` raises the window within
/// Ghostty; it does not make Ghostty the active application, so on its own the
/// new tab is created correctly and stays behind whatever the person was
/// looking at — which is the same "did nothing" this whole path exists to stop.
const NEW_TAB_JS: &str = r#"
ObjC.import('Foundation'); ObjC.import('AppKit');
var A = $.NSAppleEventDescriptor;
function fcc(s) {
  return ((s.charCodeAt(0) << 24) >>> 0) + (s.charCodeAt(1) << 16) + (s.charCodeAt(2) << 8) + s.charCodeAt(3);
}
function spec(cls, index) {
  var r = A.recordDescriptor;
  r.setDescriptorForKeyword(A.descriptorWithTypeCode(fcc(cls)), fcc('want'));
  r.setDescriptorForKeyword(A.descriptorWithEnumCode(fcc('indx')), fcc('form'));
  r.setDescriptorForKeyword(A.descriptorWithInt32(index), fcc('seld'));
  r.setDescriptorForKeyword(A.nullDescriptor, fcc('from'));
  return r.coerceToDescriptorType(fcc('obj '));
}
function config(dir) {
  var r = A.recordDescriptor;
  r.setDescriptorForKeyword(A.descriptorWithString(dir), fcc('GScD'));
  var c = r.coerceToDescriptorType(fcc('GScf'));
  return c.isNil() ? r : c;
}
function send(pid, id, params) {
  var e = A.appleEventWithEventClassEventIDTargetDescriptorReturnIDTransactionID(
    fcc('Ghst'), fcc(id), A.descriptorWithProcessIdentifier(pid), -1, 0);
  for (var k in params) e.setParamDescriptorForKeyword(params[k], fcc(k));
  var err = Ref();
  var reply = e.sendEventWithOptionsTimeoutError(3, 30, err);
  if (reply.isNil()) return -1;
  var n = reply.paramDescriptorForKeyword(fcc('errn'));
  return n.isNil() ? 0 : n.int32Value;
}
function run(argv) {
  var pid = parseInt(argv[0], 10), dir = argv[1];
  if (!pid || !dir) return 'no';
  var code = send(pid, 'NTab', { 'GNtW': spec('Gwnd', 1), 'GNtS': config(dir) });
  if (code != 0) code = send(pid, 'NWin', { 'GNwS': config(dir) });
  if (code != 0) return 'no';
  send(pid, 'AcWn', { '----': spec('Gwnd', 1) });
  var app = $.NSRunningApplication.runningApplicationWithProcessIdentifier(pid);
  if (!app.isNil()) app.activateWithOptions(0);
  return 'ok';
}
"#;

fn quick_config_path() -> PathBuf {
    crate::paths::config().join(QUICK_CONFIG)
}

fn launch_agent_path() -> PathBuf {
    crate::paths::home()
        .join("Library/LaunchAgents")
        .join(format!("{LABEL}.plist"))
}

fn config_path() -> PathBuf {
    crate::paths::config().join("global.toml")
}



fn stdout_path() -> PathBuf {
    crate::paths::cache().join("global-hotkey.log")
}

fn stderr_path() -> PathBuf {
    crate::paths::cache().join("global-hotkey-error.log")
}

fn event_tap_path() -> PathBuf {
    crate::paths::cache().join("global-event-tap")
}

fn config_from(path: &Path) -> Result<GlobalConfig, String> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(GlobalConfig::default()),
        Err(e) => return Err(format!("could not read {}: {e}", path.display())),
    };
    let parsed = crate::minitoml::parse(&text);
    let root = parsed.get("");
    // A `backend` key written by an older build is simply not read. It chose
    // where a handed-over command opened, and nothing opens now.
    let hotkey = Hotkey::parse(
        root.and_then(|table| table.get("hotkey"))
            .map(String::as_str)
            .unwrap_or(DEFAULT_HOTKEY),
    )?;
    let directory = root
        .and_then(|table| table.get("directory"))
        .map(String::as_str)
        .filter(|value| !value.trim().is_empty())
        .map(parse_directory)
        .transpose()?;
    Ok(GlobalConfig { hotkey, directory })
}

fn configured() -> Result<GlobalConfig, String> {
    config_from(&config_path())
}

fn config_body(config: &GlobalConfig) -> String {
    let directory = match &config.directory {
        Some(directory) => format!("directory = \"{}\"\n", directory.display()),
        None => String::new(),
    };
    format!(
        "# Chord and starting directory for the global launcher panel.\n# An unset directory means $HOME.\nhotkey = \"{}\"\n{directory}",
        config.hotkey.canonical()
    )
}

fn write_config(config: &GlobalConfig) -> Result<(), String> {
    let path = config_path();
    crate::cache::write_atomic(&path, config_body(config).as_bytes())
        .map_err(|e| format!("could not write {}: {e}", path.display()))?;
    private_file(&path)?;
    Ok(())
}

fn write_directory(value: &str) -> Result<String, String> {
    let directory = parse_directory(value)?;
    if !directory.is_dir() {
        return Err(format!("{} is not a directory", directory.display()));
    }
    let mut config = configured()?;
    config.directory = Some(directory.clone());
    write_config(&config)?;
    Ok(format!("global launcher directory: {}", directory.display()))
}

fn clear_directory() -> Result<String, String> {
    let mut config = configured()?;
    config.directory = None;
    write_config(&config)?;
    Ok(format!(
        "global launcher directory: {} (default)",
        crate::paths::home().display()
    ))
}


/// What the settings panel shows without parsing `global.toml` itself.
///
/// One reader, so a row and `prelude global status` cannot disagree about
/// which chord is configured.
pub struct GlobalSummary {
    pub hotkey: String,
    pub directory: String,
    pub hotkey_source: &'static str,
    pub directory_source: &'static str,
    pub installed: bool,
}

pub fn configured_summary() -> GlobalSummary {
    let saved = config_path().is_file();
    let config = configured().unwrap_or_default();
    let directory_saved = config.directory.is_some();
    GlobalSummary {
        hotkey: config.hotkey.canonical(),
        directory: effective_directory(&config).to_string_lossy().into_owned(),
        hotkey_source: if saved { "saved" } else { "default" },
        directory_source: if directory_saved { "saved" } else { "default" },
        installed: crate::panel_app::executable().is_file() || quick_config_path().is_file(),
    }
}

/// The settings surface may reveal or copy the authoritative file, but never
/// parses or writes it itself.
pub fn config_file() -> PathBuf {
    config_path()
}

/// The one directory both launcher entry points stand in.
pub fn launch_directory() -> PathBuf {
    configured()
        .map(|config| available_directory(&config))
        .unwrap_or_else(|_| crate::paths::home())
}

/// Set the chord from the settings panel, with the same validation, the same
/// conflict check and the same panel restart the CLI performs.
pub fn set_hotkey(value: &str) -> Result<String, String> {
    Hotkey::parse(value).and_then(write_hotkey)
}

pub fn set_directory(value: &str) -> Result<String, String> {
    write_directory(value)
}

pub fn set_directory_default() -> Result<String, String> {
    clear_directory()
}

/// Start the panel instance if it is not up. There is nothing to reveal
/// without one, and the chord belongs to Ghostty rather than to us — so this
/// is "make sure it exists", not "show it".
/// Start the native panel if not running, and reveal it immediately via SIGUSR1.
pub fn open_panel() -> Result<(), String> {
    if !native_panel_running() {
        start_current()?;
    }
    signal_native_panel_show();
    Ok(())
}

/// Stop and restart the Prelude Server and native `PreludePanel.app` so a
/// rebuilt binary takes effect immediately.
pub fn restart_panel() -> Result<String, String> {
    let _ = crate::panel_app::ensure_built(true)?;
    let _ = crate::server::stop();
    let _ = crate::server::ensure_running()?;
    ensure_link_handler();
    stop_helper();
    refresh_launch_agent()?;
    start_helper()?;
    wait_for_native_hotkey()?;
    Ok("prelude server and native panel restarted".into())
}

fn write_hotkey(hotkey: Hotkey) -> Result<String, String> {
    let mut config = configured()?;
    if let Some(owner) = known_conflict(&hotkey) {
        return Err(format!(
            "{} is already configured for {owner}; change it there or choose another chord",
            hotkey.canonical()
        ));
    }
    if config.hotkey == hotkey {
        return Ok(format!("global hotkey already uses {}", hotkey.canonical()));
    }
    let old = std::fs::read(config_path()).ok();
    config.hotkey = hotkey.clone();
    write_config(&config)?;
    if !launch_agent_path().is_file() {
        return Ok(format!(
            "global hotkey: {} (install with `prelude global install`)",
            hotkey.canonical()
        ));
    }
    let restore = |bytes: Option<&[u8]>| {
        if let Some(bytes) = bytes {
            let _ = crate::cache::write_atomic(&config_path(), bytes);
            let _ = private_file(&config_path());
        }
        let _ = refresh_launch_agent();
        let _ = start_helper();
    };
    stop_helper();
    if let Err(e) = refresh_launch_agent()
        .and_then(|_| start_helper())
        .and_then(|_| wait_for_native_hotkey())
    {
        restore(old.as_deref());
        return Err(format!("{e}; the previous hotkey was restored"));
    }
    Ok(format!("global hotkey: {}", hotkey.canonical()))
}

#[cfg(unix)]
fn private_file(path: &Path) -> Result<(), String> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
        .map_err(|e| format!("could not protect {}: {e}", path.display()))
}

#[cfg(not(unix))]
fn private_file(_path: &Path) -> Result<(), String> {
    Ok(())
}

fn xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}


/// Start and supervise the hidden panel instance at login.
///
/// Ghostty explicitly requires macOS applications to be launched through
/// Launch Services, not by executing `Contents/MacOS/ghostty` directly.
/// `open -W` remains alive until that exact new application instance exits, so
/// launchd still has a real process to supervise and can replace the hidden
/// quick-terminal owner after a crash or Quit.
#[cfg(test)]
fn launch_agent(app: &Path, config: &Path, stdout: &Path, stderr: &Path) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key><array><string>/usr/bin/open</string><string>-W</string><string>-n</string><string>-a</string><string>{app}</string><string>--args</string><string>--config-file={config}</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>ThrottleInterval</key><integer>3</integer>
  <key>StandardOutPath</key><string>{stdout}</string>
  <key>StandardErrorPath</key><string>{stderr}</string>
</dict></plist>
"#,
        app = xml(&app.to_string_lossy()),
        config = xml(&config.to_string_lossy()),
        stdout = xml(&stdout.to_string_lossy()),
        stderr = xml(&stderr.to_string_lossy()),
    )
}

/// Upgrade an installed login agent in place. This lets `prelude global start`
/// repair integrations from both the old non-waiting `open` job and the direct
/// executable design instead of making an upgrader know to repeat `install`.
/// LaunchAgent plist supervising the native `PreludePanel.app` thin client.
/// Zero Ghostty dependency, zero Accessibility permission required.
fn native_launch_agent(
    panel_bin: &Path,
    socket: &Path,
    prelude_bin: &Path,
    hotkey: &str,
    status_log: &Path,
    stdout: &Path,
    stderr: &Path,
) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
  <key>Label</key><string>{LABEL}</string>
  <key>ProgramArguments</key><array><string>{panel_bin}</string><string>--socket</string><string>{socket}</string><string>--prelude</string><string>{prelude_bin}</string><string>--hotkey</string><string>{hotkey}</string><string>--status-log</string><string>{status_log}</string></array>
  <key>RunAtLoad</key><true/>
  <key>KeepAlive</key><true/>
  <key>ProcessType</key><string>Interactive</string>
  <key>LimitLoadToSessionType</key><string>Aqua</string>
  <key>ThrottleInterval</key><integer>2</integer>
  <key>StandardOutPath</key><string>{stdout}</string>
  <key>StandardErrorPath</key><string>{stderr}</string>
</dict></plist>
"#,
        panel_bin = xml(&panel_bin.to_string_lossy()),
        socket = xml(&socket.to_string_lossy()),
        prelude_bin = xml(&prelude_bin.to_string_lossy()),
        hotkey = xml(hotkey),
        status_log = xml(&status_log.to_string_lossy()),
        stdout = xml(&stdout.to_string_lossy()),
        stderr = xml(&stderr.to_string_lossy()),
    )
}

fn native_panel_pids() -> Vec<u32> {
    crate::exec::run(&["/usr/bin/pgrep", "-a", "-x", "PreludePanel"], Duration::from_secs(2))
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

fn native_panel_running() -> bool {
    !native_panel_pids().is_empty()
}

fn signal_native_panel_show() {
    #[cfg(target_os = "macos")]
    const SIGUSR1: i32 = 30;
    #[cfg(not(target_os = "macos"))]
    const SIGUSR1: i32 = 10;
    unsafe extern "C" {
        unsafe fn kill(pid: i32, signal: i32) -> i32;
    }
    for pid in native_panel_pids() {
        unsafe {
            let _ = kill(pid as i32, SIGUSR1);
        }
    }
}

fn native_hotkey_ready(expected: &str) -> bool {
    std::fs::read_to_string(crate::panel_app::status_log_path())
        .ok()
        .is_some_and(|s| s.trim().starts_with(&format!("ready {expected}")))
}

fn wait_for_native_hotkey() -> Result<(), String> {
    let cfg = configured()?;
    let expected = cfg.hotkey.canonical();
    for _ in 0..30 {
        if native_hotkey_ready(&expected) {
            return Ok(());
        }
        if let Ok(s) = std::fs::read_to_string(crate::panel_app::status_log_path()) {
            if s.trim().starts_with("conflict ") {
                return Err(format!(
                    "could not register global hotkey {expected} (another app may own it)"
                ));
            }
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    Ok(())
}

/// Upgrade an installed login agent in place to supervise native `PreludePanel.app`.
fn refresh_launch_agent() -> Result<(), String> {
    let path = launch_agent_path();
    let panel_bin = crate::panel_app::ensure_built(false)?;
    let prelude_bin = std::env::current_exe()
        .map_err(|e| format!("could not locate prelude binary: {e}"))?;
    let cfg = configured()?;
    let body = native_launch_agent(
        &panel_bin,
        &crate::server::socket_path(),
        &prelude_bin,
        &cfg.hotkey.canonical(),
        &crate::panel_app::status_log_path(),
        &stdout_path(),
        &stderr_path(),
    );
    if std::fs::read(&path).is_ok_and(|old| old == body.as_bytes()) {
        return Ok(());
    }
    stop_helper();
    crate::cache::write_atomic(&path, body.as_bytes())
        .map_err(|e| format!("could not update {}: {e}", path.display()))?;
    private_file(&path)?;
    let path_s = path.to_string_lossy().into_owned();
    run_visible("/usr/bin/plutil", &["-lint", &path_s])
}

fn run_visible(program: &str, args: &[&str]) -> Result<(), String> {
    let status = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .status()
        .map_err(|e| format!("could not start {program}: {e}"))?;
    if status.success() {
        Ok(())
    } else {
        Err(format!("{program} exited with {status}"))
    }
}

/// A surface made by the quick-terminal action carries Ghostty's explicit
/// marker. An ordinary `open Ghostty` request can be routed to this hidden app
/// after the panel was most recently active, so process identity alone cannot
/// decide which command belongs in the surface.
fn is_quick_terminal(marker: Option<&OsStr>) -> bool {
    marker == Some(OsStr::new("1"))
}

/// `prelude _surface` — route a surface created inside the dedicated Ghostty.
///
/// The quick terminal owns Prelude. Any ordinary window was delivered to the
/// wrong Ghostty instance by Launch Services; replace it with a fresh,
/// default-configured Ghostty application and let this transient surface close.
///
/// **The directory has to be carried across that reroute, and it was not.**
/// This is the path a `Open terminal in containing folder` takes when macOS
/// hands its launch to the panel instead of making a new instance, and the
/// re-launch below asks for no directory at all — so the window arrived in
/// Ghostty's default one. Reported as "it opens a terminal in `~`", which
/// names neither Prelude nor Launch Services and is a different sentence from
/// the "it did nothing" the same path produces when the second launch is
/// coalesced too. Ghostty applied the `--working-directory` it was given to
/// *this* surface, so the directory that was asked for is this process's own
/// cwd, and a tab in an ordinary instance both preserves it and cannot be
/// re-delivered here — `open` is not involved.
///
/// The re-launch stays directory-less on purpose. It runs only when there is
/// no window anywhere to put a tab in, and passing the request on again is how
/// a reroute becomes a loop.
pub fn run_surface() -> i32 {
    if is_quick_terminal(std::env::var_os("GHOSTTY_QUICK_TERMINAL").as_deref()) {
        return crate::panel::run();
    }
    if let Ok(directory) = std::env::current_dir() {
        if open_tab(&directory) {
            return 0;
        }
    }
    let Some(app) = ghostty_app() else {
        eprintln!("prelude: Ghostty is no longer installed");
        return 2;
    };
    match crate::openwith::launch_now(&app.to_string_lossy()) {
        Ok(()) => 0,
        Err(error) => {
            eprintln!("prelude: {error}");
            2
        }
    }
}

/// The panel's Ghostty configuration.
///
/// Every line here is load-bearing, and three were found the hard way.
/// `macos-hidden` is what keeps a launcher out of the Dock and the app
/// switcher — Ghostty documents it for exactly this use. `initial-window`
/// keeps the instance at rest with no window and no shell until the chord is
/// first pressed. And `window-save-state` has to be declined or the instance
/// restores the previous session's windows, so one press arrives with a crowd.
///
/// **Escape is not bound here, and that is the point.** It used to be
/// `unconsumed:escape=toggle_quick_terminal`, which hides the panel *and*
/// passes the key through — unconditionally, at every level. So Escape inside
/// the action panel did perform its "back", and the person never saw it: the
/// whole panel had already gone. One key meant "leave this modal" and "close
/// the launcher" at the same time, and the second always won.
///
/// It was kept because it is a dismissal Prelude cannot wedge — Ghostty
/// performs it whatever the launcher is doing. That argument is sound and it
/// does not need Escape: `global:{chord}` is the same kind of guarantee, an
/// Accessibility event tap that toggles the panel without consulting anything
/// of ours, and `quick-terminal-autohide` closes it when focus moves away.
/// Two Ghostty-level escape hatches remain; what changed is that the third key
/// now carries a product meaning instead of overriding one.
///
/// Escape therefore belongs to Prelude, which is the only party that knows
/// which level you are on: it backs out of a submenu, then the action panel,
/// then the query, and only closes the panel when there is nothing left to
/// back out of. The cost is that toggling away with the chord now leaves the
/// launcher as you left it rather than resetting it behind a hidden panel;
/// the outermost Escape is the explicit way to ask for a clean start.
fn quick_config(exe: &Path, hotkey: &Hotkey, directory: &Path) -> String {
    // Ghostty starts its command through a non-interactive login shell. That
    // shell does not read ~/.zshrc, so it otherwise loses Homebrew's fzf path.
    // Preserve the installer's PATH for the long-lived panel and retain a
    // useful macOS fallback if Prelude is launched from a minimal environment.
    let path = std::env::var("PATH")
        .unwrap_or_else(|_| "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin".into())
        .replace(['\n', '\r'], "");
    format!(
        "# Prelude launcher panel. Written by `prelude global install`.\n\
         # This configures a dedicated, hidden Ghostty instance; it does not\n\
         # affect the Ghostty you work in.\n\
         initial-window = false\n\
         macos-hidden = always\n\
         window-save-state = never\n\
         quick-terminal-position = center\n\
         quick-terminal-size = 62%,58%\n\
         quick-terminal-autohide = true\n\
         quick-terminal-space-behavior = move\n\
         quick-terminal-animation-duration = 0.08\n\
         confirm-close-surface = false\n\
         # An ordinary open request can briefly create a routing surface here.\n\
         # Its successful, immediate exit is intentional and must close cleanly.\n\
         abnormal-command-exit-runtime = 0\n\
         env = PATH={path}\n\
         working-directory = {directory}\n\
         keybind = global:{chord}=toggle_quick_terminal\n\
         # Escape is deliberately *not* bound here. See `quick_config`.\n\
         # fzf knows no modified Enter: the modifier never reaches it, whatever\n\
         # the terminal sends. Translate the object chords to private control codes.\n\
         keybind = ctrl+enter=text:\\x07\n\
         # …and Ctrl+Shift+Enter to private Ctrl+]. Not Ctrl+_ (0x1f), which is\n\
         # the field delimiter every rendered row carries.\n\
         keybind = ctrl+shift+enter=text:\\x1d\n\
         # Ctrl+Option+Enter copies the selected filesystem path.\n\
         keybind = ctrl+alt+enter=text:\\x19\n\
         command = {exe} _surface\n",
        chord = hotkey.canonical(),
        exe = exe.display(),
        directory = directory.display(),
        path = path,
    )
}

fn generated_quick_config() -> Result<String, String> {
    let config = configured()?;
    let exe = std::env::current_exe()
        .map_err(|e| format!("could not find the Prelude binary: {e}"))?;
    Ok(quick_config(&exe, &config.hotkey, &available_directory(&config)))
}

fn write_quick_config_body(destination: &Path, body: &str) -> Result<(), String> {
    crate::cache::write_atomic(destination, body.as_bytes())
        .map_err(|e| format!("could not write {}: {e}", destination.display()))?;
    let path = destination.to_string_lossy().into_owned();
    let ghostty = ghostty_executable()
        .ok_or_else(|| "Ghostty is not installed in /Applications or ~/Applications".to_string())?;
    run_visible(
        &ghostty.to_string_lossy(),
        &["+validate-config", &format!("--config-file={path}")],
    )
    .map_err(|e| format!("Ghostty rejected the generated launcher configuration: {e}"))?;
    Ok(())
}

#[allow(dead_code)]
fn write_quick_config(destination: &Path) -> Result<(), String> {
    write_quick_config_body(destination, &generated_quick_config()?)
}

fn ghostty_config_path() -> PathBuf {
    crate::paths::config()
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("ghostty/config")
}

fn replace_terminal_bindings(text: &str, replacement: Option<&str>) -> Result<String, String> {
    if let Some(start) = text.find(TERMINAL_BINDINGS_START) {
        let tail = &text[start..];
        let end = tail
            .find(TERMINAL_BINDINGS_END)
            .ok_or("the Prelude block in Ghostty's config has no closing marker")?
            + start
            + TERMINAL_BINDINGS_END.len();
        let end = if text.as_bytes().get(end) == Some(&b'\n') { end + 1 } else { end };
        if text[end..].contains(TERMINAL_BINDINGS_START)
            || text[end..].contains(TERMINAL_BINDINGS_END)
        {
            return Err("Ghostty's config contains more than one Prelude key block".into());
        }
        let mut out = String::with_capacity(text.len() + replacement.map(str::len).unwrap_or(0));
        out.push_str(&text[..start]);
        if let Some(block) = replacement {
            out.push_str(block);
        }
        out.push_str(&text[end..]);
        return Ok(out);
    }
    if text.contains(TERMINAL_BINDINGS_END) {
        return Err("the Prelude block in Ghostty's config has no opening marker".into());
    }
    let Some(block) = replacement else { return Ok(text.to_string()) };
    let mut out = text.to_string();
    if !out.is_empty() && !out.ends_with('\n') {
        out.push('\n');
    }
    out.push_str(block);
    Ok(out)
}

fn terminal_config_destination(path: &Path) -> Result<PathBuf, String> {
    let Ok(metadata) = std::fs::symlink_metadata(path) else {
        return Ok(path.to_path_buf());
    };
    if !metadata.file_type().is_symlink() {
        return Ok(path.to_path_buf());
    }
    let target = std::fs::read_link(path)
        .map_err(|e| format!("could not follow {}: {e}", path.display()))?;
    Ok(if target.is_absolute() {
        target
    } else {
        path.parent().unwrap_or_else(|| Path::new(".")).join(target)
    })
}

fn write_terminal_config(path: &Path, text: &str) -> Result<(), String> {
    let destination = terminal_config_destination(path)?;
    let mode = std::fs::metadata(&destination).ok().map(|metadata| {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode()
    });
    crate::cache::write_atomic(&destination, text.as_bytes())
        .map_err(|e| format!("could not update {}: {e}", destination.display()))?;
    if let Some(mode) = mode {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&destination, std::fs::Permissions::from_mode(mode));
    }
    Ok(())
}

fn reload_all_ghostty_configs() {
    let pids = crate::exec::run(&["/usr/bin/pgrep", "-x", "ghostty"], Duration::from_secs(2))
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect::<Vec<u32>>();
    signal_config_reload(pids);
}

fn ensure_terminal_bindings() -> Result<bool, String> {
    let path = ghostty_config_path();
    let _lock = crate::cache::lock_for_write(&path)
        .ok_or("Ghostty's config is busy; try again")?;
    let text = std::fs::read_to_string(&path).unwrap_or_default();
    let updated = replace_terminal_bindings(&text, Some(TERMINAL_BINDINGS))?;
    if updated == text {
        return Ok(false);
    }
    write_terminal_config(&path, &updated)?;
    reload_all_ghostty_configs();
    Ok(true)
}

#[allow(dead_code)]
fn terminal_bindings_installed() -> bool {
    let Ok(text) = std::fs::read_to_string(ghostty_config_path()) else { return false };
    replace_terminal_bindings(&text, Some(TERMINAL_BINDINGS)).is_ok_and(|updated| updated == text)
}

fn remove_terminal_bindings() -> Result<bool, String> {
    let path = ghostty_config_path();
    let _lock = crate::cache::lock_for_write(&path)
        .ok_or("Ghostty's config is busy; try again")?;
    let Ok(text) = std::fs::read_to_string(&path) else { return Ok(false) };
    let updated = replace_terminal_bindings(&text, None)?;
    if updated == text {
        return Ok(false);
    }
    write_terminal_config(&path, &updated)?;
    reload_all_ghostty_configs();
    Ok(true)
}

/// Bring Prelude-owned Ghostty settings forward with the binary that owns
/// them, without replacing the Ghostty process the caller may be running in.
///
/// `prelude update` necessarily begins as the old binary. If that process
/// writes the managed configuration after swapping itself on disk, it writes
/// the old release's bindings — exactly how 0.8.13 acquired its new Ctrl
/// footer beside 0.8.12's old Command bindings. The newly installed binary
/// calls this door after the swap. Panel startup calls it too, so the first
/// release carrying this repair can recover from an older updater that did
/// not know the door existed.
///
/// Ghostty reloads configuration on SIGUSR2. That is safe from inside its
/// quick-terminal process tree, unlike stopping the dedicated instance, and
/// applies a changed keybind before fzf starts reading keys.
pub fn refresh_panel_config_if_changed() -> Result<bool, String> {
    let destination = quick_config_path();
    if !destination.is_file() {
        return Ok(false);
    }
    let terminal_changed = ensure_terminal_bindings()?;
    // Not part of `terminal_changed`: a handler appearing is not a Ghostty
    // configuration change and needs no reload.
    ensure_link_handler();
    let body = generated_quick_config()?;
    if std::fs::read(&destination).ok().as_deref() == Some(body.as_bytes()) {
        return Ok(terminal_changed);
    }
    write_quick_config_body(&destination, &body)?;
    reload_quick_config();
    Ok(true)
}

fn reload_quick_config() {
    signal_config_reload(instance_pids());
}

fn signal_config_reload(pids: Vec<u32>) {
    #[cfg(target_os = "macos")]
    const SIGUSR2: i32 = 31;
    #[cfg(not(target_os = "macos"))]
    const SIGUSR2: i32 = 12;
    unsafe extern "C" {
        unsafe fn kill(pid: i32, signal: i32) -> i32;
    }
    for pid in pids {
        unsafe {
            let _ = kill(pid as i32, SIGUSR2);
        }
    }
}

#[allow(dead_code)]
fn rollback_install(destination: &Path, backup: &Path, agent: &Path, old_agent: Option<&[u8]>) {
    stop_helper();
    let _ = std::fs::remove_file(destination);
    if backup.exists() {
        let _ = std::fs::rename(backup, destination);
    }
    match old_agent {
        Some(bytes) => {
            let _ = crate::cache::write_atomic(agent, bytes);
            let _ = private_file(agent);
            let _ = start_helper();
        }
        None => {
            let _ = std::fs::remove_file(agent);
        }
    }
}

fn domain() -> String {
    format!("gui/{}", unsafe { libc_getuid() })
}

#[cfg(unix)]
unsafe fn libc_getuid() -> u32 {
    unsafe extern "C" {
        safe fn getuid() -> u32;
    }
    getuid()
}

#[cfg(not(unix))]
unsafe fn libc_getuid() -> u32 {
    0
}


fn launchctl(args: &[&str]) -> bool {
    Command::new("/bin/launchctl")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}



/// The dedicated Ghostty pids. One is healthy; two means two event taps
/// fighting over the same chord.
///
/// `-a` is load-bearing and easy to leave out. `pgrep` excludes the calling
/// process **and all of its ancestors** unless asked not to — and the panel is
/// the ancestor of everything Prelude runs inside it, so without the flag this
/// answers "no panel" from the one place that is certainly wrong. It reads as
/// correct for as long as nobody asks from in there, which is most of the time
/// and none of the times that matter: `open_tab` subtracts this list to decide
/// which Ghostty may be handed a tab, and an unnamed panel is a tab opened in
/// the hidden launcher.
fn instance_pids() -> Vec<u32> {
    let marker = format!("config-file={}", quick_config_path().display());
    crate::exec::run(&["/usr/bin/pgrep", "-a", "-f", &marker], Duration::from_secs(2))
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect()
}

fn instances() -> usize {
    instance_pids().len()
}

fn running() -> bool {
    instances() > 0
}

fn service_target() -> String {
    format!("{}/{}", domain(), LABEL)
}

fn service_loaded() -> bool {
    launchctl(&["print", &service_target()])
}

/// Stop both launchd supervision and any process left from an older installer.
/// Booting the job out first is load-bearing now that KeepAlive is true: a
/// plain kill would immediately create the process we were trying to remove.
fn stop_helper() {
    let target = service_target();
    let agent = launch_agent_path().to_string_lossy().into_owned();
    let domain = domain();
    let _ = launchctl(&["bootout", &target]);
    let _ = launchctl(&["bootout", &domain, &agent]);

    // Stop native PreludePanel and any legacy hidden Ghostty panel instance.
    let _ = crate::exec::run(&["/usr/bin/pkill", "-x", "PreludePanel"], Duration::from_secs(2));
    let marker = format!("config-file={}", quick_config_path().display());
    let _ = crate::exec::run(&["/usr/bin/pkill", "-f", &marker], Duration::from_secs(2));
    for _ in 0..20 {
        if !native_panel_running() && !running() {
            return;
        }
        std::thread::sleep(Duration::from_millis(80));
    }
}

/// One supervised panel, or none. Anything else is a chord with two owners.
#[allow(dead_code)]
fn enforce_single_instance() -> Result<(), String> {
    if instances() <= 1 && service_loaded() {
        return Ok(());
    }
    stop_helper();
    start_helper()
}

#[allow(dead_code)]
fn wait_until_running() -> bool {
    for _ in 0..40 {
        if instances() == 1 {
            return true;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    false
}

#[allow(dead_code)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum EventTapState {
    Ready,
    PermissionDenied,
    Pending,
}

#[allow(dead_code)]
fn event_tap_state_from_log(log: &str) -> EventTapState {
    let ready = log.rfind("global event tap enabled for global keybinds");
    let denied = log
        .rfind("creating global event tap failed, missing permissions?")
        .into_iter()
        .chain(log.rfind("invalidating event tap mach port"))
        .max();
    match (ready, denied) {
        (Some(ready), Some(denied)) if ready > denied => EventTapState::Ready,
        (Some(_), Some(_)) | (None, Some(_)) => EventTapState::PermissionDenied,
        (Some(_), None) => EventTapState::Ready,
        (None, None) => EventTapState::Pending,
    }
}

/// Ghostty's process existing is not proof that a global key works. Global
/// keybinds use an accessibility event tap, and Ghostty reports the actual
/// registration result to the unified log. This is explicit setup/status work,
/// never part of gather.
#[allow(dead_code)]
fn event_tap_state() -> EventTapState {
    let Some(pid) = instance_pids().into_iter().next() else {
        return EventTapState::Pending;
    };
    let cached = std::fs::read_to_string(event_tap_path())
        .ok()
        .and_then(|line| {
            let (saved_pid, state) = line.trim().split_once(' ')?;
            (saved_pid.parse::<u32>().ok()? == pid).then_some(match state {
                "ready" => EventTapState::Ready,
                "denied" => EventTapState::PermissionDenied,
                _ => EventTapState::Pending,
            })
        });
    let predicate = format!(
        "processID == {pid} AND subsystem == \"com.mitchellh.ghostty\" AND category == \"GlobalEventTap\""
    );
    let log = crate::exec::run(
        &[
            "/usr/bin/log",
            "show",
            "--info",
            "--last",
            "7d",
            "--style",
            "compact",
            "--predicate",
            &predicate,
        ],
        Duration::from_secs(4),
    );
    let state = event_tap_state_from_log(&log);
    if state == EventTapState::Pending {
        // Unified logs eventually age out. A record is valid only for this
        // exact live pid; a launchd restart forces a fresh observation.
        return cached.unwrap_or(EventTapState::Pending);
    }
    let word = if state == EventTapState::Ready {
        "ready"
    } else {
        "denied"
    };
    let path = event_tap_path();
    if crate::cache::write_atomic(&path, format!("{pid} {word}\n").as_bytes()).is_ok() {
        let _ = private_file(&path);
    }
    state
}

#[allow(dead_code)]
fn wait_for_event_tap() -> EventTapState {
    let started = Instant::now();
    loop {
        let state = event_tap_state();
        if state != EventTapState::Pending || started.elapsed() >= Duration::from_secs(8) {
            return state;
        }
        std::thread::sleep(Duration::from_millis(750));
    }
}

/// macOS does not let an installer grant Accessibility on a person's behalf.
/// Make the one unavoidable click part of setup, then restart and verify the
/// *actual* event tap instead of printing success because a process exists.
#[allow(dead_code)]
fn ensure_global_key_ready() -> Result<(), String> {
    if wait_for_event_tap() == EventTapState::Ready {
        return Ok(());
    }
    let instruction = "enable Ghostty in System Settings → Privacy & Security → Accessibility";
    if !std::io::stdin().is_terminal() {
        return Err(format!(
            "the panel is installed, but macOS has not enabled its global shortcut; {instruction}, then run `prelude global start`"
        ));
    }

    let _ = run_visible(
        "/usr/bin/open",
        &["x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"],
    );
    eprintln!("\nOne macOS permission is needed for the global shortcut.");
    eprintln!("  1. Turn on Ghostty in Accessibility.");
    eprintln!("  2. Return here and press Enter.\n");
    eprint!("Press Enter after Ghostty is enabled… ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::stdin()
        .read_line(&mut answer)
        .map_err(|e| format!("could not read the permission confirmation: {e}"))?;

    stop_helper();
    start_helper()?;
    if wait_for_event_tap() == EventTapState::Ready {
        Ok(())
    } else {
        Err(format!(
            "Ghostty still cannot register the global shortcut; {instruction}, then run `prelude global start`"
        ))
    }
}


/// Should this machine build a `prelude://` handler right now?
///
/// Pure so the two ways of getting it wrong stay pinned. Rebuilding one that
/// exists would run `osacompile` and `lsregister` on every `global start`, for
/// a bundle that is already correct — an update swaps the binary at the same
/// path, so a handler that exists still points at the right place. And
/// building one for a machine with no panel would register a URL scheme on
/// behalf of somebody who never asked for the launcher.
fn link_handler_wanted(panel_installed: bool, handler_present: bool) -> bool {
    panel_installed && !handler_present
}

/// Generate the handler if an existing installation has none.
///
/// `install` always regenerates; this is for the paths an installation that is
/// *already there* goes through. Without it the scheme ships and is invisible
/// to everybody who already had Prelude: `update` swaps the binary and then
/// asks the new one to regenerate Ghostty's config and restart the panel, and
/// none of that would ever create the bundle. The feature would work only for
/// people installing for the first time.
///
/// Degrades to nothing. A panel that starts without a URL scheme is better
/// than one that refuses to start over it.
fn ensure_link_handler() {
    if link_handler_wanted(quick_config_path().is_file(), crate::link::installed()) {
        let _ = crate::link::install();
    }
}

fn start_current() -> Result<(), String> {
    let _ = crate::panel_app::ensure_built(false)?;
    let _ = crate::server::ensure_running()?;
    ensure_link_handler();
    refresh_launch_agent()?;
    start_helper()?;
    wait_for_native_hotkey()
}

fn start_helper() -> Result<(), String> {
    if !launch_agent_path().is_file() {
        return Err("the launcher login agent is missing; run `prelude global install`".into());
    }
    let config = configured()?;
    if let Some(owner) = known_conflict(&config.hotkey) {
        return Err(format!(
            "{} is already configured for {owner}; change it there or choose another Prelude chord",
            config.hotkey.canonical()
        ));
    }
    let _ = std::fs::remove_file(crate::panel_app::status_log_path());

    match (native_panel_pids().len(), service_loaded()) {
        (1, true) => return Ok(()),
        (0, true) => {
            let target = service_target();
            let _ = launchctl(&["kickstart", "-k", &target]);
        }
        _ => {
            stop_helper();
            let domain = domain();
            let agent = launch_agent_path().to_string_lossy().into_owned();
            if !launchctl(&["bootstrap", &domain, &agent]) && !service_loaded() {
                return Err(format!(
                    "could not load the launcher login agent; inspect {}",
                    stderr_path().display()
                ));
            }
        }
    }

    for _ in 0..30 {
        if native_panel_running() {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(80));
    }
    Err(format!(
        "the native launcher panel did not stay up; inspect {}",
        stderr_path().display()
    ))
}

fn install() -> Result<String, String> {
    if !cfg!(target_os = "macos") {
        return Err("the launcher panel is available on macOS only".into());
    }

    let mut config = configured()?;
    if let Some(owner) = known_conflict(&config.hotkey) {
        let fallback = Hotkey::parse(DEFAULT_HOTKEY).expect("default hotkey");
        if config.hotkey.canonical() == LEGACY_DEFAULT_HOTKEY
            && known_conflict(&fallback).is_none()
        {
            config.hotkey = fallback;
        } else {
            return Err(format!(
                "{} is already configured for {}; change it there or choose another chord with `prelude global hotkey HOTKEY`",
                config.hotkey.canonical(), owner
            ));
        }
    }
    write_config(&config)?;
    std::fs::create_dir_all(crate::paths::cache())
        .map_err(|e| format!("could not create the Prelude cache: {e}"))?;
    for log in [stdout_path(), stderr_path()] {
        if !log.exists() {
            std::fs::write(&log, [])
                .map_err(|e| format!("could not create {}: {e}", log.display()))?;
        }
        private_file(&log)?;
    }

    // 1. Build the native Ghostty-free PreludePanel.app thin client.
    let panel_bin = crate::panel_app::ensure_built(true)?;
    // 2. Start the persistent Rex-style Prelude Server daemon.
    let _ = crate::server::ensure_running()?;
    // 3. Clean up any legacy hidden Ghostty panel & managed Ghostty keyblock.
    stop_helper();
    let _ = remove_terminal_bindings();
    let _ = std::fs::remove_file(quick_config_path());

    // 4. Install LaunchAgent supervising PreludePanel.app directly.
    let prelude_bin = std::env::current_exe()
        .map_err(|e| format!("could not locate prelude binary: {e}"))?;
    let agent = launch_agent_path();
    let new_agent = native_launch_agent(
        &panel_bin,
        &crate::server::socket_path(),
        &prelude_bin,
        &config.hotkey.canonical(),
        &crate::panel_app::status_log_path(),
        &stdout_path(),
        &stderr_path(),
    );
    crate::cache::write_atomic(&agent, new_agent.as_bytes())
        .map_err(|e| format!("could not write {}: {e}", agent.display()))?;
    private_file(&agent)?;
    let agent_s = agent.to_string_lossy().into_owned();
    run_visible("/usr/bin/plutil", &["-lint", &agent_s])?;

    start_helper()?;
    wait_for_native_hotkey()?;

    let link = match crate::link::install() {
        Ok(message) => message,
        Err(error) => format!("prelude:// links unavailable: {error}"),
    };

    let mut result = format!(
        "installed {}\nserver: running on {}\nhotkey: {} (native Carbon — no Accessibility permission required)\nlauncher stands in: {}\n{link}\n",
        crate::panel_app::app_bundle().display(),
        crate::server::socket_path().display(),
        config.hotkey.canonical(),
        effective_directory(&config).display(),
    );
    result.push_str(
        "Press the chord anywhere to open Prelude instantly (no Ghostty required). Press Escape to dismiss.\n",
    );
    if !zsh_widget_available() {
        result.push_str(
            "Optional Ctrl+R integration: add `eval \"$(prelude init zsh)\"` to ~/.zshrc.",
        );
    }
    Ok(result)
}

fn uninstall(reset: bool) -> Result<String, String> {
    stop_helper();
    let _ = crate::server::stop();
    let _ = remove_terminal_bindings();
    let agent = launch_agent_path();
    if agent.exists() {
        let _ = launchctl(&["bootout", &domain(), &agent.to_string_lossy()]);
        std::fs::remove_file(&agent)
            .map_err(|e| format!("could not remove {}: {e}", agent.display()))?;
    }
    let panel_bundle = crate::panel_app::app_bundle();
    if panel_bundle.exists() {
        let _ = std::fs::remove_dir_all(&panel_bundle);
    }
    let quick = quick_config_path();
    if quick.exists() {
        let _ = std::fs::remove_file(&quick);
    }
    crate::link::uninstall()?;
    if reset {
        for path in [
            config_path(),
            stdout_path(),
            stderr_path(),
            event_tap_path(),
            crate::panel_app::status_log_path(),
        ] {
            if path.exists() {
                let _ = std::fs::remove_file(&path);
            }
        }
    }
    Ok(if reset {
        "removed PreludePanel.app, prelude server, prelude:// links and Prelude-owned preferences"
            .into()
    } else {
        "removed PreludePanel.app, prelude server and prelude:// links; preferences retained"
            .into()
    })
}


fn zsh_widget_available() -> bool {
    let out = crate::exec::run(
        &["/bin/zsh", "-ilc", "whence -w _prelude_widget 2>/dev/null"],
        Duration::from_secs(3),
    );
    out.lines()
        .any(|line| line.trim() == "_prelude_widget: function")
}

const COCOA_SHIFT: u32 = 1 << 17;
const COCOA_CONTROL: u32 = 1 << 18;
const COCOA_OPTION: u32 = 1 << 19;
const COCOA_COMMAND: u32 = 1 << 20;
const COCOA_MODIFIERS: u32 = COCOA_SHIFT | COCOA_CONTROL | COCOA_OPTION | COCOA_COMMAND;

/// macOS writes a symbolic hotkey into its table only once it stops matching
/// the default, so an id that is absent is at its default and still live —
/// reading the table alone under-reports, and reading only Spotlight's id
/// under-reported further. These are the defaults a launcher chord actually
/// collides with. A recorded entry always wins over the default for its own id,
/// including when what it records is that the person turned it off.
const SYSTEM_DEFAULTS: &[(&str, u32, u32)] = &[
    ("60", 49, COCOA_CONTROL),
    ("61", 49, COCOA_CONTROL | COCOA_OPTION),
    ("64", 49, COCOA_COMMAND),
    ("65", 49, COCOA_COMMAND | COCOA_OPTION),
];

/// What macOS's Keyboard settings call the shortcut. Only the handful worth
/// naming are named; the rest are reported by id rather than guessed at.
fn symbolic_name(id: &str) -> String {
    match id {
        "60" => "the macOS previous-input-source shortcut".into(),
        "61" => "the macOS next-input-source shortcut".into(),
        "64" => "Spotlight".into(),
        "65" => "the Spotlight file search window".into(),
        other => format!("a macOS keyboard shortcut (id {other})"),
    }
}

fn system_owns(hotkey: &Hotkey, recorded: Option<&serde_json::Value>) -> Option<String> {
    let mut seen: Vec<&str> = Vec::new();
    let entries = recorded
        .and_then(|v| v.get("AppleSymbolicHotKeys"))
        .and_then(serde_json::Value::as_object);
    for (id, entry) in entries.into_iter().flatten() {
        seen.push(id);
        if !entry
            .get("enabled")
            .and_then(serde_json::Value::as_bool)
            .unwrap_or(true)
        {
            continue;
        }
        let Some(parameters) = entry
            .get("value")
            .and_then(|value| value.get("parameters"))
            .and_then(serde_json::Value::as_array)
        else {
            continue;
        };
        let field = |i: usize| {
            parameters
                .get(i)
                .and_then(serde_json::Value::as_i64)
                .and_then(|v| u32::try_from(v).ok())
        };
        if field(1) == Some(hotkey.key_code)
            && field(2).is_some_and(|mask| mask & COCOA_MODIFIERS == hotkey.cocoa_mask())
        {
            return Some(symbolic_name(id));
        }
    }
    SYSTEM_DEFAULTS
        .iter()
        .find(|(id, code, mask)| {
            !seen.contains(id) && *code == hotkey.key_code && *mask == hotkey.cocoa_mask()
        })
        .map(|(id, ..)| symbolic_name(id))
}

fn symbolic_hotkeys() -> Option<serde_json::Value> {
    let plist = crate::paths::home().join("Library/Preferences/com.apple.symbolichotkeys.plist");
    let plist = plist.to_string_lossy();
    let out = crate::exec::run(
        &["/usr/bin/plutil", "-convert", "json", "-o", "-", &plist],
        Duration::from_secs(2),
    );
    serde_json::from_str(&out).ok()
}

fn raycast_owns(hotkey: &Hotkey) -> Option<bool> {
    let plist = crate::paths::home().join("Library/Preferences/com.raycast.macos.plist");
    if !plist.exists() {
        return Some(false);
    }
    let plist = plist.to_string_lossy();
    let out = crate::exec::run(
        &[
            "/usr/bin/plutil",
            "-extract",
            "raycastGlobalHotkey",
            "raw",
            &plist,
        ],
        Duration::from_secs(2),
    );
    if out.trim().is_empty() {
        None
    } else {
        Some(hotkey.matches_raycast(out.trim()))
    }
}

/// Who holds the chord, and whether every source could be consulted. macOS
/// exposes no registry of the applications that merely watch a key, so a
/// complete check still only means no *known* owner — the Carbon reservation
/// in the helper is the generic backstop.
struct OwnerCheck {
    owner: Option<String>,
    complete: bool,
}

fn hotkey_owner(hotkey: &Hotkey) -> OwnerCheck {
    let recorded = symbolic_hotkeys();
    let raycast = raycast_owns(hotkey);
    OwnerCheck {
        owner: system_owns(hotkey, recorded.as_ref())
            .or_else(|| (raycast == Some(true)).then(|| "Raycast".to_string())),
        complete: recorded.is_some() && raycast.is_some(),
    }
}

fn known_conflict(hotkey: &Hotkey) -> Option<String> {
    hotkey_owner(hotkey).owner
}








pub fn status() -> GlobalStatus {
    let parsed = configured();
    let selected_hotkey = parsed
        .as_ref()
        .map(|config| config.hotkey.canonical())
        .unwrap_or_else(|e| format!("invalid: {e}"));
    let directory = parsed
        .as_ref()
        .map(effective_directory)
        .unwrap_or_else(|_| crate::paths::home());
    let hotkey = parsed
        .map(|config| config.hotkey)
        .unwrap_or_else(|_| GlobalConfig::default().hotkey);
    let owner = hotkey_owner(&hotkey);
    let panel_running = native_panel_running();
    let installed = crate::panel_app::executable().is_file();
    let server_running = crate::server::is_running();
    let registered = panel_running && native_hotkey_ready(&hotkey.canonical()) && owner.owner.is_none();
    GlobalStatus {
        schema: 8,
        backend: "native-panel",
        server_running,
        app_installed: installed,
        launch_agent_installed: launch_agent_path().is_file(),
        helper_supervised: service_loaded(),
        helper_running: panel_running,
        accessibility_granted: Some(true),
        hotkey_registered: registered,
        selected_hotkey,
        hotkey_owner: owner.owner,
        owner_checks_complete: owner.complete,
        launch_directory: directory.to_string_lossy().into_owned(),
        launch_directory_exists: directory.is_dir(),
        ghostty_available: Some(ghostty_app().is_some()),
        terminal_bindings_installed: true,
        zsh_widget_available: zsh_widget_available(),
        last_event: None,
    }
}

fn print_status(json: bool) -> i32 {
    let s = status();
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&s).unwrap_or_else(|_| "{}".into())
        );
    } else {
        println!("Prelude launcher (Rex-style client–server · native macOS panel)\n");
        line(
            "prelude server",
            s.server_running,
            if s.server_running {
                "hot in-memory daemon listening on server.sock"
            } else {
                "stopped · run: prelude server start"
            },
        );
        line(
            "native panel app",
            s.app_installed,
            &crate::panel_app::app_bundle().to_string_lossy(),
        );
        line(
            "login agent",
            s.launch_agent_installed && s.helper_supervised,
            if s.helper_supervised {
                "loaded; launchd keeps PreludePanel.app alive"
            } else {
                "not loaded; run: prelude global start"
            },
        );
        line(
            "panel running",
            s.helper_running,
            if s.helper_running {
                "native PreludePanel.app up (no Ghostty required)"
            } else {
                "run: prelude global start"
            },
        );
        line(
            "prelude:// links",
            crate::link::installed(),
            if crate::link::installed() {
                "bind a chord to prelude://run?alias=NAME in any hotkey tool"
            } else {
                "not installed; run: prelude global install"
            },
        );
        line(
            &format!("{} registered", s.selected_hotkey),
            s.hotkey_registered,
            if s.hotkey_registered {
                "verified ready (Carbon hotkey · no Accessibility required)"
            } else if s.hotkey_owner.is_some() {
                "another shortcut owns this chord"
            } else {
                "run: prelude global start"
            },
        );
        line(
            "zsh widget",
            s.zsh_widget_available,
            if s.zsh_widget_available {
                "Ctrl+R integration loaded"
            } else {
                "optional for Ctrl+R; the global panel does not need it"
            },
        );
        println!(
            "  {} launcher stands in  {}{}",
            if s.launch_directory_exists { "✓" } else { "✗" },
            s.launch_directory,
            if s.launch_directory_exists {
                String::new()
            } else {
                format!(" (missing; falls back to {})", crate::paths::home().display())
            }
        );
        println!(
            "  {} conflicts  {}",
            if s.hotkey_owner.is_some() { "✗" } else { "✓" },
            match (&s.hotkey_owner, s.owner_checks_complete) {
                (Some(owner), _) => format!("{owner} owns this chord"),
                (None, true) => "no known owner".into(),
                (None, false) =>
                    "no known owner, but some owner records could not be read".to_string(),
            }
        );
    }
    if s.app_installed
        && s.launch_agent_installed
        && s.helper_supervised
        && s.helper_running
        && s.server_running
        && s.hotkey_registered
        && s.hotkey_owner.is_none()
    {
        0
    } else {
        1
    }
}

fn line(label: &str, good: bool, detail: &str) {
    println!("  {} {label}  {detail}", if good { "✓" } else { "✗" });
}

/// `prelude global open` ensures the server and panel are up and reveals the
/// native floating panel immediately.
fn open_once() -> Result<(), String> {
    if !native_panel_running() {
        start_current()?;
    }
    signal_native_panel_show();
    println!("launcher panel opened");
    Ok(())
}

pub fn dispatch(args: &[&str]) -> i32 {
    let result = match args {
        ["install"] => install().map(|s| println!("{s}")),
        ["uninstall"] => uninstall(false).map(|s| println!("{s}")),
        ["uninstall", "--reset"] => uninstall(true).map(|s| println!("{s}")),
        ["start"] => start_current().map(|_| println!("Prelude global hotkey started")),
        ["stop"] => {
            stop_helper();
            println!("Prelude global hotkey stopped");
            Ok(())
        }
        ["status"] => return print_status(false),
        ["status", "--json"] => return print_status(true),
        ["open"] => open_once(),
        ["hotkey"] => configured().map(|config| println!("{}", config.hotkey.canonical())),
        ["hotkey", value] => Hotkey::parse(value).and_then(write_hotkey).map(|message| println!("{message}")),
        ["directory"] => {
            configured().map(|config| println!("{}", effective_directory(&config).display()))
        }
        ["directory", "--default"] => clear_directory().map(|message| println!("{message}")),
        ["directory", value] => write_directory(value).map(|message| println!("{message}")),
        // `backend` chose which terminal a handed-over command opened in.
        // Nothing opens now, so it is gone rather than accepted and ignored.
        ["backend", ..] => Err(
            "there is no terminal backend any more: the panel copies what it hands over, \
             and opens nothing"
                .into(),
        ),
        _ => Err(
            "usage: prelude global install|uninstall|start|stop|status|open|hotkey [CHORD]|directory [PATH|--default]"
                .into(),
        ),
    };
    match result {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("prelude: {e}");
            1
        }
    }
}

#[cfg(test)]
mod tests {
    /// The two ways of getting the upgrade path wrong, and they pull opposite
    /// ways: rebuild too eagerly and every `global start` pays `osacompile`
    /// and `lsregister` for a bundle that was already right; guard too hard
    /// and the scheme ships invisible to everybody who already had Prelude,
    /// because `update` regenerates Ghostty's config and restarts the panel
    /// and never once creates it.
    #[test]
    fn a_link_handler_is_built_for_an_existing_panel_and_only_when_missing() {
        assert!(link_handler_wanted(true, false), "an existing panel with no handler gets one");
        assert!(!link_handler_wanted(true, true), "one that is there is not rebuilt");
        assert!(!link_handler_wanted(false, false), "no panel means no URL scheme");
        assert!(!link_handler_wanted(false, true));
    }

    /// The panel is the one instance a tab must never be put in: it has no
    /// window, its surfaces run `_surface` rather than a shell, and it is
    /// hidden — so a tab delivered there is a terminal the person cannot see,
    /// which is the failure `open_directory` exists to end rather than move.
    #[test]
    fn a_tab_is_never_offered_to_the_panel() {
        let pgrep = "92202\n32859\n33251\n";
        assert_eq!(ordinary_pids(pgrep, &[92202]), vec![32859, 33251]);
        // Two panels is the state `instances()` calls unhealthy. It must still
        // subtract both rather than only the first.
        assert_eq!(ordinary_pids(pgrep, &[92202, 33251]), vec![32859]);
        // Nothing but the panel is running: no tab, and the caller falls back
        // to making an instance rather than being told a tab was opened.
        assert!(ordinary_pids("92202\n", &[92202]).is_empty());
        // A panel that is not running takes nothing away.
        assert_eq!(ordinary_pids(pgrep, &[]), vec![92202, 32859, 33251]);
        // `pgrep` prints nothing at all when it matches nothing, and its exit
        // status is dropped by `exec::run`.
        assert!(ordinary_pids("", &[92202]).is_empty());
        assert!(ordinary_pids("\n \n", &[]).is_empty());
    }

    /// Every code the script sends is four bytes, and a typo in one is a
    /// silently unhandled event rather than a compile error.
    #[test]
    fn the_tab_script_names_ghosttys_own_four_character_codes() {
        for code in ["Ghst", "NTab", "NWin", "AcWn", "GNtW", "GNtS", "GNwS", "GScD", "GScf", "Gwnd"] {
            assert!(NEW_TAB_JS.contains(&format!("'{code}'")), "{code}");
        }
        // The path arrives as `argv`, never spliced into the source: a folder
        // may hold a quotation mark or a newline, and `bus::post` is already
        // the standing reminder of what the second of those costs.
        assert!(NEW_TAB_JS.contains("function run(argv)"));
        // `-e` takes one argument. A raw string that ends up holding the
        // delimiter would be a runtime syntax error in another language.
        assert!(!NEW_TAB_JS.contains("\"#"));
    }

    use super::*;

    fn temp(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "prelude-global-{name}-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ))
    }

    #[test]
    fn a_fresh_install_uses_a_chord_a_stock_mac_does_not_own() {
        assert_eq!(GlobalConfig::default().hotkey.canonical(), "cmd+shift+space");
        let path = temp("fresh-default");
        let config = config_from(&path).unwrap();
        assert_eq!(config.hotkey.canonical(), "cmd+shift+space");
    }

    #[test]
    fn config_canonicalizes_hotkeys_and_ignores_a_retired_backend() {
        let path = temp("hotkey");
        std::fs::write(
            &path,
            "backend = \"ghostty\"\nhotkey = \"Shift+Command+K\"\n",
        )
        .unwrap();
        // A `backend` left by an older build must not make the config
        // unreadable, and must not be honoured either: nothing opens a
        // terminal any more, so there is nothing for it to select.
        let config = config_from(&path).unwrap();
        assert_eq!(config.hotkey.canonical(), "cmd+shift+k");
        assert!(!config_body(&config).contains("backend"));
        for bad in ["space", "cmd", "cmd+f1", "cmd+space+q", "cmd+cmd+q"] {
            std::fs::write(&path, format!("hotkey = \"{bad}\"\n")).unwrap();
            assert!(config_from(&path).is_err(), "{bad}");
        }
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn the_panel_directory_is_optional_absolute_and_safe() {
        let home = crate::paths::home();
        assert_eq!(parse_directory("~/").unwrap(), home);
        assert_eq!(parse_directory("/tmp").unwrap(), PathBuf::from("/tmp"));
        for bad in ["relative/path", "", "~notauser/x"] {
            assert!(parse_directory(bad).is_err(), "{bad}");
        }
        // The directory is interpolated into a generated Ghostty config, so
        // one rule refuses every character that would need escaping there.
        for bad in ["/tmp/a\"b", "/tmp/a'b", "/tmp/a`b", "/tmp/a$b", "/tmp/a\nb"] {
            assert!(parse_directory(bad).is_err(), "{bad}");
        }

        // Unset means $HOME, and stays out of the file so no personal path is
        // written until somebody asks for one.
        let path = temp("directory");
        std::fs::write(&path, "hotkey = \"cmd+space\"\n").unwrap();
        let config = config_from(&path).unwrap();
        assert_eq!(config.directory, None);
        assert_eq!(effective_directory(&config), home);

        std::fs::write(&path, "hotkey = \"cmd+space\"\ndirectory = \"/tmp\"\n").unwrap();
        let config = config_from(&path).unwrap();
        assert_eq!(effective_directory(&config), PathBuf::from("/tmp"));
        assert_eq!(available_directory(&config), PathBuf::from("/tmp"));
        assert!(!config_body(&config).contains("directory = \"\""));
        assert!(config_body(&config).contains("directory = \"/tmp\""));

        std::fs::write(&path, "directory = \"nope\"\n").unwrap();
        assert!(config_from(&path).unwrap_err().contains("absolute"));
        let missing_path = temp("missing-directory");
        let _ = std::fs::remove_dir_all(&missing_path);
        let missing = GlobalConfig {
            directory: Some(missing_path),
            ..GlobalConfig::default()
        };
        assert_eq!(available_directory(&missing), home);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn macos_owns_a_chord_it_never_recorded() {
        let recorded: serde_json::Value = serde_json::from_str(
            r#"{"AppleSymbolicHotKeys":{
                 "60":{"enabled":true,"value":{"parameters":[32,49,262144]}},
                 "65":{"enabled":false,"value":{"parameters":[32,49,1572864]}},
                 "222":{"enabled":true,"value":{"parameters":[32,40,1179648]}}}}"#,
        )
        .unwrap();
        let owner = |chord: &str| system_owns(&Hotkey::parse(chord).unwrap(), Some(&recorded));

        // Recorded and enabled.
        assert_eq!(
            owner("ctrl+space").as_deref(),
            Some("the macOS previous-input-source shortcut")
        );
        // Recorded as switched off, so it owns nothing — the record wins over
        // the default for its own id.
        assert_eq!(owner("cmd+option+space"), None);
        // Absent from the table is the ordinary case for an untouched Mac, and
        // means the default is still live. Asking only whether Spotlight's
        // entry was enabled answered "no" here, which is how a chord Spotlight
        // owns was reported as free.
        assert_eq!(owner("cmd+space").as_deref(), Some("Spotlight"));
        // Something the person bound themselves: reported, not named.
        assert_eq!(
            owner("cmd+shift+k").as_deref(),
            Some("a macOS keyboard shortcut (id 222)")
        );
        // The chord this launcher actually wants.
        assert_eq!(owner("cmd+shift+space"), None);
        // No table at all still applies the known defaults.
        assert_eq!(
            system_owns(&Hotkey::parse("cmd+space").unwrap(), None).as_deref(),
            Some("Spotlight")
        );
    }


    #[test]
    fn raycast_hotkey_encoding_is_compared_as_a_chord_not_as_prose() {
        let cmd_space = Hotkey::parse("cmd+space").unwrap();
        assert!(cmd_space.matches_raycast("Command-49"));
        assert!(!cmd_space.matches_raycast("Command-Shift-49"));
        assert!(!Hotkey::parse("option+space")
            .unwrap()
            .matches_raycast("Command-49"));
        assert!(Hotkey::parse("ctrl+shift+k")
            .unwrap()
            .matches_raycast("Control-Shift-40"));
    }

    #[test]
    fn managed_paths_stay_inside_their_declared_user_roots() {
        assert!(quick_config_path().starts_with(crate::paths::config()));
        assert_eq!(
            launch_agent_path(),
            crate::paths::home().join("Library/LaunchAgents/app.prelude.hotkey.plist")
        );
        assert!(config_path().starts_with(crate::paths::config()));
        for path in [stdout_path(), stderr_path(), event_tap_path()] {
            assert!(path.starts_with(crate::paths::cache()));
        }
    }

    #[test]
    fn generated_metadata_escapes_paths_and_supervises_the_supported_launch() {
        let agent = launch_agent(
            Path::new("/Users/me/Applications/Ghostty.app"),
            Path::new("/tmp/a&b/panel.ghostty"),
            Path::new("/tmp/out"),
            Path::new("/tmp/err"),
        );
        assert!(agent.contains("/tmp/a&amp;b/panel.ghostty"));
        assert!(agent.contains("/Users/me/Applications/Ghostty.app"));
        assert!(agent.contains("<key>RunAtLoad</key><true/>"));
        // Ghostty requires Launch Services on macOS. `-W` makes `open` wait
        // for this new (`-n`) application instance instead of leaving launchd
        // with a successful, already-exited launcher to supervise.
        assert!(agent
            .contains("<string>/usr/bin/open</string><string>-W</string><string>-n</string>"));
        assert!(agent.contains("<string>--args</string>"));
        assert!(agent.contains("<key>KeepAlive</key><true/>"));
    }

    #[test]
    fn event_tap_logs_are_the_registration_authority() {
        assert_eq!(
            event_tap_state_from_log("global event tap enabled for global keybinds"),
            EventTapState::Ready
        );
        assert_eq!(
            event_tap_state_from_log("creating global event tap failed, missing permissions?"),
            EventTapState::PermissionDenied
        );
        assert_eq!(
            event_tap_state_from_log(
                "global event tap enabled for global keybinds\ninvalidating event tap mach port"
            ),
            EventTapState::PermissionDenied
        );
        assert_eq!(
            event_tap_state_from_log(
                "invalidating event tap mach port\nglobal event tap enabled for global keybinds"
            ),
            EventTapState::Ready
        );
        assert_eq!(event_tap_state_from_log("Ghostty started"), EventTapState::Pending);
    }


    #[test]
    fn only_ghosttys_quick_terminal_marker_routes_to_prelude() {
        assert!(is_quick_terminal(Some(OsStr::new("1"))));
        assert!(!is_quick_terminal(None));
        assert!(!is_quick_terminal(Some(OsStr::new("0"))));
        assert!(!is_quick_terminal(Some(OsStr::new("true"))));
    }

    #[test]
    fn the_panel_is_hidden_warm_and_dismissible() {
        let config = quick_config(
            Path::new("/opt/homebrew/bin/prelude"),
            &Hotkey::parse("cmd+shift+space").unwrap(),
            Path::new("/Users/someone"),
        );
        // Out of the Dock and the app switcher: a launcher is not an app you
        // alt-tab to.
        assert!(config.contains("macos-hidden = always"));
        // At rest it owns no window and runs no shell.
        assert!(config.contains("initial-window = false"));
        // Saved state would restore the previous session's windows, so one
        // press would arrive with a crowd. This is the third time that trap
        // has been paid for.
        assert!(config.contains("window-save-state = never"));
        // Ghostty registers the chord itself; nothing of Prelude's runs when
        // the key is pressed.
        assert!(config.contains("keybind = global:cmd+shift+space=toggle_quick_terminal"));
        // Escape belongs to Prelude, which is the only party that knows which
        // level you are on. Bound here it hid the whole panel at every level,
        // so backing out of the action panel and closing the launcher were the
        // same keypress and the second always won.
        assert!(!config.contains("escape"),
                "Escape must reach fzf unclaimed; see quick_config");
        // The dismissal Prelude cannot wedge is the chord, which Ghostty
        // performs through an event tap without consulting the launcher — plus
        // autohide when focus moves away. Both must survive.
        assert!(config.contains("keybind = global:cmd+shift+space=toggle_quick_terminal"));
        assert!(config.contains("quick-terminal-autohide = true"));
        assert!(config.contains(r"keybind = ctrl+enter=text:\x07"));
        assert!(config.contains(r"keybind = ctrl+shift+enter=text:\x1d"));
        assert!(config.contains(r"keybind = ctrl+alt+enter=text:\x19"));
        // Every surface enters through the marker gate. Quick terminals run
        // Prelude; ordinary windows are redirected to a normal Ghostty app.
        assert!(config.contains("command = /opt/homebrew/bin/prelude _surface"));
        assert!(!config.contains("command = /opt/homebrew/bin/prelude _panel"));
        assert!(config.contains("abnormal-command-exit-runtime = 0"));
        assert!(config.contains("env = PATH="));
        assert!(config.contains("quick-terminal-position = center"));
        assert!(config.contains("quick-terminal-autohide = true"));
    }

    #[test]
    fn ordinary_ghostty_gets_the_same_directory_chords_without_losing_its_config() {
        let original = "font-size = 13\n# kept\n";
        let installed = replace_terminal_bindings(original, Some(TERMINAL_BINDINGS)).unwrap();
        assert!(installed.starts_with(original));
        assert!(installed.contains(r"keybind = ctrl+enter=text:\x07"));
        assert!(installed.contains(r"keybind = ctrl+shift+enter=text:\x1d"));
        assert!(installed.contains(r"keybind = ctrl+alt+enter=text:\x19"));
        assert_eq!(
            replace_terminal_bindings(&installed, Some(TERMINAL_BINDINGS)).unwrap(),
            installed,
            "install and update are idempotent",
        );
        assert_eq!(replace_terminal_bindings(&installed, None).unwrap(), original);
        assert!(replace_terminal_bindings(TERMINAL_BINDINGS_START, Some(TERMINAL_BINDINGS))
            .unwrap_err()
            .contains("closing marker"));
        assert!(replace_terminal_bindings(TERMINAL_BINDINGS_END, Some(TERMINAL_BINDINGS))
            .unwrap_err()
            .contains("opening marker"));
        let duplicate = format!("{TERMINAL_BINDINGS}{TERMINAL_BINDINGS}");
        assert!(replace_terminal_bindings(&duplicate, Some(TERMINAL_BINDINGS))
            .unwrap_err()
            .contains("more than one"));

        let root = temp("ghostty-config-link");
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let link = root.join("config");
        std::os::unix::fs::symlink("real-config", &link).unwrap();
        assert_eq!(terminal_config_destination(&link).unwrap(), root.join("real-config"));
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn the_panel_configuration_carries_no_selected_payload() {
        let config = quick_config(
            Path::new("/opt/homebrew/bin/prelude"),
            &Hotkey::parse("cmd+space").unwrap(),
            Path::new("/Users/someone"),
        );
        for verb in ["INSERT", "RUN", "MSG"] {
            assert!(!config.contains(verb), "{verb}");
        }
    }
}
