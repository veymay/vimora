//! NetControl: internet restrictions on the student PC.
//!
//! Three layers, all browser-agnostic where possible:
//! 1. **hosts file** — blocked domains resolve to 0.0.0.0; with SafeSearch on, search engines
//!    are pinned to their official "safe" addresses (forcesafesearch.google.com, strict.bing.com,
//!    restrict.youtube.com, safe.duckduckgo.com, familysearch.yandex.ru).
//! 2. **Chromium-family policies** (Chrome, Edge, Brave, Yandex, Chromium) — `URLBlocklist`,
//!    `ForceGoogleSafeSearch`, `ForceYouTubeRestrict` and DNS-over-HTTPS off, so browsers can't
//!    bypass the hosts file.
//! 3. **Keyword watcher** — the title of the focused browser window carries the search query
//!    ("casino - Google Search", "casino — Яндекс"); if it contains a blocked keyword the tab is
//!    closed with Ctrl+W and the teacher is alerted.
//!
//! Layers 1 and 2 need write access to the hosts file / policy locations; the installer grants it.

use anyhow::{Context, Result};
use std::collections::HashMap;
use std::net::ToSocketAddrs;
use std::path::PathBuf;
use std::process::Command;
use vimora_core::NetPolicy;

const BEGIN: &str = "# >>> vimora netcontrol (managed automatically) >>>";
const END: &str = "# <<< vimora netcontrol <<<";

/// (safe endpoint, hostnames pinned to it)
const SAFE_SEARCH: &[(&str, &[&str])] = &[
    (
        "forcesafesearch.google.com",
        &[
            "google.com",
            "www.google.com",
            "google.ru",
            "www.google.ru",
            "google.co.uz",
            "www.google.co.uz",
        ],
    ),
    ("strict.bing.com", &["bing.com", "www.bing.com"]),
    (
        "safe.duckduckgo.com",
        &["duckduckgo.com", "www.duckduckgo.com"],
    ),
    (
        "restrict.youtube.com",
        &[
            "www.youtube.com",
            "m.youtube.com",
            "youtubei.googleapis.com",
            "youtube.googleapis.com",
            "www.youtube-nocookie.com",
        ],
    ),
    (
        "familysearch.yandex.ru",
        &[
            "yandex.ru",
            "www.yandex.ru",
            "yandex.uz",
            "www.yandex.uz",
            "yandex.com",
            "www.yandex.com",
            "ya.ru",
            "www.ya.ru",
        ],
    ),
];

#[derive(Default)]
pub struct NetControl {
    policy: NetPolicy,
    safe_ips: HashMap<&'static str, String>,
    /// The block we last wrote into the hosts file (re-applied if someone removes it).
    block: String,
    /// "Faqat ruxsat etilgan saytlar": browsers open only these (empty = off).
    allow: Vec<String>,
}

pub fn clean_domain(d: &str) -> Option<String> {
    let d = d.trim().to_lowercase();
    let d = d.split("://").last().unwrap_or(&d);
    // "host" or "host/path": a path rule ("yandex.com/games") blocks only that part of a site
    // (browsers only: the hosts file cannot tell paths apart).
    let d = d.split(['?', '#']).next().unwrap_or("");
    let (host, path) = d.split_once('/').unwrap_or((d, ""));
    let host = host.trim_start_matches("*.").trim_start_matches("www.");
    let path = path.trim_matches('/');
    let path_ok = path
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "-_./~%".contains(c));
    (!host.is_empty()
        && host.contains('.')
        && path_ok
        && host
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-'))
    .then(|| {
        if path.is_empty() {
            host.to_string()
        } else {
            format!("{host}/{path}")
        }
    })
}

