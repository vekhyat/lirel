//! Storefront and catalog language (`GET /v1/storefronts/{id}`).

use std::{
    collections::HashMap,
    fs,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex},
};

use serde::{Deserialize, Serialize};

use crate::wire::RawStorefront;

const STOREFRONT_LANGUAGE_FILE: &str = "storefront-languages.json";
const STOREFRONT_LANGUAGE_VERSION: u32 = 1;

static SYSTEM_LANGUAGE_TAG: LazyLock<Option<String>> = LazyLock::new(|| {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Ok(raw) = std::env::var(key)
            && let Some(tag) = locale_to_bcp47(&raw)
        {
            return Some(tag);
        }
    }
    None
});

#[derive(Default)]
struct Languages {
    loaded: bool,
    system: Option<String>,
    entries: HashMap<String, String>,
}

#[derive(Serialize, Deserialize)]
struct LanguageFile {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    system: Option<String>,
    #[serde(default)]
    storefronts: HashMap<String, String>,
}

static STOREFRONT_LANGS: LazyLock<Mutex<Languages>> =
    LazyLock::new(|| Mutex::new(Languages::default()));

#[cfg(test)]
thread_local! {
    static TEST_CACHE_FILE: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
static TEST_CACHE_LOCK: Mutex<()> = Mutex::new(());

#[cfg(test)]
pub(crate) struct TestCacheFile {
    _lock: std::sync::MutexGuard<'static, ()>,
    previous: Option<PathBuf>,
}

#[cfg(test)]
impl Drop for TestCacheFile {
    fn drop(&mut self) {
        TEST_CACHE_FILE.with(|slot| *slot.borrow_mut() = self.previous.take());
        clear_memory();
    }
}

#[cfg(test)]
pub(crate) fn use_test_cache_file(path: PathBuf) -> TestCacheFile {
    let lock = TEST_CACHE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let previous = TEST_CACHE_FILE.with(|slot| slot.replace(Some(path)));
    clear_memory();
    TestCacheFile {
        _lock: lock,
        previous,
    }
}

#[cfg(test)]
pub(crate) fn clear_memory() {
    *crate::lock(&STOREFRONT_LANGS) = Languages::default();
}

fn cache_path() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(path) = TEST_CACHE_FILE.with(|slot| slot.borrow().clone()) {
        return Some(path);
    }
    Some(
        dirs::cache_dir()?
            .join("lyra")
            .join(STOREFRONT_LANGUAGE_FILE),
    )
}

fn normalize_storefront(storefront: &str) -> String {
    storefront.trim().to_ascii_lowercase()
}

fn decode_language_file(bytes: &[u8], system: Option<&str>) -> Option<HashMap<String, String>> {
    let file: LanguageFile = serde_json::from_slice(bytes).ok()?;
    if file.version != STOREFRONT_LANGUAGE_VERSION || file.system.as_deref() != system {
        return None;
    }
    let mut entries = HashMap::new();
    for (storefront, tag) in file.storefronts {
        let storefront = normalize_storefront(&storefront);
        let tag = tag.trim();
        if !storefront.is_empty() && !tag.is_empty() {
            entries.insert(storefront, tag.to_string());
        }
    }
    Some(entries)
}

fn encode_language_file(
    system: Option<&str>,
    entries: &HashMap<String, String>,
) -> Option<Vec<u8>> {
    serde_json::to_vec(&LanguageFile {
        version: STOREFRONT_LANGUAGE_VERSION,
        system: system.map(str::to_string),
        storefronts: entries.clone(),
    })
    .ok()
}

fn load_language_file(path: &Path, system: Option<&str>) -> HashMap<String, String> {
    fs::read(path)
        .ok()
        .and_then(|bytes| decode_language_file(&bytes, system))
        .unwrap_or_default()
}

fn write_language_file(
    path: &Path,
    system: Option<&str>,
    entries: &HashMap<String, String>,
) -> std::io::Result<()> {
    let bytes = encode_language_file(system, entries)
        .ok_or_else(|| std::io::Error::other("could not encode storefront languages"))?;
    lyra_core::files::write_private_cache(path, &bytes)
}

