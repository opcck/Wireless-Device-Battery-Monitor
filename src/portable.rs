//! Portable (green) storage: keeps all app settings, history, languages, logs and temp files next
//! to the executable instead of `%LOCALAPPDATA%`, `%TEMP%` and `HKCU\Software\BatteryHub`.
//!
//! Settings are stored in `<exe_dir>\data\config.ini` using an INI-like format that preserves
//! registry value types (`sz:`, `dw:`, `bin:`) and case-insensitive key/value lookups.
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use windows::Win32::System::Registry::{REG_BINARY, REG_DWORD, REG_SZ};

/// Directory containing the running executable.
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `<exe_dir>\data`: `config.ini` and `History.bin`.
pub fn data_dir() -> PathBuf {
    exe_dir().join("data")
}

/// `<exe_dir>\Languages`: user translation `.txt` files.
pub fn languages_dir() -> PathBuf {
    exe_dir().join("Languages")
}

/// `<exe_dir>\logs`: diagnostic / setup logs (created only when logging is triggered).
pub fn logs_dir() -> PathBuf {
    exe_dir().join("logs")
}

/// `<exe_dir>\temp`: temporary update downloads.
pub fn temp_dir() -> PathBuf {
    exe_dir().join("temp")
}

/// `<exe_dir>\data\config.ini`
pub fn config_path() -> PathBuf {
    data_dir().join("config.ini")
}

