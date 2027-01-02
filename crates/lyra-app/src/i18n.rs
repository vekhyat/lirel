//! Lyra's own words in the user's language. `i18n/app/<id>.json` holds one catalog per language,
//! `i18n/locales.json` lists them, and the build script embeds them. English is the source: a
//! message another language lacks is shown in English.
//!
//! A key says where a message is used (`tray.show`), never what it reads, so rewording the
//! English breaks no translation. Element keys and saved settings never contain a message.

use std::borrow::Cow;

use lyra_core::{Album, Error, ReleaseDate};
use rune_i18n::{DateSkeleton, I18n, Key, NameWidth, TimeZone};

mod catalog {
    include!(concat!(env!("OUT_DIR"), "/i18n.rs"));
}
pub use catalog::{KEYS, PLURALS};

/// The language of headless runs and tests, whatever the computer's is.
pub const SOURCE: &str = "en";

/// A message's key, for tables that are `const`. A key that isn't in `en.json` fails the build.
macro_rules! msg {
    ($key:literal) => {{
        // Not `const { … }`, whose panic `cargo check` doesn't report.
        const KEY: ::rune_i18n::Key = ::rune_i18n::Key::named($crate::i18n::KEYS, $key);
        KEY
    }};
}

/// A message, with its `{{name}}` placeholders filled: `tr!("a.b")`, `tr!("a.b", name = x)`.
macro_rules! tr {
    ($key:literal) => {
        $crate::i18n::text(msg!($key))
    };
    ($key:literal, $($name:ident = $value:expr),+ $(,)?) => {
        $crate::i18n::translator().format(msg!($key), &[$((stringify!($name), &$value)),+])
    };
}

/// The form of a message for a number of things: `count.songs` is `count.songs.one`,
/// `count.songs.other` and whichever other forms the language has. More placeholders go after the
/// number.
macro_rules! tr_count {
    ($base:literal, $count:expr $(, $name:ident = $value:expr)* $(,)?) => {{
        const KEY: ::rune_i18n::PluralKey =
            ::rune_i18n::PluralKey::named($crate::i18n::PLURALS, $base);
        $crate::i18n::translator().plural_format(
            KEY,
            $count as u64,
            &[$((stringify!($name), &$value)),*],
        )
    }};
}

#[cfg(not(test))]
pub fn translator() -> &'static I18n {
    static I18N: I18n = I18n::new(&catalog::CATALOG);
    &I18N
}

/// Tests share a process, so each test thread has a language of its own.
#[cfg(test)]
pub fn translator() -> &'static I18n {
    thread_local! {
        static I18N: &'static I18n = Box::leak(Box::new(I18n::new(&catalog::CATALOG)));
    }
    I18N.with(|i18n| *i18n)
}

pub fn text(key: Key) -> &'static str {
    translator().text(key)
}

/// The English message, for text that is saved and must not change with the language.
pub fn source(key: Key) -> &'static str {
    translator().text_in(0, key)
}

/// [`error_text`] of an error that is still at hand.
pub fn error(err: &Error) -> String {
    error_text(&err.to_string()).into_owned()
}

/// What a [`lyra_core::Error`] printed, in the user's language. The player and Apple also write
/// messages of their own, which stay as they are.
pub fn error_text(msg: &str) -> Cow<'_, str> {
    let known = [
        (Error::Unauthorized, msg!("error.unauthorized")),
        (Error::SessionExpired, msg!("error.session_expired")),
        (Error::NotFound, msg!("error.not_found")),
        (Error::ReadOnly, msg!("error.playlist_read_only")),
        (Error::Conflict, msg!("error.playlist_changed")),
        (Error::Incomplete, msg!("error.playlist_incomplete")),
        (Error::NotConfirmed, msg!("error.pin_unconfirmed")),
        (Error::SongUnavailable, msg!("error.song_unavailable")),
        (Error::DownloadKey, msg!("error.download_key")),
    ];
    if let Some((_, key)) = known.iter().find(|(err, _)| err.to_string() == msg) {
        return text(*key).into();
    }
    match msg.strip_prefix("network: ") {
        Some(detail) => tr!("error.network", detail = detail).into(),
        None => msg.into(),
    }
}