fn update_entries(
    entries: &mut HashMap<String, String>,
    stored_system: &mut Option<String>,
    system: Option<&str>,
    storefront: &str,
    tag: &str,
) -> bool {
    let mut changed = false;
    if stored_system.as_deref() != system {
        *stored_system = system.map(str::to_string);
        entries.clear();
        changed = true;
    }
    let storefront = normalize_storefront(storefront);
    let tag = tag.trim();
    if storefront.is_empty() || tag.is_empty() {
        return changed;
    }
    if entries.get(&storefront).map(String::as_str) != Some(tag) {
        entries.insert(storefront, tag.to_string());
        changed = true;
    }
    changed
}

impl Languages {
    /// Returns true when the system locale changed since this process loaded the cache.
    fn prepare(&mut self, system: Option<&str>) -> bool {
        if !self.loaded {
            self.loaded = true;
            self.system = system.map(str::to_string);
            self.entries = cache_path()
                .as_deref()
                .map(|path| load_language_file(path, system))
                .unwrap_or_default();
            return false;
        }
        if self.system.as_deref() == system {
            return false;
        }
        self.system = system.map(str::to_string);
        self.entries.clear();
        true
    }
}

pub(crate) fn cached_storefront_language(storefront: &str) -> Option<String> {
    let storefront = normalize_storefront(storefront);
    if storefront.is_empty() {
        return None;
    }
    let system = system_language_tag();
    let mut state = crate::lock(&STOREFRONT_LANGS);
    if state.prepare(system) {
        if let Some(path) = cache_path() {
            let _ = fs::remove_file(path);
        }
        return None;
    }
    state.entries.get(&storefront).cloned()
}

pub(crate) fn remember_storefront_language(storefront: &str, tag: &str) {
    let storefront = normalize_storefront(storefront);
    let tag = tag.trim();
    if storefront.is_empty() || tag.is_empty() {
        return;
    }
    let system = system_language_tag();
    let mut state = crate::lock(&STOREFRONT_LANGS);
    let state = &mut *state;
    let mut changed = state.prepare(system);
    if update_entries(
        &mut state.entries,
        &mut state.system,
        system,
        &storefront,
        tag,
    ) {
        changed = true;
    }
    if changed
        && let Some(path) = cache_path()
        && let Err(err) = write_language_file(&path, system, &state.entries)
    {
        log::warn!("storefront language cache write failed: {err}");
    }
}

pub(crate) struct Cache {
    pub storefront: String,
    pub tag: String,
}

pub(crate) fn resolve_storefront(
    configured: &str,
    signed_in: bool,
    account: Option<&str>,
) -> lyra_core::Result<String> {
    let configured = configured.trim();
    if !configured.is_empty() {
        return Ok(crate::encode_segment(configured));
    }
    if !signed_in {
        return Ok("us".into());
    }
    match account.map(str::trim).filter(|code| !code.is_empty()) {
        Some(code) => Ok(crate::encode_segment(code)),
        None => Err(lyra_core::Error::Other(
            "account storefront is not loaded".into(),
        )),
    }
}

/// `en_IN.UTF-8` → `en-IN`, `zh-Hans-CN` → `zh-Hans-CN`. `C` and `POSIX` are not language tags.
pub(crate) fn locale_to_bcp47(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() || raw.eq_ignore_ascii_case("C") || raw.eq_ignore_ascii_case("POSIX") {
        return None;
    }
    let token = raw.split(['.', '@']).next().unwrap_or("");
    let mut parts = token.split(['_', '-']).filter(|p| !p.is_empty());
    let lang = parts.next()?.to_ascii_lowercase();
    if lang.len() < 2 || !lang.bytes().all(|b| b.is_ascii_alphabetic()) {
        return None;
    }
    match parts.next() {
        Some(part) if part.len() == 4 && part.bytes().all(|b| b.is_ascii_alphabetic()) => {
            let mut chars = part.chars();
            let first = chars.next()?.to_ascii_uppercase();
            let script = format!("{first}{}", chars.as_str().to_ascii_lowercase());
            match parts.next() {
                Some(region)
                    if region.len() == 2 && region.bytes().all(|b| b.is_ascii_alphabetic()) =>
                {
                    Some(format!("{lang}-{script}-{}", region.to_ascii_uppercase()))
                }
                _ => Some(format!("{lang}-{script}")),
            }
        }
        Some(region) if region.len() == 2 && region.bytes().all(|b| b.is_ascii_alphabetic()) => {
            Some(format!("{lang}-{}", region.to_ascii_uppercase()))
        }
        _ => Some(lang),
    }
}

