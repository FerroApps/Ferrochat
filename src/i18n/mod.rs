//! UI translations: English source strings, Spanish catalog.
//!
//! Views wrap every user-visible literal in [`tr`]: `tr("Settings")`. English
//! is the source language, so `tr` returns the literal unchanged; any other
//! language looks it up in the catalog (`es.rs`) and falls back to the
//! English text when a key is missing. Placeholders use `{name}` and are
//! filled with [`trf`]: `trf(tr("Delete {count} messages?"), &[("count", &n)])`.
//! Whole sentences are translated with their placeholders, never glued from
//! fragments. Plurals are separate strings picked in code.
//!
//! The language is one process-wide atomic: `main` sets it from the saved
//! preference before the first view, and the settings page sets it on
//! change. iced re-runs `view` after each message, so the switch is live.
//! Tests and CI enforce the catalog: no duplicate keys, no empty values,
//! matching placeholders, and every `tr("…")` literal under `src/` exists.

mod es;

use std::collections::HashMap;
use std::fmt::Display;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU8, Ordering};

use serde::{Deserialize, Serialize};

/// A UI language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Lang {
    /// English (source language).
    #[default]
    En,
    /// Spanish.
    Es,
}

/// The saved preference: follow the system, or pin a language.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LangPref {
    /// Follow the environment (`FERRO_LANG`, then `LC_ALL`, `LC_MESSAGES`, `LANG`).
    #[default]
    System,
    /// English.
    En,
    /// Spanish.
    Es,
}

/// Current language: 0 = English, 1 = Spanish.
static LANG: AtomicU8 = AtomicU8::new(0);

/// Sets the language used by [`tr`] and [`trf`] from now on.
pub fn set_lang(lang: Lang) {
    LANG.store(
        match lang {
            Lang::En => 0,
            Lang::Es => 1,
        },
        Ordering::Relaxed,
    );
}

/// The language currently in use.
pub fn lang() -> Lang {
    match LANG.load(Ordering::Relaxed) {
        1 => Lang::Es,
        _ => Lang::En,
    }
}

/// `es` or `en`: what helper processes get as `FERRO_LANG`, so their
/// messages match the app's language.
pub fn lang_code() -> &'static str {
    match lang() {
        Lang::En => "en",
        Lang::Es => "es",
    }
}

/// Resolves a saved preference to a concrete language.
pub fn resolve(pref: LangPref) -> Lang {
    match pref {
        LangPref::En => Lang::En,
        LangPref::Es => Lang::Es,
        LangPref::System => system_lang(),
    }
}

/// The language of the environment.
///
/// `FERRO_LANG` (`es` or `en`) wins, for screenshots and tests. Otherwise the
/// first non-empty of `LC_ALL`, `LC_MESSAGES`, `LANG` decides: a value that
/// starts with `es` is Spanish, anything else English. Windows has no locale
/// lookup here (no Windows API crate is a direct dependency), so it uses the
/// same variables and falls back to English.
pub fn system_lang() -> Lang {
    if let Some(v) = std::env::var_os("FERRO_LANG") {
        match v.to_string_lossy().trim() {
            "es" => return Lang::Es,
            "en" => return Lang::En,
            _ => {}
        }
    }
    for var in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Some(value) = std::env::var_os(var) {
            let value = value.to_string_lossy();
            let value = value.trim();
            if !value.is_empty() {
                return if value.starts_with("es") {
                    Lang::Es
                } else {
                    Lang::En
                };
            }
        }
    }
    Lang::En
}

/// The Spanish catalog, built on first use.
fn spanish() -> &'static HashMap<&'static str, &'static str> {
    static MAP: OnceLock<HashMap<&'static str, &'static str>> = OnceLock::new();
    MAP.get_or_init(|| es::ES.iter().copied().collect())
}

/// Translates a source (English) string into the current language.
///
/// Missing catalog entries return the English text, so a new string never
/// shows an empty label; the source-scan test fails CI for them instead.
pub fn tr(s: &'static str) -> &'static str {
    translate(lang(), s)
}

/// [`tr`] for an explicit language.
pub fn translate(lang: Lang, s: &'static str) -> &'static str {
    match lang {
        Lang::En => s,
        Lang::Es => spanish().get(s).copied().unwrap_or(s),
    }
}

/// Like [`tr`] but fills `{name}` placeholders with the given values.
///
/// Placeholders without a matching argument are left as written.
pub fn trf(template: &str, args: &[(&str, &dyn Display)]) -> String {
    let mut out = template.to_string();
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), &value.to_string());
    }
    out
}