/// `March 12, 2001`, `March 2001` or `2001`, whichever Apple's date has.
pub fn release_date(iso: &str) -> Option<String> {
    let date = ReleaseDate::parse(iso)?;
    let skeleton = match date {
        ReleaseDate { day: Some(_), .. } => DateSkeleton::YMMMMd,
        ReleaseDate { month: Some(_), .. } => DateSkeleton::YMMMM,
        _ => return Some(date.year.to_string()),
    };
    calendar(date, skeleton)
}

/// `Mar 12`, `Mar` or `2001`, for a narrow column.
pub fn release_date_short(iso: &str) -> Option<String> {
    let date = ReleaseDate::parse(iso)?;
    match (date.month, date.day) {
        (Some(_), Some(_)) => calendar(date, DateSkeleton::MMMd),
        (Some(month), None) => {
            let names = translator().month_names(NameWidth::Abbreviated);
            names.into_iter().nth(month as usize - 1)
        }
        _ => Some(date.year.to_string()),
    }
}

fn calendar(date: ReleaseDate, skeleton: DateSkeleton) -> Option<String> {
    let (month, day) = (date.month.unwrap_or(1), date.day.unwrap_or(1));
    let days = crate::play_stats::days_from_civil(date.year.into(), month, day)?;
    Some(translator().date(days * 86_400_000, skeleton, TimeZone::Utc))
}

pub fn album_release(album: &Album) -> Option<String> {
    let date = album.release_date.as_deref().and_then(release_date);
    date.or_else(|| album.release_year.map(|year| year.to_string()))
}

/// Changes with the language. Rune's `memo` doesn't see a message change, so a memo that shows
/// one has this in its version.
pub fn revision() -> u64 {
    translator().locale_revision()
}