pub(crate) fn system_language_tag() -> Option<&'static str> {
    SYSTEM_LANGUAGE_TAG.as_deref()
}

pub(crate) fn fallback_language(storefront: &str) -> Option<&'static str> {
    Some(match storefront.trim().to_ascii_lowercase().as_str() {
        "us" => "en-US",
        "gb" | "ie" => "en-GB",
        "in" => "en-IN",
        "au" | "nz" => "en-AU",
        "ca" => "en-CA",
        "jp" => "ja-JP",
        "kr" => "ko-KR",
        "de" | "at" => "de-DE",
        "fr" => "fr-FR",
        "es" => "es-ES",
        "mx" => "es-MX",
        "br" => "pt-BR",
        "pt" => "pt-PT",
        "it" => "it-IT",
        "nl" => "nl-NL",
        "se" => "sv-SE",
        "no" => "no-NO",
        "dk" => "da-DK",
        "fi" => "fi-FI",
        "tw" => "zh-Hant-TW",
        "hk" => "zh-Hant-HK",
        "cn" => "zh-Hans-CN",
        "ru" => "ru-RU",
        "tr" => "tr-TR",
        _ => return None,
    })
}

pub(crate) fn language_from_storefront(
    system: Option<&str>,
    fallback: Option<&str>,
    sf: Option<&RawStorefront>,
) -> String {
    let default_tag = sf
        .and_then(|s| s.attributes.default_language_tag.as_deref())
        .or(fallback);
    let supported: Vec<&str> = sf
        .map(|s| {
            s.attributes
                .supported_language_tags
                .iter()
                .map(String::as_str)
                .collect()
        })
        .unwrap_or_default();
    pick_language(system, default_tag, &supported)
}

pub(crate) fn pick_language(
    system: Option<&str>,
    default_tag: Option<&str>,
    supported: &[&str],
) -> String {
    let system = system.map(str::trim).filter(|t| !t.is_empty());
    if !supported.is_empty() {
        if let Some(sys) = system {
            if let Some(&hit) = supported.iter().find(|t| same_tag(t, sys)) {
                return hit.to_string();
            }
            if let Some(&hit) = match_chinese_tag(sys, supported) {
                return hit.to_string();
            }
        }
        if let Some(def) = default_tag.map(str::trim).filter(|t| !t.is_empty()) {
            return def.to_string();
        }
    }
    if let Some(sys) = system {
        return sys.to_string();
    }
    default_tag
        .map(str::trim)
        .filter(|t| !t.is_empty())
        .unwrap_or("en-US")
        .to_string()
}

fn match_chinese_tag<'a>(sys: &str, supported: &'a [&'a str]) -> Option<&'a &'a str> {
    let norm = sys.trim().replace('_', "-").to_ascii_lowercase();
    let candidates: &[&str] = match norm.as_str() {
        "zh" | "zh-cn" | "zh-sg" | "zh-hans" | "zh-hans-cn" | "zh-hans-sg" => {
            &["zh-hans-cn", "zh-hans", "zh-cn"]
        }
        "zh-tw" | "zh-hant-tw" => &["zh-hant-tw", "zh-hant-hk", "zh-hant", "zh-tw"],
        "zh-hk" | "zh-mo" | "zh-hant" | "zh-hant-hk" | "zh-hant-mo" => {
            &["zh-hant-hk", "zh-hant-tw", "zh-hant", "zh-hk"]
        }
        _ => return None,
    };
    for cand in candidates {
        if let Some(hit) = supported.iter().find(|t| same_tag(t, cand)) {
            return Some(hit);
        }
    }
    None
}