/// Whether `subkey` belongs to BatteryHub's own HKCU settings (routed to `config.ini`).
/// Windows system keys (e.g. `Run`, `Explorer\Advanced`, `Themes\Personalize`) return `false`.
pub fn is_app_key(subkey: &str) -> bool {
    let norm = norm_key(subkey);
    let lower = norm.to_ascii_lowercase();
    lower == r"software\batteryhub"
        || lower.starts_with(r"software\batteryhub\")
        || lower == r"software\wirelessbattery"
        || lower.starts_with(r"software\wirelessbattery\")
}

fn norm_key(path: &str) -> String {
    path.trim().trim_matches('\\').to_string()
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Value {
    Str(String),
    Dword(u32),
    Bin(Vec<u8>),
}

impl Value {
    fn reg_type(&self) -> u32 {
        match self {
            Value::Str(_) => REG_SZ.0,
            Value::Dword(_) => REG_DWORD.0,
            Value::Bin(_) => REG_BINARY.0,
        }
    }

    fn display_text(&self) -> String {
        match self {
            Value::Str(s) => s.clone(),
            Value::Dword(v) => format!("0x{v:08X}"),
            Value::Bin(b) => b.iter().map(|x| format!("{x:02X}")).collect::<Vec<_>>().join(" "),
        }
    }

    fn encode(&self) -> String {
        match self {
            Value::Str(s) => format!("sz:{}", escape(s)),
            Value::Dword(v) => format!("dw:0x{v:08X}"),
            Value::Bin(b) => {
                let mut hex = String::with_capacity(4 + b.len() * 2);
                hex.push_str("bin:");
                for &x in b {
                    use std::fmt::Write;
                    let _ = write!(hex, "{x:02X}");
                }
                hex
            }
        }
    }

    fn decode(s: &str) -> Option<Self> {
        if let Some(rest) = s.strip_prefix("sz:") {
            Some(Value::Str(unescape(rest)))
        } else if let Some(rest) = s.strip_prefix("dw:") {
            let v = if let Some(hex) = rest.strip_prefix("0x").or_else(|| rest.strip_prefix("0X")) {
                u32::from_str_radix(hex.trim(), 16).ok()?
            } else {
                rest.trim().parse::<u32>().ok()?
            };
            Some(Value::Dword(v))
        } else if let Some(rest) = s.strip_prefix("bin:") {
            let bytes = rest.trim().as_bytes();
            if bytes.len() % 2 != 0 {
                return None;
            }
            let mut out = Vec::with_capacity(bytes.len() / 2);
            for pair in bytes.chunks_exact(2) {
                let s = std::str::from_utf8(pair).ok()?;
                out.push(u8::from_str_radix(s, 16).ok()?);
            }
            Some(Value::Bin(out))
        } else {
            // Plain fallback treated as string.
            Some(Value::Str(unescape(s)))
        }
    }
}

fn escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str(r"\\"),
            '\n' => out.push_str(r"\n"),
            '\r' => out.push_str(r"\r"),
            '=' => out.push_str(r"\="),
            _ => out.push(ch),
        }
    }
    out
}

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut it = s.chars();
    while let Some(ch) = it.next() {
        if ch == '\\' {
            match it.next() {
                Some('\\') => out.push('\\'),
                Some('n') => out.push('\n'),
                Some('r') => out.push('\r'),
                Some('=') => out.push('='),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn split_kv(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' {
            i += 2;
            continue;
        }
        if bytes[i] == b'=' {
            return Some((&line[..i], &line[i + 1..]));
        }
        i += 1;
    }
    None
}

#[derive(Default)]
struct Section {
    /// Original-case key path.
    name: String,
    /// lowercase value name -> (original value name, value)
    values: BTreeMap<String, (String, Value)>,
}

#[derive(Default)]
struct Store {
    /// lowercase section path -> Section
    sections: BTreeMap<String, Section>,
}

impl Store {
    fn parse(text: &str) -> Self {
        let mut store = Self::default();
        let mut current: Option<String> = None;
        for raw in text.lines() {
            let line = raw.trim_end_matches('\r');
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with(';') || trimmed.starts_with('#') {
                continue;
            }
            if trimmed.starts_with('[') && trimmed.ends_with(']') && trimmed.len() >= 2 {
                let sec = norm_key(&trimmed[1..trimmed.len() - 1]);
                let low = sec.to_ascii_lowercase();
                store.sections.entry(low.clone()).or_insert_with(|| Section { name: sec, values: BTreeMap::new() });
                current = Some(low);
                continue;
            }
            if let Some(sec_low) = &current
                && let Some((k, v)) = split_kv(line)
                && let Some(val) = Value::decode(v)
            {
                let orig_k = unescape(k);
                let low_k = orig_k.to_ascii_lowercase();
                if let Some(sec) = store.sections.get_mut(sec_low) {
                    sec.values.insert(low_k, (orig_k, val));
                }
            }
        }
        store
    }

    fn serialize(&self) -> String {
        let mut out = String::from("; BatteryHub portable configuration\r\n");
        for sec in self.sections.values() {
            out.push_str("\r\n[");
            out.push_str(&sec.name);
            out.push_str("]\r\n");
            for (orig_k, val) in sec.values.values() {
                out.push_str(&escape(orig_k));
                out.push('=');
                out.push_str(&val.encode());
                out.push_str("\r\n");
            }
        }
        out
    }

    fn load_file(path: &Path) -> Self {
        std::fs::read_to_string(path).map(|s| Self::parse(&s)).unwrap_or_default()
    }

    fn save_file(&self, path: &Path) -> bool {
        let Some(dir) = path.parent() else { return false };
        if std::fs::create_dir_all(dir).is_err() {
            return false;
        }
        let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
        if std::fs::write(&tmp, self.serialize()).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        if crate::util::replace_file(&tmp, path).is_err() {
            let _ = std::fs::remove_file(&tmp);
            return false;
        }
        true
    }
}

static STORE: Mutex<Option<Store>> = Mutex::new(None);

fn with_store<R>(save: bool, f: impl FnOnce(&mut Store) -> R) -> R {
    let mut guard = STORE.lock().unwrap_or_else(|e| e.into_inner());
    let path = config_path();
    let store = guard.get_or_insert_with(|| Store::load_file(&path));
    let out = f(store);
    if save {
        let _ = store.save_file(&path);
    }
    out
}

pub fn key_exists(path: &str) -> bool {
    let low = norm_key(path).to_ascii_lowercase();
    with_store(false, |s| s.sections.contains_key(&low))
}

pub fn ensure_key(path: &str) -> bool {
    let orig = norm_key(path);
    let low = orig.to_ascii_lowercase();
    with_store(true, |s| {
        s.sections.entry(low).or_insert_with(|| Section { name: orig, values: BTreeMap::new() });
        true
    })
}

pub fn get_string(path: &str, name: &str) -> Option<String> {
    let sec_low = norm_key(path).to_ascii_lowercase();
    let val_low = name.to_ascii_lowercase();
    with_store(false, |s| match s.sections.get(&sec_low)?.values.get(&val_low)?.1 {
        Value::Str(ref v) => Some(v.clone()),
        _ => None,
    })
}

pub fn get_dword(path: &str, name: &str) -> Option<u32> {
    let sec_low = norm_key(path).to_ascii_lowercase();
    let val_low = name.to_ascii_lowercase();
    with_store(false, |s| match s.sections.get(&sec_low)?.values.get(&val_low)?.1 {
        Value::Dword(v) => Some(v),
        _ => None,
    })
}

pub fn get_binary(path: &str, name: &str) -> Option<Vec<u8>> {
    let sec_low = norm_key(path).to_ascii_lowercase();
    let val_low = name.to_ascii_lowercase();
    with_store(false, |s| match s.sections.get(&sec_low)?.values.get(&val_low)?.1 {
        Value::Bin(ref v) => Some(v.clone()),
        _ => None,
    })
}

fn set_value(path: &str, name: &str, val: Value) -> bool {
    let orig = norm_key(path);
    let sec_low = orig.to_ascii_lowercase();
    let val_low = name.to_ascii_lowercase();
    with_store(true, |s| {
        let sec = s.sections.entry(sec_low).or_insert_with(|| Section { name: orig, values: BTreeMap::new() });
        sec.values.insert(val_low, (name.to_string(), val));
        true
    })
}

pub fn set_string(path: &str, name: &str, value: &str) -> bool {
    set_value(path, name, Value::Str(value.to_string()))
}

pub fn set_dword(path: &str, name: &str, value: u32) -> bool {
    set_value(path, name, Value::Dword(value))
}

pub fn set_binary(path: &str, name: &str, data: &[u8]) -> bool {
    set_value(path, name, Value::Bin(data.to_vec()))
}

pub fn delete_value(path: &str, name: &str) -> bool {
    let sec_low = norm_key(path).to_ascii_lowercase();
    let val_low = name.to_ascii_lowercase();
    with_store(true, |s| s.sections.get_mut(&sec_low).and_then(|sec| sec.values.remove(&val_low)).is_some())
}

pub fn copy_value(src_path: &str, from: &str, dst_path: &str, name: &str) -> bool {
    let src_low = norm_key(src_path).to_ascii_lowercase();
    let from_low = from.to_ascii_lowercase();
    let dst_orig = norm_key(dst_path);
    let dst_low = dst_orig.to_ascii_lowercase();
    let to_low = name.to_ascii_lowercase();
    with_store(true, |s| {
        let Some(val) = s.sections.get(&src_low).and_then(|sec| sec.values.get(&from_low)).map(|(_, v)| v.clone()) else {
            return false;
        };
        let sec = s.sections.entry(dst_low).or_insert_with(|| Section { name: dst_orig, values: BTreeMap::new() });
        sec.values.insert(to_low, (name.to_string(), val));
        true
    })
}

pub fn values(path: &str) -> Vec<(String, u32, String)> {
    let sec_low = norm_key(path).to_ascii_lowercase();
    with_store(false, |s| {
        let Some(sec) = s.sections.get(&sec_low) else {
            return Vec::new();
        };
        sec.values.values().map(|(k, v)| (k.clone(), v.reg_type(), v.display_text())).collect()
    })
}

pub fn delete_tree(path: &str) -> bool {
    let low = norm_key(path).to_ascii_lowercase();
    let prefix = format!("{low}\\");
    with_store(true, |s| {
        let before = s.sections.len();
        s.sections.retain(|k, _| k != &low && !k.starts_with(&prefix));
        s.sections.len() != before
    })
}

pub fn delete_key_if_empty(path: &str) -> bool {
    let low = norm_key(path).to_ascii_lowercase();
    let prefix = format!("{low}\\");
    with_store(true, |s| {
        if s.sections.keys().any(|k| k.starts_with(&prefix)) {
            return false;
        }
        s.sections.remove(&low).is_some()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_key_routing() {
        assert!(is_app_key(r"Software\BatteryHub"));
        assert!(is_app_key(r"Software\BatteryHub\Taskbar"));
        assert!(is_app_key(r"software\batteryhub\Taskbar\Names"));
        assert!(is_app_key(r"Software\WirelessBattery"));
        assert!(!is_app_key(r"Software\Microsoft\Windows\CurrentVersion\Run"));
        assert!(!is_app_key(r"Software\Microsoft\Windows\CurrentVersion\Explorer\Advanced"));
    }

    #[test]
    fn roundtrip_store_serialization() {
        let mut s = Store::default();
        let sec = s.sections.entry("software\\batteryhub\\taskbar".into()).or_insert_with(|| Section {
            name: r"Software\BatteryHub\Taskbar".into(),
            values: BTreeMap::new(),
        });
        sec.values.insert("language".into(), ("Language".into(), Value::Str("zh=CN\\line1\nline2".into())));
        sec.values.insert("refreshminutes".into(), ("RefreshMinutes".into(), Value::Dword(5)));
        sec.values.insert("blob".into(), ("Blob".into(), Value::Bin(vec![0x00, 0xAB, 0xFF])));

        let text = s.serialize();
        let back = Store::parse(&text);
        let bsec = back.sections.get("software\\batteryhub\\taskbar").unwrap();
        assert_eq!(bsec.values.get("language").unwrap().1, Value::Str("zh=CN\\line1\nline2".into()));
        assert_eq!(bsec.values.get("refreshminutes").unwrap().1, Value::Dword(5));
        assert_eq!(bsec.values.get("blob").unwrap().1, Value::Bin(vec![0x00, 0xAB, 0xFF]));
    }
}