/// Shows Lyra in the chosen language, or in the best match for the system's.
pub fn apply(language: Option<&str>) {
    let translator = translator();
    let locale = language
        .and_then(|id| translator.find_locale(id))
        .unwrap_or_else(|| {
            let system = rune_i18n::system_languages();
            translator.negotiate(system.iter().map(String::as_str))
        });
    translator.set_locale(locale);
    // Han characters take the shapes of the interface's language. Rune keeps this for the whole
    // process and lays out every window again, which would cut short other tests' animations.
    #[cfg(not(test))]
    {
        let info = translator.info();
        rune::text::set_language((info.id() != SOURCE).then_some(info.tag()));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};

    use rune_i18n::{Part, negotiate, parts, posix_languages};

    use super::*;

    type Messages = BTreeMap<String, String>;

    fn placeholders(message: &str) -> BTreeSet<&str> {
        parts(message)
            .filter_map(|part| match part {
                Part::Arg(name) => Some(name),
                Part::Text(_) => None,
            })
            .collect()
    }

    /// What the build doesn't report about a translation. A message it lacks is fine.
    fn problems(source: &Messages, translation: &Messages) -> Vec<String> {
        let mut found = Vec::new();
        for (key, message) in translation {
            // A language may have plural forms that English doesn't.
            let plural = key
                .rsplit_once('.')
                .filter(|(base, _)| PLURALS.contains(base))
                .map(|(base, _)| format!("{base}.other"));
            let Some(english) = source.get(key).or_else(|| source.get(plural.as_ref()?)) else {
                found.push(format!("{key}: not in en.json"));
                continue;
            };
            if message.trim().is_empty() {
                found.push(format!("{key}: empty"));
            }
            // "One song" may leave out the number.
            let (want, got) = (placeholders(english), placeholders(message));
            if !got.is_subset(&want) || (plural.is_none() && got != want) {
                found.push(format!("{key}: has {got:?}, English has {want:?}"));
            }
        }
        for base in PLURALS {
            let has = |form: &str| translation.contains_key(&format!("{base}.{form}"));
            if ["zero", "one", "two", "few", "many"].into_iter().any(has) && !has("other") {
                found.push(format!("{base}: no .other form"));
            }
        }
        found
    }

    fn messages(json: &str) -> Messages {
        serde_json::from_str(json).expect("an object of key to message")
    }

    #[test]
    fn every_translation_fits_the_english_catalog() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("i18n/app");
        let read = |id: &str| {
            let path = dir.join(format!("{id}.json"));
            messages(&std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("{path:?}: {e}")))
        };
        let source = read(SOURCE);
        let listed: Vec<&str> = translator()
            .locales()
            .iter()
            .map(|locale| locale.id())
            .filter(|id| !matches!(*id, "en-XA" | "ar-XB"))
            .collect();
        assert_eq!(listed[0], SOURCE);
        for id in &listed {
            assert_eq!(problems(&source, &read(id)), [""; 0], "{id}.json");
        }
        let files = std::fs::read_dir(&dir).unwrap().count();
        assert_eq!(files, listed.len(), "a catalog is missing in locales.json");
    }

    #[test]
    fn a_translation_with_mistakes_is_reported() {
        let source = messages(
            r#"{"a.b": "Lyra {{version}}", "count.songs.one": "{{count}} song", "count.songs.other": "{{count}} songs"}"#,
        );
        let ok = r#"{"a.b": "{{version}} aryL", "count.songs.few": "{{count}} s", "count.songs.one": "a song", "count.songs.other": "{{count}} ss"}"#;
        assert_eq!(problems(&source, &messages(ok)), [""; 0]);
        for (json, key) in [
            (r#"{"a.typo": "x"}"#, "a.typo"),
            (r#"{"a.b": "{{verison}}"}"#, "a.b"),
            (
                r#"{"a.b": " {{version}} ", "count.songs.few": "x"}"#,
                "count.songs",
            ),
            (r#"{"count.songs.other": " "}"#, "count.songs.other"),
        ] {
            let found = problems(&source, &messages(json));
            assert!(
                found.iter().any(|p| p.starts_with(key)),
                "{json}: {found:?}"
            );
        }
    }

    #[test]
    fn the_system_language_picks_the_right_script_or_english() {
        let supported = ["en", "zh-Hans"];
        let pick = |vars: &[(&str, &str)]| {
            let languages = posix_languages(|name| {
                let found = vars.iter().find(|(key, _)| *key == name);
                found.map(|(_, value)| value.to_string())
            });
            supported[negotiate(languages.iter().map(String::as_str), &supported).unwrap_or(0)]
        };
        for simplified in ["zh_CN.UTF-8", "zh_SG.UTF-8", "zh", "zh_Hans_HK"] {
            assert_eq!(pick(&[("LANG", simplified)]), "zh-Hans", "{simplified}");
        }
        for english in [
            "zh_TW.UTF-8",
            "zh_HK.UTF-8",
            "en_IN.UTF-8",
            "fr_FR",
            "C",
            "C.UTF-8",
            "",
        ] {
            assert_eq!(pick(&[("LANG", english)]), "en", "{english}");
        }
        assert_eq!(pick(&[]), "en");
        let messages_first = [("LANG", "zh_CN.UTF-8"), ("LC_MESSAGES", "en_US.UTF-8")];
        assert_eq!(pick(&messages_first), "en");
        let list = [("LANG", "en_US.UTF-8"), ("LANGUAGE", "fr:zh_CN:en")];
        assert_eq!(pick(&list), "zh-Hans");
    }

    #[test]
    fn a_choice_applies_and_a_language_this_build_lacks_is_not_an_error() {
        apply(Some("en-XA"));
        assert_ne!(tr!("nav.home"), "Home");
        assert!(tr_count!("count.songs", 3).contains('3'));
        apply(Some(SOURCE));
        assert_eq!(tr!("nav.home"), "Home");
        assert_eq!(tr_count!("count.songs", 1), "1 song");
        assert_eq!(tr_count!("count.songs", 0), "0 songs");
        apply(Some("tlh"));
    }

    #[test]
    fn errors_are_translated_and_their_details_kept() {
        let errors = [
            Error::Unauthorized,
            Error::SessionExpired,
            Error::NotFound,
            Error::ReadOnly,
            Error::Conflict,
            Error::Incomplete,
            Error::NotConfirmed,
            Error::SongUnavailable,
            Error::DownloadKey,
            Error::Network("HTTP 503".into()),
        ];
        for err in &errors {
            apply(Some(SOURCE));
            assert_eq!(error(err), err.to_string());
            apply(Some("zh-Hans"));
            assert_ne!(error(err), err.to_string());
        }
        assert!(error(errors.last().unwrap()).contains("HTTP 503"));
        let own = Error::Other("decoder: bad frame".into());
        assert_eq!(error(&own), "decoder: bad frame");
    }

    #[test]
    fn release_dates_follow_the_language() {
        let dates = ["2001-03-12T00:00:00Z", "2001-03", "2001"];
        for iso in dates {
            assert_eq!(release_date(iso), lyra_core::format_release_date(iso));
        }
        let short = |iso| release_date_short(iso).unwrap();
        assert_eq!(dates.map(short), ["Mar 12", "Mar", "2001"]);

        apply(Some("zh-Hans"));
        let long = |iso| release_date(iso).unwrap();
        assert_eq!(dates.map(long), ["2001年3月12日", "2001年三月", "2001"]);
        assert_eq!(dates.map(short), ["3月12日", "3月", "2001"]);
        for bad in ["2001-13-01", "2001-02-31", "2001-03-12-1", "nope", ""] {
            assert_eq!(release_date(bad), None, "{bad}");
            assert_eq!(release_date_short(bad), None, "{bad}");
        }
    }

    /// Draws every scene in both languages. Chinese may not leave a catalog message in English,
    /// and no element's key may depend on the language.
    #[test]
    fn every_scene_is_translated_and_keeps_its_keys() {
        use crate::app::{Lyra, Saved};

        // Genres and a shelf of the mock catalog that read like one of our messages.
        const FROM_APPLE: [&str; 7] = [
            "Classical",
            "Dance",
            "Electronic",
            "Jazz",
            "Pop",
            "Rock",
            "Top Songs",
        ];
        let read = |id: &str| {
            let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("i18n/app");
            messages(&std::fs::read_to_string(dir.join(format!("{id}.json"))).unwrap())
        };
        let chinese = read("zh-Hans");
        let english: BTreeSet<String> = read(SOURCE)
            .into_iter()
            .filter(|(key, message)| chinese.get(key).is_some_and(|other| other != message))
            .map(|(_, message)| message)
            .filter(|message| !FROM_APPLE.contains(&message.as_str()))
            .collect();
        let draw = |language: &str, scene: fn(&mut Lyra)| {
            apply(Some(language));
            let mut app = Lyra::new(crate::backend::Backend::mock(), Saved::default());
            app.sync = true;
            scene(&mut app);
            let env = rune::Env::default();
            let mut rt = rune::Runtime::new(app, crate::ui::view, (1440.0, 900.0), env);
            rt.frame(0.0);
            rt.frame(0.5);
            rt.elements()
        };
        let mut left = BTreeSet::new();
        for (name, scene) in crate::scenes::SCENES {
            let before = draw(SOURCE, *scene);
            let after = draw("zh-Hans", *scene);
            for text in after.iter().flat_map(|e| [&e.text, &e.label]).flatten() {
                if english.contains(text) {
                    left.insert(format!("{name}: {text}"));
                }
            }
            let keys = |elements: &[rune::ElementInfo]| -> BTreeSet<String> {
                elements.iter().filter_map(|e| e.key.clone()).collect()
            };
            let (before, after) = (keys(&before), keys(&after));
            let moved: Vec<_> = before.symmetric_difference(&after).collect();
            assert!(moved.is_empty(), "{name}: {moved:?}");
        }
        assert!(left.is_empty(), "{left:#?}");
    }
}