fn same_tag(left: &str, right: &str) -> bool {
    let (l, r) = (left.trim().as_bytes(), right.trim().as_bytes());
    l.len() == r.len()
        && l.iter().zip(r.iter()).all(|(&a, &b)| {
            let norm = |c: u8| {
                if c == b'_' {
                    b'-'
                } else {
                    c.to_ascii_lowercase()
                }
            };
            norm(a) == norm(b)
        })
}

/// The language of `tag` and the script it is written in, such as `en-Latn`. Apple gives the
/// pronunciation of lyrics that are in another script.
pub(crate) fn language_script(tag: &str) -> String {
    let mut parts = tag.split(['-', '_']);
    let language = parts.next().unwrap_or_default().to_ascii_lowercase();
    let script = parts.find(|p| p.len() == 4).unwrap_or(match &*language {
        "ja" => "Kana",
        "ko" => "Hang",
        "zh" => "Hans",
        "ar" | "fa" => "Arab",
        "ur" => "Aran",
        "be" | "bg" | "kk" | "mk" | "ru" | "sr" | "uk" => "Cyrl",
        "hi" | "mr" | "ne" => "Deva",
        "bn" => "Beng",
        "pa" => "Guru",
        "gu" => "Gujr",
        "ta" => "Taml",
        "te" => "Telu",
        "kn" => "Knda",
        "ml" => "Mlym",
        "th" => "Thai",
        "he" => "Hebr",
        "el" => "Grek",
        _ => "Latn",
    });
    format!("{language}-{script}")
}