/// Lower-cases and unifies apostrophes so "o‘zbek", "oʻzbek" and "o'zbek" match.
pub fn normalize(s: &str) -> String {
    s.to_lowercase()
        .chars()
        .map(|c| match c {
            'ʻ' | 'ʼ' | '‘' | '’' | '`' | '´' => '\'',
            c => c,
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

impl NetControl {
    /// Applies a new policy. Returns a human summary for the teacher.
    pub fn apply(&mut self, mut policy: NetPolicy) -> Result<String> {
        policy.domains = policy
            .domains
            .iter()
            .filter_map(|d| clean_domain(d))
            .collect();
        policy.domains.sort();
        policy.domains.dedup();
        policy.keywords = policy
            .keywords
            .iter()
            .map(|k| normalize(k))
            .filter(|k| !k.is_empty())
            .collect();
        self.policy = policy;

        if self.policy.safe_search {
            for (endpoint, _) in SAFE_SEARCH {
                if !self.safe_ips.contains_key(endpoint) {
                    match (*endpoint, 443)
                        .to_socket_addrs()
                        .map(|mut a| a.find(|a| a.is_ipv4()))
                    {
                        Ok(Some(a)) => {
                            self.safe_ips.insert(endpoint, a.ip().to_string());
                        }
                        _ => tracing::warn!("cannot resolve {endpoint}; SafeSearch for it skipped"),
                    }
                }
            }
        }

        self.block = self.render_block();
        let hosts = write_hosts(&self.block);
        let browsers = set_browser_policies(&self.policy, &self.allow);
        flush_dns();

        let p = &self.policy;
        let mut parts = vec![];
        if !p.domains.is_empty() {
            parts.push(format!("{} ta domen", p.domains.len()));
        }
        if !p.keywords.is_empty() {
            parts.push(format!("{} ta kalit so'z", p.keywords.len()));
        }
        if p.safe_search {
            parts.push("SafeSearch".into());
        }
        let summary = if parts.is_empty() {
            "NetControl o'chirildi".to_string()
        } else {
            format!("NetControl: {}", parts.join(", "))
        };
        match (hosts, browsers) {
            (Ok(()), _) => Ok(summary),
            (Err(e), Ok(n)) if n > 0 => {
                Ok(format!("{summary} (faqat brauzer siyosati; hosts: {e:#})"))
            }
            (Err(e), _) if !p.keywords.is_empty() && p.domains.is_empty() && !p.safe_search => {
                let _ = e;
                Ok(summary)
            }
            (Err(e), _) => Err(e),
        }
    }

    /// Browsers open only these sites (empty = no such limit). Re-writes the policies.
    pub fn set_allow(&mut self, sites: &[String]) -> Result<String> {
        let mut allow: Vec<String> = sites.iter().filter_map(|d| clean_domain(d)).collect();
        allow.sort();
        allow.dedup();
        self.allow = allow;
        set_browser_policies(&self.policy, &self.allow)?;
        Ok(if self.allow.is_empty() {
            "Saytlar: oq ro'yxat o'chirildi".into()
        } else {
            format!("Saytlar: faqat {} ta saytga ruxsat", self.allow.len())
        })
    }

    /// Files / registry values the current policy wrote (for Shadow-mode commits).
    pub fn touched(&self) -> crate::sh::Touched {
        let mut t = crate::sh::Touched {
            files: vec![hosts_path()],
            registry: vec![],
        };
        #[cfg(not(windows))]
        t.files.extend(
            DIRS.iter()
                .map(|d| PathBuf::from(d).join("vimora.json"))
                .filter(|p| p.exists()),
        );
        #[cfg(not(windows))]
        t.files.extend(
            std::iter::once(PathBuf::from(FIREFOX_DIR).join("policies.json"))
                .filter(|p| p.exists()),
        );
        #[cfg(windows)]
        for key in KEYS {
            for v in LOCKS
                .iter()
                .map(|l| l.0)
                .chain(["ForceGoogleSafeSearch", "ForceYouTubeRestrict"])
            {
                t.registry.push((key.to_string(), v.to_string()));
            }
            for i in 1..=block_list(&self.policy, &self.allow).len() {
                t.registry
                    .push((format!(r"{key}\URLBlocklist"), i.to_string()));
            }
            for i in 1..=self.allow.len().min(LIST_LIMIT) {
                t.registry
                    .push((format!(r"{key}\URLAllowlist"), i.to_string()));
            }
        }
        t
    }

    /// Re-writes the hosts block if it was removed or edited.
    pub fn enforce(&mut self) {
        if self.block.is_empty() {
            return;
        }
        let current = std::fs::read_to_string(hosts_path()).unwrap_or_default();
        if !current.contains(self.block.trim()) && write_hosts(&self.block).is_ok() {
            tracing::info!("hosts block restored");
            flush_dns();
        }
    }

    fn render_block(&self) -> String {
        let p = &self.policy;
        if p.domains.is_empty() && !p.safe_search {
            return String::new();
        }
        let mut out = format!("{BEGIN}\n");
        let mut blocked = std::collections::HashSet::new();
        // Whole sites only: a path rule cannot be written to the hosts file.
        let names: Vec<String> = p
            .domains
            .iter()
            .filter(|d| !d.contains('/'))
            .flat_map(|d| [d.clone(), format!("www.{d}"), format!("m.{d}")])
            .filter(|h| blocked.insert(h.clone()))
            .collect();
        // Nine names on a line is what Windows reads. Without the "::" lines a name could
        // still be found by its IPv6 address.
        for line in names.chunks(9) {
            let line = line.join(" ");
            out.push_str(&format!("0.0.0.0 {line}\n:: {line}\n"));
        }
        if p.safe_search {
            for (endpoint, hosts) in SAFE_SEARCH {
                let Some(ip) = self.safe_ips.get(endpoint) else {
                    continue;
                };
                for h in *hosts {
                    if !blocked.contains(*h) {
                        out.push_str(&format!("{ip} {h}\n"));
                    }
                }
            }
        }
        out.push_str(END);
        out.push('\n');
        out
    }
}

/// A browser reads at most this many entries of a block or allow list; the rest is ignored.
/// (The hosts file has no such limit.)
const LIST_LIMIT: usize = 1000;

/// Ways around a blocked list, closed in the browsers while any sites are blocked: page
/// translators that fetch the site themselves, and the shops of VPN / proxy extensions.
const BYPASSES: &[&str] = &[
    "translate.goog",
    "chromewebstore.google.com",
    "chrome.google.com/webstore",
    "microsoftedge.microsoft.com/addons",
];

/// What the browsers' block list holds: path rules first (only the browser can enforce them),
/// then whole sites, without entries another one already covers, cut at the browsers' limit.
fn block_list(p: &NetPolicy, allow: &[String]) -> Vec<String> {
    let mut out: Vec<String> = vec![];
    // Allow-list mode: everything blocked except the listed sites.
    if !allow.is_empty() {
        out.push("*".into());
    }
    if p.domains.is_empty() {
        return out;
    }
    out.extend(BYPASSES.iter().map(|d| d.to_string()));
    let hosts: std::collections::HashSet<&str> = p
        .domains
        .iter()
        .filter(|d| !d.contains('/'))
        .map(String::as_str)
        .collect();
    // "games.site.com" (or "site.com/games") is already blocked with "site.com".
    let covered = |d: &str| {
        let (host, path) = d.split_once('/').unwrap_or((d, ""));
        (!path.is_empty() && hosts.contains(host))
            || host
                .match_indices('.')
                .any(|(i, _)| hosts.contains(&host[i + 1..]))
    };
    let (paths, sites): (Vec<&String>, Vec<&String>) = p
        .domains
        .iter()
        .filter(|d| !covered(d))
        .partition(|d| d.contains('/'));
    out.extend(paths.into_iter().chain(sites).cloned());
    out.truncate(LIST_LIMIT);
    out
}

#[derive(Debug, Clone, Copy)]
enum Value {
    Flag(bool),
    Number(u32),
    Text(&'static str),
}

/// Chromium policies held while anything is restricted, so that a guest, incognito or new
/// profile window is not a way out. A browser skips the ones that are not its own.
const LOCKS: &[(&str, Value)] = &[
    ("BrowserGuestModeEnabled", Value::Flag(false)),
    ("BrowserAddPersonEnabled", Value::Flag(false)),
    ("IncognitoModeAvailability", Value::Number(1)),
    ("InPrivateModeAvailability", Value::Number(1)),
    ("TorDisabled", Value::Flag(true)),
    // A proxy or VPN extension may not take the traffic elsewhere.
    ("ProxyMode", Value::Text("system")),
    ("DnsOverHttpsMode", Value::Text("off")),
    ("GeminiSettings", Value::Number(1)),
    ("AIModeSettings", Value::Number(1)),
];

fn restricted(p: &NetPolicy, allow: &[String]) -> bool {
    !p.is_empty() || !allow.is_empty()
}

/// Firefox's own website filter wants match patterns.
fn firefox_pattern(d: &str) -> String {
    match d.split_once('/') {
        Some((h, path)) => format!("*://*.{h}/{path}*"),
        None => format!("*://*.{d}/*"),
    }
}

/// Chromium-family managed policy folders (Linux).
#[cfg(not(windows))]
const DIRS: &[&str] = &[
    "/etc/opt/chrome/policies/managed",
    "/etc/chromium/policies/managed",
    // Ubuntu's snap of Chromium reads this one.
    "/etc/chromium-browser/policies/managed",
    "/etc/opt/edge/policies/managed",
    "/etc/brave/policies/managed",
    "/etc/opt/yandex/browser/policies/managed",
];

/// Chromium-family policy registry keys (Windows).
#[cfg(windows)]
const FIREFOX_LOCKS: &[&str] = &[
    "DisablePrivateBrowsing",
    "BlockAboutConfig",
    "BlockAboutProfiles",
];

#[cfg(windows)]
const KEYS: &[&str] = &[
    r"HKLM\SOFTWARE\Policies\Google\Chrome",
    r"HKLM\SOFTWARE\Policies\Microsoft\Edge",
    r"HKLM\SOFTWARE\Policies\BraveSoftware\Brave",
    r"HKLM\SOFTWARE\Policies\YandexBrowser",
    r"HKLM\SOFTWARE\Policies\Chromium",
    r"HKLM\SOFTWARE\Policies\Vivaldi",
];

fn hosts_path() -> PathBuf {
    // Test/override hook.
    if let Some(p) = std::env::var_os("VIMORA_HOSTS") {
        return PathBuf::from(p);
    }
    #[cfg(windows)]
    {
        let root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".into());
        PathBuf::from(root).join(r"System32\drivers\etc\hosts")
    }
    #[cfg(not(windows))]
    PathBuf::from("/etc/hosts")
}

/// Replaces our managed block in the hosts file (an empty block removes it).
fn write_hosts(block: &str) -> Result<()> {
    let path = hosts_path();
    let current = std::fs::read_to_string(&path).unwrap_or_default();
    let mut out = String::new();
    let mut skipping = false;
    for line in current.lines() {
        match line.trim() {
            l if l == BEGIN => skipping = true,
            l if l == END => skipping = false,
            _ if !skipping => {
                out.push_str(line);
                out.push('\n');
            }
            _ => {}
        }
    }
    out.push_str(block);
    if out == current {
        return Ok(());
    }
    // Write in place (keeps the file's permissions/ACL that the installer granted).
    std::fs::write(&path, out).with_context(|| {
        format!(
            "{} ga yozib bo'lmadi (installer huquq bermagan?)",
            path.display()
        )
    })
}

fn quiet(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

fn flush_dns() {
    #[cfg(windows)]
    let _ = quiet(Command::new("ipconfig").arg("/flushdns")).output();
    #[cfg(not(windows))]
    let _ = quiet(Command::new("resolvectl").arg("flush-caches")).output();
}

#[cfg(not(windows))]
fn chromium_policy(p: &NetPolicy, allow: &[String]) -> serde_json::Value {
    let mut json = serde_json::json!({
        "URLBlocklist": block_list(p, allow),
        "URLAllowlist": allow.iter().take(LIST_LIMIT).collect::<Vec<_>>(),
        "ForceGoogleSafeSearch": p.safe_search,
        "ForceYouTubeRestrict": if p.safe_search { 1 } else { 0 },
    });
    for (name, value) in LOCKS {
        json[*name] = match *value {
            Value::Flag(b) => b.into(),
            Value::Number(n) => n.into(),
            Value::Text(t) => t.into(),
        };
    }
    json
}

/// Writes Chromium-family enterprise policies. Returns how many browsers were configured.
#[cfg(not(windows))]
fn set_browser_policies(p: &NetPolicy, allow: &[String]) -> Result<usize> {
    // Tests redirect the hosts file; they must not touch this computer's browsers either.
    if std::env::var_os("VIMORA_HOSTS").is_some() {
        return Ok(0);
    }
    let mut n = 0;
    for d in DIRS {
        let file = PathBuf::from(d).join("vimora.json");
        if !restricted(p, allow) {
            let _ = std::fs::remove_file(&file);
            continue;
        }
        let _ = std::fs::create_dir_all(d);
        let json = serde_json::to_string_pretty(&chromium_policy(p, allow))?;
        if std::fs::write(&file, json).is_ok() {
            n += 1;
        }
    }
    let firefox = std::path::Path::new(FIREFOX_DIR);
    if set_firefox_policies(firefox, p, allow).is_ok() && restricted(p, allow) {
        n += 1;
    }
    Ok(n)
}

#[cfg(not(windows))]
const FIREFOX_DIR: &str = "/etc/firefox/policies";

/// Firefox keeps every policy in one file, which may hold someone else's too: only our keys are
/// changed. A marker file says that they are ours to take away again.
#[cfg(not(windows))]
fn set_firefox_policies(dir: &std::path::Path, p: &NetPolicy, allow: &[String]) -> Result<()> {
    let file = dir.join("policies.json");
    let marker = dir.join("vimora.marker");
    let on = restricted(p, allow);
    if !on && !marker.exists() {
        return Ok(());
    }
    let mut root: serde_json::Value = std::fs::read_to_string(&file)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| serde_json::json!({}));
    let mut policies = root
        .get("policies")
        .and_then(|v| v.as_object())
        .cloned()
        .unwrap_or_default();
    for key in [
        "WebsiteFilter",
        "DisablePrivateBrowsing",
        "BlockAboutConfig",
        "BlockAboutProfiles",
        "DNSOverHTTPS",
        "Proxy",
    ] {
        policies.remove(key);
    }
    if on {
        let mut block: Vec<String> = p.domains.iter().map(|d| firefox_pattern(d)).collect();
        let mut except = vec![];
        if !allow.is_empty() {
            block.insert(0, "<all_urls>".into());
            except = allow.iter().map(|d| firefox_pattern(d)).collect();
        }
        block.truncate(LIST_LIMIT);
        let ours = serde_json::json!({
            "WebsiteFilter": { "Block": block, "Exceptions": except },
            "DisablePrivateBrowsing": true,
            "BlockAboutConfig": true,
            "BlockAboutProfiles": true,
            "DNSOverHTTPS": { "Enabled": false, "Locked": true },
            "Proxy": { "Mode": "system", "Locked": true },
        });
        for (k, v) in ours.as_object().into_iter().flatten() {
            policies.insert(k.clone(), v.clone());
        }
    }
    if !on && policies.is_empty() {
        let _ = std::fs::remove_file(&file);
    } else {
        std::fs::create_dir_all(dir)?;
        root["policies"] = policies.into();
        std::fs::write(&file, serde_json::to_string_pretty(&root)?)?;
    }
    if on {
        std::fs::write(&marker, "Vimora wrote the website rules in policies.json\n")?;
    } else {
        let _ = std::fs::remove_file(&marker);
    }
    Ok(())
}

/// The browser policies as one `.reg` file imported in a single step: a block list of thousands
/// of sites used to take a `reg add` process per site and per browser (minutes), now it is one
/// process (a second or two).
#[cfg(windows)]
fn set_browser_policies(p: &NetPolicy, allow: &[String]) -> Result<usize> {
    let esc = |s: &str| s.replace('\\', "\\\\").replace('"', "\\\"");
    let mut text = String::from("Windows Registry Editor Version 5.00\r\n\r\n");
    for key in KEYS {
        let key = key.replacen("HKLM", "HKEY_LOCAL_MACHINE", 1);
        // The lists start empty every time.
        text.push_str(&format!(
            "[-{key}\\URLBlocklist]\r\n[-{key}\\URLAllowlist]\r\n\r\n"
        ));
        text.push_str(&format!("[{key}]\r\n"));
        if restricted(p, allow) {
            for (name, value) in LOCKS {
                let v = match *value {
                    Value::Flag(b) => format!("dword:{:08x}", u32::from(b)),
                    Value::Number(n) => format!("dword:{n:08x}"),
                    Value::Text(t) => format!("\"{t}\""),
                };
                text.push_str(&format!("\"{name}\"={v}\r\n"));
            }
            let safe = u32::from(p.safe_search);
            text.push_str(&format!("\"ForceGoogleSafeSearch\"=dword:{safe:08x}\r\n"));
            text.push_str(&format!("\"ForceYouTubeRestrict\"=dword:{safe:08x}\r\n"));
        } else {
            for name in LOCKS
                .iter()
                .map(|l| l.0)
                .chain(["ForceGoogleSafeSearch", "ForceYouTubeRestrict"])
            {
                text.push_str(&format!("\"{name}\"=-\r\n"));
            }
        }
        text.push_str("\r\n");
        for (list, entries) in [
            ("URLBlocklist", block_list(p, allow)),
            (
                "URLAllowlist",
                allow.iter().take(LIST_LIMIT).cloned().collect(),
            ),
        ] {
            if entries.is_empty() {
                continue;
            }
            text.push_str(&format!("[{key}\\{list}]\r\n"));
            for (i, d) in entries.iter().enumerate() {
                text.push_str(&format!("\"{}\"=\"{}\"\r\n", i + 1, esc(d)));
            }
            text.push_str("\r\n");
        }
    }
    // Firefox: its own website filter (match patterns) and the same locks.
    {
        let fx = r"HKEY_LOCAL_MACHINE\SOFTWARE\Policies\Mozilla\Firefox";
        text.push_str(&format!(
            "[-{fx}\\WebsiteFilter]\r\n[-{fx}\\DNSOverHTTPS]\r\n[-{fx}\\Proxy]\r\n\r\n[{fx}]\r\n"
        ));
        let on = restricted(p, allow);
        for name in FIREFOX_LOCKS {
            let v = if on { "dword:00000001" } else { "-" };
            text.push_str(&format!("\"{name}\"={v}\r\n"));
        }
        text.push_str("\r\n");
        if on {
            text.push_str(&format!(
                "[{fx}\\DNSOverHTTPS]\r\n\"Enabled\"=dword:00000000\r\n\"Locked\"=dword:00000001\r\n\r\n\
                 [{fx}\\Proxy]\r\n\"Mode\"=\"system\"\r\n\"Locked\"=dword:00000001\r\n\r\n"
            ));
        }
        let mut block: Vec<String> = p.domains.iter().map(|d| firefox_pattern(d)).collect();
        if !allow.is_empty() {
            block.insert(0, "<all_urls>".into());
        }
        let except: Vec<String> = allow.iter().map(|d| firefox_pattern(d)).collect();
        for (list, entries) in [("Block", block), ("Exceptions", except)] {
            if entries.is_empty() {
                continue;
            }
            text.push_str(&format!("[{fx}\\WebsiteFilter\\{list}]\r\n"));
            for (i, d) in entries.iter().take(LIST_LIMIT).enumerate() {
                text.push_str(&format!("\"{}\"=\"{}\"\r\n", i + 1, esc(d)));
            }
            text.push_str("\r\n");
        }
    }
    // UTF-16 with a byte-order mark, as reg.exe reads it.
    let mut bytes: Vec<u8> = vec![0xFF, 0xFE];
    for u in text.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    let file = hosts_path()
        .parent()
        .map(|_| std::env::temp_dir())
        .unwrap_or_else(std::env::temp_dir)
        .join("vimora-netpolicy.reg");
    std::fs::write(&file, bytes)?;
    let ok = quiet(Command::new("reg").arg("import").arg(&file))
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false);
    let _ = std::fs::remove_file(&file);
    // An open browser re-reads its policies when Windows says they changed (otherwise only
    // every quarter of an hour, and the new list seems not to work).
    let _ = quiet(Command::new("gpupdate").args(["/target:computer", "/force"]))
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .spawn();
    Ok(if ok { KEYS.len() } else { 0 })
}

// ---------------------------------------------------------------------------------------------
// Focused window (title + application) for the keyword watcher.

pub struct Focused {
    pub title: String,
    pub app: String,
}

const BROWSERS: &[&str] = &[
    "chrome", "chromium", "firefox", "msedge", "edge", "opera", "brave", "yandex", "browser",
    "vivaldi", "iexplore", "tor", "safari",
];

impl Focused {
    pub fn is_browser(&self) -> bool {
        let a = self.app.to_lowercase();
        BROWSERS.iter().any(|b| a.contains(b))
    }
}

pub use imp::FocusWatcher;

#[cfg(windows)]
mod imp {
    use super::Focused;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
    };

    pub struct FocusWatcher {
        sys: sysinfo::System,
    }

    impl FocusWatcher {
        pub fn new() -> anyhow::Result<Self> {
            Ok(Self {
                sys: sysinfo::System::new(),
            })
        }

        pub fn focused(&mut self) -> Option<Focused> {
            unsafe {
                let hwnd = GetForegroundWindow();
                if hwnd.is_null() {
                    return None;
                }
                let mut buf = [0u16; 512];
                let n = GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32);
                let title = String::from_utf16_lossy(&buf[..n.max(0) as usize]);
                let mut pid = 0u32;
                GetWindowThreadProcessId(hwnd, &mut pid);
                let spid = sysinfo::Pid::from_u32(pid);
                self.sys
                    .refresh_processes(sysinfo::ProcessesToUpdate::Some(&[spid]), true);
                let app = self
                    .sys
                    .process(spid)
                    .map(|p| p.name().to_string_lossy().into_owned())
                    .unwrap_or_default();
                Some(Focused { title, app })
            }
        }
    }
}

#[cfg(all(unix, not(target_os = "macos")))]
mod imp {
    use super::Focused;
    use anyhow::Context;
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{Atom, AtomEnum, ConnectionExt, Window};
    use x11rb::rust_connection::RustConnection;

    pub struct FocusWatcher {
        conn: RustConnection,
        root: Window,
        active: Atom,
        net_name: Atom,
        utf8: Atom,
    }

    impl FocusWatcher {
        pub fn new() -> anyhow::Result<Self> {
            let (conn, n) = x11rb::connect(None).context("no X11 display")?;
            let root = conn.setup().roots[n].root;
            let atom = |name: &[u8]| -> anyhow::Result<Atom> {
                Ok(conn.intern_atom(false, name)?.reply()?.atom)
            };
            let (active, net_name, utf8) = (
                atom(b"_NET_ACTIVE_WINDOW")?,
                atom(b"_NET_WM_NAME")?,
                atom(b"UTF8_STRING")?,
            );
            Ok(Self {
                conn,
                root,
                active,
                net_name,
                utf8,
            })
        }

        fn prop(&self, win: Window, prop: Atom, ty: Atom) -> Option<Vec<u8>> {
            let r = self
                .conn
                .get_property(false, win, prop, ty, 0, 2048)
                .ok()?
                .reply()
                .ok()?;
            (!r.value.is_empty()).then_some(r.value)
        }

        pub fn focused(&mut self) -> Option<Focused> {
            let r = self
                .conn
                .get_property(false, self.root, self.active, AtomEnum::WINDOW, 0, 1)
                .ok()?
                .reply()
                .ok()?;
            let win = r.value32()?.next()?;
            if win == 0 {
                return None;
            }
            let title = self
                .prop(win, self.net_name, self.utf8)
                .or_else(|| self.prop(win, AtomEnum::WM_NAME.into(), AtomEnum::STRING.into()))
                .map(|v| String::from_utf8_lossy(&v).into_owned())
                .unwrap_or_default();
            let app = self
                .prop(win, AtomEnum::WM_CLASS.into(), AtomEnum::STRING.into())
                .map(|v| String::from_utf8_lossy(&v).replace('\0', " "))
                .unwrap_or_default();
            Some(Focused { title, app })
        }
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use super::Focused;
    pub struct FocusWatcher;
    impl FocusWatcher {
        pub fn new() -> anyhow::Result<Self> {
            anyhow::bail!("not supported on macOS yet")
        }
        pub fn focused(&mut self) -> Option<Focused> {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn domains() {
        assert_eq!(
            clean_domain("https://www.YouTube.com/").as_deref(),
            Some("youtube.com")
        );
        // A path is kept: only that part of the site is blocked (browsers).
        assert_eq!(
            clean_domain("https://yandex.com/games/?lang=uz").as_deref(),
            Some("yandex.com/games")
        );
        assert_eq!(clean_domain("bad.com/pa th"), None);
        assert_eq!(clean_domain("*.tiktok.com").as_deref(), Some("tiktok.com"));
        assert_eq!(clean_domain("bad domain"), None);
        assert_eq!(clean_domain("localhost"), None);
    }

    #[test]
    fn hosts_block_roundtrip() {
        let dir = std::env::temp_dir().join(format!("vimora-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let hosts = dir.join("hosts");
        std::fs::write(&hosts, "127.0.0.1 localhost\n").unwrap();
        std::env::set_var("VIMORA_HOSTS", &hosts);

        let mut nc = NetControl::default();
        nc.safe_ips
            .insert("forcesafesearch.google.com", "216.239.38.120".into());
        nc.policy = NetPolicy {
            domains: vec!["youtube.com".into()],
            keywords: vec![],
            safe_search: true,
        };
        nc.block = nc.render_block();
        write_hosts(&nc.block).unwrap();
        let s = std::fs::read_to_string(&hosts).unwrap();
        assert!(s.starts_with("127.0.0.1 localhost\n"));
        assert!(s.contains("0.0.0.0 youtube.com www.youtube.com m.youtube.com\n"));
        assert!(s.contains(":: youtube.com www.youtube.com"));
        assert!(s.contains("216.239.38.120 www.google.com"));

        // Student deletes our block -> enforce() restores it.
        std::fs::write(&hosts, "127.0.0.1 localhost\n").unwrap();
        nc.enforce();
        assert!(std::fs::read_to_string(&hosts)
            .unwrap()
            .contains("0.0.0.0 youtube.com"));

        // Clearing removes it again and keeps the user's lines.
        write_hosts("").unwrap();
        assert_eq!(
            std::fs::read_to_string(&hosts).unwrap(),
            "127.0.0.1 localhost\n"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    fn policy(domains: &[&str]) -> NetPolicy {
        NetPolicy {
            domains: domains.iter().map(|d| d.to_string()).collect(),
            keywords: vec![],
            safe_search: false,
        }
    }

    #[test]
    fn the_browser_list_drops_covered_entries_and_keeps_paths_first() {
        let p = policy(&["a.com", "cdn.a.com", "a.com/x", "b.org/games", "c.net"]);
        let list = block_list(&p, &[]);
        assert_eq!(list[BYPASSES.len()..], ["b.org/games", "a.com", "c.net"]);
        assert_eq!(block_list(&NetPolicy::default(), &[]), Vec::<String>::new());
        assert_eq!(block_list(&NetPolicy::default(), &["a.com".into()]), ["*"]);
        let many: Vec<String> = (0..1500).map(|i| format!("s{i}.com")).collect();
        let p = NetPolicy {
            domains: many,
            keywords: vec![],
            safe_search: false,
        };
        assert_eq!(block_list(&p, &[]).len(), LIST_LIMIT);
    }

    #[cfg(not(windows))]
    #[test]
    fn guest_and_incognito_windows_are_closed_off() {
        let j = chromium_policy(&policy(&["a.com"]), &[]);
        assert_eq!(j["BrowserGuestModeEnabled"], false);
        assert_eq!(j["IncognitoModeAvailability"], 1);
        assert_eq!(j["BrowserAddPersonEnabled"], false);
    }

    #[cfg(not(windows))]
    #[test]
    fn firefox_rules_leave_other_policies_alone() {
        let dir = std::env::temp_dir().join(format!("vimora-fx-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("policies.json");
        std::fs::write(&file, r#"{"policies":{"DisableTelemetry":true}}"#).unwrap();
        set_firefox_policies(&dir, &policy(&["a.com"]), &[]).unwrap();
        let s = std::fs::read_to_string(&file).unwrap();
        assert!(s.contains("*://*.a.com/*") && s.contains("DisableTelemetry"));
        set_firefox_policies(&dir, &NetPolicy::default(), &[]).unwrap();
        let s = std::fs::read_to_string(&file).unwrap();
        assert!(!s.contains("a.com") && s.contains("DisableTelemetry"));
        std::fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn normalizing() {
        assert_eq!(normalize("  O‘ZBEK   tili "), "o'zbek tili");
        assert!(normalize("Kazino Онлайн - Google Search").contains(&normalize("онлайн")));
    }
}