/// The `{name}` placeholders of a template, sorted (used by the catalog tests).
#[cfg(test)]
fn placeholders(s: &str) -> Vec<String> {
    let mut names = Vec::new();
    let mut rest = s;
    while let Some(open) = rest.find('{') {
        let after = &rest[open + 1..];
        match after.find('}') {
            Some(close) => {
                let name = &after[..close];
                if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    names.push(name.to_string());
                }
                rest = &after[close + 1..];
            }
            None => break,
        }
    }
    names.sort();
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;
    use std::path::{Path, PathBuf};

    #[test]
    fn no_duplicate_keys() {
        let mut seen = HashSet::new();
        for (key, _) in es::ES {
            assert!(seen.insert(*key), "duplicate catalog key: {key}");
        }
    }

    #[test]
    fn no_empty_values() {
        for (key, value) in es::ES {
            assert!(!value.trim().is_empty(), "empty translation for: {key}");
        }
    }

    #[test]
    fn placeholders_match() {
        for (key, value) in es::ES {
            assert_eq!(
                placeholders(key),
                placeholders(value),
                "placeholders differ for: {key}"
            );
        }
    }

    #[test]
    fn english_is_identity_and_spanish_translates() {
        // `translate` takes the language, so tests never touch the global one.
        assert_eq!(translate(Lang::En, "Settings"), "Settings");
        assert_eq!(translate(Lang::Es, "Settings"), "Ajustes");
        assert_eq!(
            translate(Lang::Es, "Not in the catalog"),
            "Not in the catalog"
        );
    }

    #[test]
    fn trf_fills_placeholders() {
        let n = 3;
        assert_eq!(
            trf("Delete {count} messages?", &[("count", &n)]),
            "Delete 3 messages?"
        );
        assert_eq!(trf("{a} and {b}", &[("a", &"x"), ("b", &"y")]), "x and y");
    }

    #[test]
    fn resolve_pins_and_system() {
        assert_eq!(resolve(LangPref::En), Lang::En);
        assert_eq!(resolve(LangPref::Es), Lang::Es);
    }

    /// Every `tr("…")` literal in the Rust sources must be in the catalog, so
    /// a new untranslated string fails here instead of showing English.
    #[test]
    fn every_tr_literal_is_translated() {
        let mut files = Vec::new();
        collect_rs(
            &Path::new(env!("CARGO_MANIFEST_DIR")).join("src"),
            &mut files,
        );
        let catalog: HashSet<&str> = es::ES.iter().map(|(k, _)| *k).collect();
        let mut missing = Vec::new();
        for file in &files {
            if file.components().any(|c| c.as_os_str() == "i18n") {
                continue;
            }
            let Ok(text) = std::fs::read_to_string(file) else {
                continue;
            };
            for literal in tr_literals(&text) {
                if !catalog.contains(literal.as_str()) {
                    missing.push(format!("{}: {literal}", file.display()));
                }
            }
        }
        assert!(
            missing.is_empty(),
            "untranslated tr() strings (add them to src/i18n/es.rs):\n{}",
            missing.join("\n")
        );
    }

    fn collect_rs(dir: &Path, out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                collect_rs(&path, out);
            } else if path.extension().is_some_and(|e| e == "rs") {
                out.push(path);
            }
        }
    }

    /// The string literals passed directly to `tr(`, with `\"`, `\\` and `\n` unescaped.
    fn tr_literals(text: &str) -> Vec<String> {
        let mut out = Vec::new();
        let bytes = text.as_bytes();
        let mut i = 0;
        while let Some(pos) = text[i..].find("tr(\"") {
            let at = i + pos;
            i = at + 4;
            let boundary = at == 0 || {
                let c = bytes[at - 1];
                !(c.is_ascii_alphanumeric() || c == b'_')
            };
            if !boundary {
                continue;
            }
            let mut lit = String::new();
            let mut chars = text[i..].chars().peekable();
            let mut consumed = 0;
            while let Some(c) = chars.next() {
                consumed += c.len_utf8();
                match c {
                    '"' => break,
                    '\\' => match chars.next() {
                        // Line continuation: the newline and the next line's indent go.
                        Some('\n') => {
                            consumed += 1;
                            while let Some(w) = chars.peek().copied().filter(|w| w.is_whitespace())
                            {
                                chars.next();
                                consumed += w.len_utf8();
                            }
                        }
                        Some(e) => {
                            consumed += e.len_utf8();
                            lit.push(match e {
                                'n' => '\n',
                                other => other,
                            });
                        }
                        None => break,
                    },
                    other => lit.push(other),
                }
            }
            i += consumed;
            out.push(lit);
        }
        out
    }
}