pub(crate) fn catalog_pairs<'a>(
    tag: &'a str,
    query: &[(&'a str, &'a str)],
) -> Vec<(&'a str, &'a str)> {
    let mut pairs = Vec::with_capacity(query.len() + 1);
    if !tag.is_empty() {
        pairs.push(("l", tag));
    }
    pairs.extend(query.iter().copied().filter(|&(k, _)| k != "l"));
    pairs
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn storefront_language_cache_is_scoped_to_locale_and_storefront() {
        let mut entries = HashMap::new();
        let mut system = None;
        assert!(update_entries(
            &mut entries,
            &mut system,
            Some("en-US"),
            "in",
            "en-IN"
        ));
        assert!(!update_entries(
            &mut entries,
            &mut system,
            Some("en-US"),
            "IN",
            " en-IN "
        ));
        assert_eq!(entries.get("in").map(String::as_str), Some("en-IN"));
        assert_eq!(entries.get("us"), None);

        let bytes = encode_language_file(Some("en-US"), &entries).unwrap();
        assert_eq!(
            decode_language_file(&bytes, Some("en-US"))
                .unwrap()
                .get("in")
                .map(String::as_str),
            Some("en-IN")
        );
        assert!(
            decode_language_file(&bytes, Some("en-GB")).is_none(),
            "a changed system locale invalidates the persisted language"
        );
        assert!(decode_language_file(b"not json", Some("en-US")).is_none());

        assert!(update_entries(
            &mut entries,
            &mut system,
            Some("en-US"),
            "us",
            "en-US"
        ));
        assert_eq!(entries.get("in").map(String::as_str), Some("en-IN"));
        assert_eq!(entries.get("us").map(String::as_str), Some("en-US"));

        let mut memory = entries;
        let mut memory_system = system;
        assert!(update_entries(
            &mut memory,
            &mut memory_system,
            Some("hi-IN"),
            "in",
            "hi-IN"
        ));
        assert_eq!(
            memory.len(),
            1,
            "a changed system locale clears the old storefront selection"
        );
        assert_eq!(memory.get("in").map(String::as_str), Some("hi-IN"));
    }

    #[test]
    fn storefront_language_survives_restart_and_ignores_other_storefronts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storefront-languages.json");
        let _guard = use_test_cache_file(path.clone());
        remember_storefront_language("IN", "hi-IN");
        assert_eq!(cached_storefront_language("in").as_deref(), Some("hi-IN"));
        assert_eq!(cached_storefront_language("gb"), None, "storefront changed");
        assert!(path.exists());

        clear_memory();
        assert_eq!(
            cached_storefront_language("in").as_deref(),
            Some("hi-IN"),
            "a new process reads the persisted language"
        );

        fs::write(&path, b"damaged").unwrap();
        clear_memory();
        assert_eq!(cached_storefront_language("in"), None);
    }

    #[test]
    fn a_language_has_a_script() {
        for (tag, expected) in [
            ("en-IN", "en-Latn"),
            ("hi-IN", "hi-Deva"),
            ("zh-Hant-TW", "zh-Hant"),
            ("ja", "ja-Kana"),
        ] {
            assert_eq!(language_script(tag), expected);
        }
    }
    use crate::wire::ApiPage;

    #[test]
    fn storefront_does_not_invent_us_for_a_signed_in_account() {
        assert_eq!(resolve_storefront("", false, None).unwrap(), "us");
        assert_eq!(resolve_storefront("  in ", true, Some("us")).unwrap(), "in");
        assert_eq!(resolve_storefront("", true, Some("gb")).unwrap(), "gb");
        let missing = resolve_storefront("", true, None).unwrap_err();
        assert!(missing.to_string().contains("storefront"));
        assert_eq!(
            resolve_storefront("", true, Some("  "))
                .unwrap_err()
                .to_string(),
            missing.to_string()
        );
    }

    #[test]
    fn locale_tags_follow_the_storefront_list() {
        assert_eq!(locale_to_bcp47("en_IN.UTF-8").as_deref(), Some("en-IN"));
        assert_eq!(locale_to_bcp47("en-us").as_deref(), Some("en-US"));
        assert_eq!(locale_to_bcp47("fr").as_deref(), Some("fr"));
        assert_eq!(locale_to_bcp47("C"), None);
        assert_eq!(locale_to_bcp47("POSIX"), None);
        assert_eq!(locale_to_bcp47(""), None);

        let supported = ["en-GB", "hi-IN"];
        assert_eq!(
            pick_language(Some("hi_IN"), Some("en-GB"), &supported),
            "hi-IN"
        );
        assert_eq!(
            pick_language(Some("fr-FR"), Some("en-GB"), &supported),
            "en-GB"
        );
        assert_eq!(pick_language(None, Some("en-GB"), &supported), "en-GB");
        assert_eq!(pick_language(Some("hi-IN"), None, &[]), "hi-IN");
        assert_eq!(pick_language(None, Some("ja-JP"), &[]), "ja-JP");
        assert_eq!(locale_to_bcp47("zh_CN.UTF-8").as_deref(), Some("zh-CN"));
        assert_eq!(locale_to_bcp47("zh-Hans-CN").as_deref(), Some("zh-Hans-CN"));
        let us_supported = ["en-US", "es-MX", "zh-Hans-CN", "zh-Hant-TW"];
        assert_eq!(
            pick_language(Some("zh-CN"), Some("en-US"), &us_supported),
            "zh-Hans-CN"
        );
        assert_eq!(
            pick_language(Some("zh-TW"), Some("en-US"), &us_supported),
            "zh-Hant-TW"
        );
        assert_eq!(
            pick_language(Some("zh-Hans-SG"), Some("en-US"), &us_supported),
            "zh-Hans-CN"
        );
        assert_eq!(
            pick_language(Some("zh-Hant-MO"), Some("en-US"), &us_supported),
            "zh-Hant-TW"
        );
        assert_eq!(fallback_language("jp"), Some("ja-JP"));
        assert_eq!(fallback_language("zz"), None);
    }

    #[test]
    fn storefront_resource_picks_a_supported_language() {
        let page: ApiPage<RawStorefront> =
            serde_json::from_str(&crate::fixture("storefront.json")).unwrap();
        let sf = page.data.first();
        assert_eq!(
            language_from_storefront(Some("hi-IN"), Some("en-US"), sf),
            "hi-IN"
        );
        assert_eq!(
            language_from_storefront(Some("fr-FR"), Some("en-US"), sf),
            "en-GB"
        );
        assert_eq!(language_from_storefront(None, Some("en-US"), sf), "en-GB");
    }

    #[test]
    fn catalog_queries_send_l_and_ignore_a_caller_language() {
        let pairs = catalog_pairs(
            "hi-IN",
            &[("term", "daft"), ("l", "en-US"), ("limit", "25")],
        );
        assert_eq!(
            pairs,
            vec![("l", "hi-IN"), ("term", "daft"), ("limit", "25")]
        );
    }
}
