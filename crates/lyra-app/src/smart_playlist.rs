//! Rule-based Smart Playlists: data model, pure track evaluator, starter presets,
//! and the [`StateFile`] they are kept in (`~/.config/lyra/smart-playlists.json`).

use std::borrow::Cow;
use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;

use lyra_core::Track;
use lyra_core::files::StateFile;
use rune_i18n::Key;
use serde::{Deserialize, Serialize};

use crate::i18n;
use crate::play_stats::parse_iso8601_unix;

const FILE_NAME: &str = "smart-playlists.json";
const SECS_PER_DAY: u64 = 86_400;

/// Whether a track must satisfy every rule (`All`) or at least one (`Any`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MatchMode {
    #[default]
    All,
    Any,
}

impl MatchMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::All => tr!("smart.all_rules"),
            Self::Any => tr!("smart.any_rule"),
        }
    }

    pub fn summary_prefix(self) -> &'static str {
        match self {
            Self::All => tr!("smart.all_of"),
            Self::Any => tr!("smart.any_of"),
        }
    }
}

/// A track attribute that a [`SmartRule`] can inspect.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RuleField {
    #[default]
    Title,
    Artist,
    Album,
    Genre,
    ReleaseYear,
    DurationSecs,
    DateAddedDays,
    PlayCount,
    Favorite,
    Explicit,
    Lossless,
    HiResLossless,
    DolbyAtmos,
}

impl RuleField {
    pub const ALL: [RuleField; 13] = [
        Self::Title,
        Self::Artist,
        Self::Album,
        Self::Genre,
        Self::ReleaseYear,
        Self::DurationSecs,
        Self::DateAddedDays,
        Self::PlayCount,
        Self::Favorite,
        Self::Explicit,
        Self::Lossless,
        Self::HiResLossless,
        Self::DolbyAtmos,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::Title => "title",
            Self::Artist => "artist",
            Self::Album => "album",
            Self::Genre => "genre",
            Self::ReleaseYear => "release-year",
            Self::DurationSecs => "duration-secs",
            Self::DateAddedDays => "date-added-days",
            Self::PlayCount => "play-count",
            Self::Favorite => "favorite",
            Self::Explicit => "explicit",
            Self::Lossless => "lossless",
            Self::HiResLossless => "hi-res-lossless",
            Self::DolbyAtmos => "dolby-atmos",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Title => tr!("label.title"),
            Self::Artist => tr!("label.artist"),
            Self::Album => tr!("label.album"),
            Self::Genre => tr!("label.genre"),
            Self::ReleaseYear => tr!("smart.field_year"),
            Self::DurationSecs => tr!("smart.field_duration"),
            Self::DateAddedDays => tr!("smart.field_added"),
            Self::PlayCount => tr!("smart.field_plays"),
            Self::Favorite => tr!("smart.field_favorite"),
            Self::Explicit => tr!("label.explicit"),
            Self::Lossless => tr!("label.lossless"),
            Self::HiResLossless => tr!("label.hi_res_lossless"),
            Self::DolbyAtmos => tr!("label.atmos"),
        }
    }

    pub fn short_label(self) -> &'static str {
        match self {
            Self::DurationSecs => tr!("label.duration"),
            Self::DateAddedDays => tr!("label.date_added"),
            other => other.label(),
        }
    }

    /// Operators valid for this field, used by the rule-builder UI.
    pub const fn valid_ops(self) -> &'static [RuleOp] {
        match self {
            Self::Title | Self::Artist | Self::Album | Self::Genre => &[
                RuleOp::Contains,
                RuleOp::NotContains,
                RuleOp::Equals,
                RuleOp::NotEquals,
            ],
            Self::DateAddedDays => &[
                RuleOp::WithinDays,
                RuleOp::OlderThanDays,
                RuleOp::LessThan,
                RuleOp::GreaterThan,
                RuleOp::Equals,
            ],
            Self::ReleaseYear | Self::DurationSecs | Self::PlayCount => {
                &[RuleOp::GreaterThan, RuleOp::LessThan, RuleOp::Equals]
            }
            Self::Favorite
            | Self::Explicit
            | Self::Lossless
            | Self::HiResLossless
            | Self::DolbyAtmos => &[RuleOp::IsTrue, RuleOp::IsFalse],
        }
    }

    /// Sensible initial operator when the user switches a rule to this field.
    pub const fn default_op(self) -> RuleOp {
        match self {
            Self::Title | Self::Artist | Self::Album | Self::Genre => RuleOp::Contains,
            Self::DateAddedDays => RuleOp::WithinDays,
            Self::ReleaseYear | Self::DurationSecs | Self::PlayCount => RuleOp::GreaterThan,
            Self::Favorite
            | Self::Explicit
            | Self::Lossless
            | Self::HiResLossless
            | Self::DolbyAtmos => RuleOp::IsTrue,
        }
    }

    pub const fn is_boolean(self) -> bool {
        matches!(
            self,
            Self::Favorite
                | Self::Explicit
                | Self::Lossless
                | Self::HiResLossless
                | Self::DolbyAtmos
        )
    }

    pub fn value_placeholder(self) -> Cow<'static, str> {
        match self {
            Self::Title => tr!("smart.eg_title").into(),
            Self::Artist => tr!("smart.eg_artist").into(),
            Self::Album => tr!("smart.eg_album").into(),
            Self::Genre => tr!("smart.eg_genre").into(),
            Self::ReleaseYear => tr!("smart.eg_value", value = 2024).into(),
            Self::DurationSecs => tr!("smart.eg_value", value = 180).into(),
            Self::DateAddedDays => tr!("smart.eg_value", value = 30).into(),
            Self::PlayCount => tr!("smart.eg_value", value = 5).into(),
            Self::Favorite
            | Self::Explicit
            | Self::Lossless
            | Self::HiResLossless
            | Self::DolbyAtmos => "".into(),
        }
    }
}

/// Comparison operator for a [`SmartRule`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RuleOp {
    #[default]
    Contains,
    NotContains,
    Equals,
    NotEquals,
    GreaterThan,
    LessThan,
    WithinDays,
    OlderThanDays,
    IsTrue,
    IsFalse,
}

impl RuleOp {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Contains => "contains",
            Self::NotContains => "not-contains",
            Self::Equals => "equals",
            Self::NotEquals => "not-equals",
            Self::GreaterThan => "greater-than",
            Self::LessThan => "less-than",
            Self::WithinDays => "within-days",
            Self::OlderThanDays => "older-than-days",
            Self::IsTrue => "is-true",
            Self::IsFalse => "is-false",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Contains => tr!("smart.op_contains"),
            Self::NotContains => tr!("smart.op_not_contains"),
            Self::Equals => tr!("smart.op_equals"),
            Self::NotEquals => tr!("smart.op_not_equals"),
            Self::GreaterThan => tr!("smart.op_greater"),
            Self::LessThan => tr!("smart.op_less"),
            Self::WithinDays => tr!("smart.op_within"),
            Self::OlderThanDays => tr!("smart.op_older"),
            Self::IsTrue => tr!("smart.op_true"),
            Self::IsFalse => tr!("smart.op_false"),
        }
    }

    pub const fn needs_value(self) -> bool {
        !matches!(self, Self::IsTrue | Self::IsFalse)
    }
}

/// One predicate inside a [`SmartPlaylist`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SmartRule {
    pub field: RuleField,
    pub op: RuleOp,
    #[serde(default)]
    pub value: String,
}

impl SmartRule {
    pub fn new(field: RuleField, op: RuleOp, value: impl Into<String>) -> Self {
        Self {
            field,
            op,
            value: value.into(),
        }
    }

    /// Validates this rule's value before saving a Smart Playlist.
    /// Rejects blank text values and invalid numeric/duration values instead of silently
    /// matching everything or nothing.
    pub fn validate(&self) -> Option<String> {
        let v = self.value.trim();
        match self.field {
            RuleField::Title | RuleField::Artist | RuleField::Album | RuleField::Genre => {
                if self.op.needs_value() && v.is_empty() {
                    return Some(tr!("smart.need_value", field = self.field.label()));
                }
            }
            RuleField::ReleaseYear => {
                let valid = parse_u64(v).is_some_and(|y| (1000..=2999).contains(&y));
                if !valid {
                    return Some(tr!("smart.need_year").into());
                }
            }
            RuleField::DurationSecs => {
                if parse_duration_secs(v).is_none() {
                    return Some(tr!("smart.need_duration").into());
                }
            }
            RuleField::DateAddedDays => {
                if parse_u64(v).is_none() {
                    return Some(tr!("smart.need_days").into());
                }
            }
            RuleField::PlayCount => {
                if parse_u64(v).is_none() {
                    return Some(tr!("smart.need_plays").into());
                }
            }
            RuleField::Favorite
            | RuleField::Explicit
            | RuleField::Lossless
            | RuleField::HiResLossless
            | RuleField::DolbyAtmos => {
                if self.op.needs_value() && parse_bool(v).is_none() {
                    return Some(tr!("smart.need_bool", field = self.field.label()));
                }
            }
        }
        None
    }

    pub fn matches(&self, track: &Track, ctx: &EvalContext<'_>) -> bool {
        match self.field {
            RuleField::Title => eval_text(&track.title, self.op, &self.value),
            RuleField::Artist => eval_text(&track.artist, self.op, &self.value),
            RuleField::Album => eval_text(&track.album, self.op, &self.value),
            RuleField::Genre => {
                eval_text(track.genre.as_deref().unwrap_or(""), self.op, &self.value)
            }
            RuleField::ReleaseYear => {
                let Some(year) = parse_release_year(track.release_date.as_deref()) else {
                    return false;
                };
                let Some(target) = parse_u64(&self.value) else {
                    return false;
                };
                eval_u64(year, self.op, target)
            }
            RuleField::DurationSecs => {
                let Some(target) = parse_duration_secs(&self.value) else {
                    return false;
                };
                eval_u64(track.duration_ms / 1000, self.op, target)
            }
            RuleField::DateAddedDays => {
                let Some(added_unix) = track.date_added.as_deref().and_then(parse_iso8601_unix)
                else {
                    return false;
                };
                let Some(target_days) = parse_u64(&self.value) else {
                    return false;
                };
                let age_secs = ctx.now_unix.saturating_sub(added_unix);
                let age_days = age_secs / SECS_PER_DAY;
                let window_secs = target_days.saturating_mul(SECS_PER_DAY);
                match self.op {
                    RuleOp::WithinDays => age_secs <= window_secs,
                    RuleOp::OlderThanDays => age_secs > window_secs,
                    RuleOp::LessThan => age_secs < window_secs,
                    RuleOp::GreaterThan => age_secs > window_secs,
                    RuleOp::Equals => age_days == target_days,
                    RuleOp::NotEquals => age_days != target_days,
                    _ => false,
                }
            }
            RuleField::PlayCount => {
                let Some(target) = parse_u64(&self.value) else {
                    return false;
                };
                let count = u64::from(ctx.play_counts.get(&track.id).copied().unwrap_or(0));
                eval_u64(count, self.op, target)
            }
            RuleField::Favorite => eval_bool(
                ctx.favorites.contains(track.id.trim()),
                self.op,
                &self.value,
            ),
            RuleField::Explicit => eval_bool(track.explicit, self.op, &self.value),
            RuleField::Lossless => eval_bool(track.traits.lossless, self.op, &self.value),
            RuleField::HiResLossless => {
                eval_bool(track.traits.hi_res_lossless, self.op, &self.value)
            }
            RuleField::DolbyAtmos => eval_bool(track.traits.atmos, self.op, &self.value),
        }
    }

    pub fn summary(&self) -> String {
        let v = self.value.trim();
        if self.field.is_boolean() {
            return match self.op {
                RuleOp::IsTrue => self.field.label().to_string(),
                RuleOp::IsFalse => tr!("smart.rule_not", field = self.field.label()),
                other => format!("{} {}", self.field.label(), other.label()),
            };
        }
        if self.field == RuleField::DateAddedDays {
            let days = parse_u64(v).unwrap_or(0);
            return match self.op {
                RuleOp::WithinDays => tr_count!("smart.added_within", days, count = v),
                RuleOp::OlderThanDays => tr_count!("smart.added_over", days, count = v),
                RuleOp::LessThan => tr_count!("smart.added_compare", days, sign = '<', count = v),
                RuleOp::GreaterThan => {
                    tr_count!("smart.added_compare", days, sign = '>', count = v)
                }
                RuleOp::Equals => tr_count!("smart.added_compare", days, sign = '=', count = v),
                other => tr!("smart.rule_added_other", op = other.label(), value = v),
            };
        }
        let field = self.field.short_label();
        let amount = if self.field == RuleField::DurationSecs && !v.contains(':') && !v.is_empty() {
            Cow::Owned(tr!("smart.seconds", seconds = v))
        } else {
            Cow::Borrowed(v)
        };
        match self.op {
            RuleOp::Contains => tr!("smart.rule_contains", field = field, value = v),
            RuleOp::NotContains => tr!("smart.rule_not_contains", field = field, value = v),
            RuleOp::Equals
                if matches!(
                    self.field,
                    RuleField::Title | RuleField::Artist | RuleField::Album | RuleField::Genre
                ) =>
            {
                tr!("smart.rule_is", field = field, value = v)
            }
            RuleOp::NotEquals => tr!("smart.rule_is_not", field = field, value = v),
            RuleOp::GreaterThan => format!("{field} > {amount}"),
            RuleOp::LessThan => format!("{field} < {amount}"),
            RuleOp::Equals => format!("{field} = {amount}"),
            other => format!("{field} {} {v}", other.label()),
        }
    }
}

/// Sort key used to order evaluated smart playlist tracks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum SmartSort {
    #[default]
    DateAdded,
    Title,
    Artist,
    Album,
    ReleaseYear,
    Duration,
    PlayCount,
}

impl SmartSort {
    pub const ALL: [SmartSort; 7] = [
        Self::DateAdded,
        Self::Title,
        Self::Artist,
        Self::Album,
        Self::ReleaseYear,
        Self::Duration,
        Self::PlayCount,
    ];

    pub const fn id(self) -> &'static str {
        match self {
            Self::DateAdded => "date-added",
            Self::Title => "title",
            Self::Artist => "artist",
            Self::Album => "album",
            Self::ReleaseYear => "release-year",
            Self::Duration => "duration",
            Self::PlayCount => "play-count",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::DateAdded => tr!("label.date_added"),
            Self::Title => tr!("label.title"),
            Self::Artist => tr!("label.artist"),
            Self::Album => tr!("label.album"),
            Self::ReleaseYear => tr!("smart.field_year"),
            Self::Duration => tr!("label.duration"),
            Self::PlayCount => tr!("smart.field_plays"),
        }
    }
}

/// Optional cap and ordering applied after rules filter the library.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SmartLimit {
    pub max_tracks: usize,
    #[serde(default)]
    pub sort_by: SmartSort,
    #[serde(default = "default_true")]
    pub descending: bool,
}

fn default_true() -> bool {
    true
}

/// Dynamic rule-based playlist stored locally in JSON.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct SmartPlaylist {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub match_mode: MatchMode,
    #[serde(default)]
    pub rules: Vec<SmartRule>,
    #[serde(default)]
    pub limit: Option<SmartLimit>,
}

/// External runtime context supplied when evaluating a [`SmartPlaylist`].
pub struct EvalContext<'a> {
    pub favorites: &'a HashSet<String>,
    pub play_counts: &'a HashMap<String, u32>,
    pub now_unix: u64,
}

impl SmartPlaylist {
    /// Evaluates rules against `tracks`, deduplicates by track ID, sorts, and truncates to `limit`.
    pub fn evaluate(&self, tracks: &[Track], ctx: &EvalContext<'_>) -> Vec<Track> {
        let mut seen = HashSet::with_capacity(tracks.len());
        let mut matched: Vec<Track> = tracks
            .iter()
            .filter(|track| {
                if !track.id.is_empty() && !seen.insert(track.id.as_str()) {
                    return false;
                }
                if self.rules.is_empty() {
                    return true;
                }
                match self.match_mode {
                    MatchMode::All => self.rules.iter().all(|rule| rule.matches(track, ctx)),
                    MatchMode::Any => self.rules.iter().any(|rule| rule.matches(track, ctx)),
                }
            })
            .cloned()
            .collect();

        let (sort_by, descending) = match &self.limit {
            Some(limit) => (limit.sort_by, limit.descending),
            None => (SmartSort::DateAdded, true),
        };
        sort_tracks(&mut matched, sort_by, descending, ctx);

        if let Some(limit) = &self.limit {
            matched.truncate(limit.max_tracks);
        }
        matched
    }

    /// The name in the interface's language, for a starter playlist the user hasn't renamed.
    pub fn shown_name(&self) -> &str {
        match starter_text(&self.id) {
            Some([name, _]) if self.name == i18n::source(name) => i18n::text(name),
            _ => &self.name,
        }
    }

    /// The description, as [`Self::shown_name`].
    pub fn shown_description(&self) -> &str {
        match starter_text(&self.id) {
            Some([_, note]) if self.description == i18n::source(note) => i18n::text(note),
            _ => &self.description,
        }
    }

    /// Human-readable one-line summary of the active rules and optional limit.
    fn format_rules(&self, include_single_prefix: bool) -> String {
        if self.rules.is_empty() {
            return tr!("smart.all_songs").to_string();
        }
        let parts: Vec<String> = self.rules.iter().map(SmartRule::summary).collect();
        if !include_single_prefix && parts.len() == 1 {
            parts.into_iter().next().unwrap_or_default()
        } else {
            format!(
                "{}: {}",
                self.match_mode.summary_prefix(),
                parts.join(" · ")
            )
        }
    }

    /// Concise human-readable description of just the rule conditions (omits redundant
    /// `All of:` / `Any of:` prefix for single-rule playlists).
    pub fn rules_summary(&self) -> String {
        self.format_rules(false)
    }

    /// Concise description of the optional track cap and sort order (`Limit 100 · Date Added ↓`).
    pub fn limit_summary(&self) -> Option<String> {
        let limit = self.limit.as_ref()?;
        let arrow = if limit.descending { "↓" } else { "↑" };
        Some(tr!(
            "smart.limit",
            count = limit.max_tracks,
            order = limit.sort_by.label(),
            arrow = arrow
        ))
    }

    pub fn summary(&self) -> String {
        let mut text = self.format_rules(true);
        if let Some(limit) = &self.limit {
            let dir = if limit.descending {
                tr!("smart.desc")
            } else {
                tr!("smart.asc")
            };
            text.push_str(&tr!(
                "smart.limit_long",
                count = limit.max_tracks,
                order = limit.sort_by.label(),
                direction = dir
            ));
        }
        text
    }
}

/// The name and description of a starter playlist, by its id.
fn starter_text(id: &str) -> Option<[Key; 2]> {
    Some(match id {
        "smart-recent-30" => [
            msg!("smart.default_recent"),
            msg!("smart.default_recent_note"),
        ],
        "smart-lossless" => [
            msg!("smart.default_lossless"),
            msg!("smart.default_lossless_note"),
        ],
        "smart-atmos" => [msg!("label.atmos"), msg!("smart.default_atmos_note")],
        "smart-favorites" => [
            msg!("smart.default_favorites"),
            msg!("smart.default_favorites_note"),
        ],
        _ => return None,
    })
}

/// Starter smart playlists populated on first run. They are saved in English; see
/// [`SmartPlaylist::shown_name`].
pub fn default_smart_playlists() -> Vec<SmartPlaylist> {
    vec![
        SmartPlaylist {
            id: "smart-recent-30".into(),
            name: i18n::source(msg!("smart.default_recent")).into(),
            description: i18n::source(msg!("smart.default_recent_note")).into(),
            match_mode: MatchMode::All,
            rules: vec![SmartRule::new(
                RuleField::DateAddedDays,
                RuleOp::WithinDays,
                "30",
            )],
            limit: Some(SmartLimit {
                max_tracks: 100,
                sort_by: SmartSort::DateAdded,
                descending: true,
            }),
        },
        SmartPlaylist {
            id: "smart-lossless".into(),
            name: i18n::source(msg!("smart.default_lossless")).into(),
            description: i18n::source(msg!("smart.default_lossless_note")).into(),
            match_mode: MatchMode::Any,
            rules: vec![
                SmartRule::new(RuleField::Lossless, RuleOp::IsTrue, ""),
                SmartRule::new(RuleField::HiResLossless, RuleOp::IsTrue, ""),
            ],
            limit: None,
        },
        SmartPlaylist {
            id: "smart-atmos".into(),
            name: i18n::source(msg!("label.atmos")).into(),
            description: i18n::source(msg!("smart.default_atmos_note")).into(),
            match_mode: MatchMode::All,
            rules: vec![SmartRule::new(RuleField::DolbyAtmos, RuleOp::IsTrue, "")],
            limit: None,
        },
        SmartPlaylist {
            id: "smart-favorites".into(),
            name: i18n::source(msg!("smart.default_favorites")).into(),
            description: i18n::source(msg!("smart.default_favorites_note")).into(),
            match_mode: MatchMode::All,
            rules: vec![SmartRule::new(RuleField::Favorite, RuleOp::IsTrue, "")],
            limit: None,
        },
    ]
}

// ── Persistence ──────────────────────────────────────────────────────────────

/// Default storage location: `~/.config/lyra/smart-playlists.json`.
pub fn default_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("lyra").join(FILE_NAME))
}

/// The smart playlists in `path`, or the starter ones, and the file to save changes to.
///
/// Reads entry by entry, so one that this version doesn't understand skips only itself. The file
/// is copied to `smart-playlists.json.bak` then, since the next save drops that entry.
pub fn load(path: Option<PathBuf>) -> (Vec<SmartPlaylist>, StateFile) {
    let Some(path) = path else {
        return (default_smart_playlists(), StateFile::in_memory());
    };
    let (values, file) = StateFile::open::<Vec<serde_json::Value>>(path);
    let Some(values) = values else {
        return (default_smart_playlists(), file);
    };
    let total = values.len();
    let known: Vec<SmartPlaylist> = values
        .into_iter()
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect();
    if known.len() < total {
        let skipped = total - known.len();
        log::warn!("skipped {skipped} of {total} smart playlists this version can't read");
        if let Err(err) = file.back_up() {
            log::warn!("couldn't keep a copy of the smart playlists: {err}");
        }
    }
    if known.is_empty() && total > 0 {
        return (default_smart_playlists(), file);
    }
    (known, file)
}

// ── Evaluation & sorting helpers ─────────────────────────────────────────────

fn eval_text(haystack: &str, op: RuleOp, raw_needle: &str) -> bool {
    let needle = raw_needle.trim();
    match op {
        RuleOp::Contains => contains_ci(haystack, needle),
        RuleOp::NotContains => !contains_ci(haystack, needle),
        RuleOp::Equals => equals_ci(haystack.trim(), needle),
        RuleOp::NotEquals => !equals_ci(haystack.trim(), needle),
        _ => false,
    }
}

fn eval_u64(actual: u64, op: RuleOp, target: u64) -> bool {
    match op {
        RuleOp::GreaterThan => actual > target,
        RuleOp::LessThan => actual < target,
        RuleOp::Equals => actual == target,
        RuleOp::NotEquals => actual != target,
        _ => false,
    }
}

fn eval_bool(flag: bool, op: RuleOp, raw_value: &str) -> bool {
    match op {
        RuleOp::IsTrue => flag,
        RuleOp::IsFalse => !flag,
        RuleOp::Equals => parse_bool(raw_value).is_some_and(|want| flag == want),
        RuleOp::NotEquals => parse_bool(raw_value).is_some_and(|want| flag != want),
        _ => false,
    }
}

fn parse_bool(input: &str) -> Option<bool> {
    let s = input.trim();
    if s.eq_ignore_ascii_case("true") || s == "1" || s.eq_ignore_ascii_case("yes") {
        Some(true)
    } else if s.eq_ignore_ascii_case("false") || s == "0" || s.eq_ignore_ascii_case("no") {
        Some(false)
    } else {
        None
    }
}

fn parse_u64(input: &str) -> Option<u64> {
    input.trim().parse::<u64>().ok()
}

fn parse_duration_secs(input: &str) -> Option<u64> {
    let s = input.trim();
    if let Ok(secs) = s.parse::<u64>() {
        return Some(secs);
    }
    let (mins, secs) = s.split_once(':')?;
    let m: u64 = mins.trim().parse().ok()?;
    let sec: u64 = secs.trim().parse().ok()?;
    if sec >= 60 {
        return None;
    }
    Some(m.saturating_mul(60).saturating_add(sec))
}

fn contains_ci(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return true;
    }
    let (h, n) = (haystack.as_bytes(), needle.as_bytes());
    if h.is_ascii() && n.is_ascii() {
        return h.windows(n.len()).any(|w| w.eq_ignore_ascii_case(n));
    }
    haystack.to_lowercase().contains(&needle.to_lowercase())
}

fn equals_ci(a: &str, b: &str) -> bool {
    if a.is_ascii() && b.is_ascii() {
        return a.eq_ignore_ascii_case(b);
    }
    a.to_lowercase() == b.to_lowercase()
}

fn cmp_ci(a: &str, b: &str) -> Ordering {
    if a.is_ascii() && b.is_ascii() {
        for (ab, bb) in a.bytes().zip(b.bytes()) {
            let ord = ab.to_ascii_lowercase().cmp(&bb.to_ascii_lowercase());
            if ord != Ordering::Equal {
                return ord;
            }
        }
        return a.len().cmp(&b.len());
    }
    a.to_lowercase().cmp(&b.to_lowercase())
}

fn cmp_opt_u64(a: Option<u64>, b: Option<u64>, descending: bool) -> Ordering {
    match (a, b) {
        (Some(av), Some(bv)) => {
            if descending {
                bv.cmp(&av)
            } else {
                av.cmp(&bv)
            }
        }
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn sort_tracks(tracks: &mut [Track], sort_by: SmartSort, descending: bool, ctx: &EvalContext<'_>) {
    tracks.sort_by(|a, b| {
        let primary = match sort_by {
            SmartSort::DateAdded => {
                let da = a.date_added.as_deref().and_then(parse_iso8601_unix);
                let db = b.date_added.as_deref().and_then(parse_iso8601_unix);
                cmp_opt_u64(da, db, descending)
            }
            SmartSort::ReleaseYear => {
                let ya = parse_release_year(a.release_date.as_deref());
                let yb = parse_release_year(b.release_date.as_deref());
                cmp_opt_u64(ya, yb, descending)
            }
            SmartSort::Title => {
                let o = cmp_ci(&a.title, &b.title);
                if descending { o.reverse() } else { o }
            }
            SmartSort::Artist => {
                let o = cmp_ci(&a.artist, &b.artist);
                if descending { o.reverse() } else { o }
            }
            SmartSort::Album => {
                let o = cmp_ci(&a.album, &b.album);
                if descending { o.reverse() } else { o }
            }
            SmartSort::Duration => {
                let o = a.duration_ms.cmp(&b.duration_ms);
                if descending { o.reverse() } else { o }
            }
            SmartSort::PlayCount => {
                let pa = ctx.play_counts.get(&a.id).copied().unwrap_or(0);
                let pb = ctx.play_counts.get(&b.id).copied().unwrap_or(0);
                let o = pa.cmp(&pb);
                if descending { o.reverse() } else { o }
            }
        };
        primary
            .then_with(|| cmp_ci(&a.title, &b.title))
            .then_with(|| cmp_ci(&a.artist, &b.artist))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Extracts the 4-digit year from an ISO release date (`YYYY`, `YYYY-MM`, `YYYY-MM-DD`, RFC3339).
pub fn parse_release_year(iso: Option<&str>) -> Option<u64> {
    let raw = iso?.trim();
    let year_part = raw.split(['-', 'T', ' ']).next()?;
    if year_part.len() != 4 || !year_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let year: u64 = year_part.parse().ok()?;
    (1000..=2999).contains(&year).then_some(year)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lyra_core::AudioTraits;

    #[test]
    fn starter_names_are_translated_but_saved_in_english() {
        let english = default_smart_playlists();
        i18n::apply(Some("zh-Hans"));
        assert_eq!(default_smart_playlists(), english);
        for mut playlist in english {
            assert_ne!(playlist.shown_name(), playlist.name);
            assert_ne!(playlist.shown_description(), playlist.description);
            playlist.name = "Mine".into();
            assert_eq!(playlist.shown_name(), "Mine");
        }
    }

    fn sample_tracks() -> Vec<Track> {
        vec![
            Track {
                id: "t1".into(),
                title: "Neon Rain".into(),
                artist: "Neon Tides".into(),
                album: "Midnight Arcade".into(),
                genre: Some("Electronic".into()),
                release_date: Some("2026-06-15".into()),
                date_added: Some("2026-12-10T12:00:00Z".into()),
                duration_ms: 210_000,
                explicit: false,
                traits: AudioTraits {
                    lossless: true,
                    hi_res_lossless: true,
                    atmos: true,
                    dolby_audio: false,
                },
                ..Track::default()
            },
            Track {
                id: "t2".into(),
                title: "Glass Waltz".into(),
                artist: "Aurelie Vance".into(),
                album: "Glass Gardens".into(),
                genre: Some("Classical".into()),
                release_date: Some("2022-03-01".into()),
                date_added: Some("2026-11-01T12:00:00Z".into()),
                duration_ms: 320_000,
                explicit: false,
                traits: AudioTraits {
                    lossless: true,
                    hi_res_lossless: false,
                    atmos: false,
                    dolby_audio: false,
                },
                ..Track::default()
            },
            Track {
                id: "t3".into(),
                title: "Static Fire".into(),
                artist: "Kairo".into(),
                album: "Velvet Static".into(),
                genre: Some("Hip-Hop/Rap".into()),
                release_date: Some("2024-09-10".into()),
                date_added: Some("2026-12-18".into()),
                duration_ms: 145_000,
                explicit: true,
                traits: AudioTraits {
                    lossless: false,
                    hi_res_lossless: false,
                    atmos: true,
                    dolby_audio: false,
                },
                ..Track::default()
            },
            Track {
                id: "t4".into(),
                title: "Quiet Harbor".into(),
                artist: "Sable".into(),
                album: "Afterglow Theory".into(),
                genre: Some("Electronic".into()),
                release_date: Some("2019-11-20".into()),
                date_added: None,
                duration_ms: 240_000,
                explicit: false,
                traits: AudioTraits {
                    lossless: false,
                    hi_res_lossless: false,
                    atmos: false,
                    dolby_audio: false,
                },
                ..Track::default()
            },
        ]
    }

    fn eval_ids(sp: &SmartPlaylist, tracks: &[Track], ctx: &EvalContext<'_>) -> Vec<String> {
        sp.evaluate(tracks, ctx).into_iter().map(|t| t.id).collect()
    }

    fn rule_playlist(rule: SmartRule) -> SmartPlaylist {
        SmartPlaylist {
            id: "test".into(),
            name: "Test".into(),
            description: String::new(),
            match_mode: MatchMode::All,
            rules: vec![rule],
            limit: None,
        }
    }

    #[test]
    fn every_text_field_and_operator_evaluates_case_insensitively() {
        let tracks = sample_tracks();
        let favs = HashSet::new();
        let counts = HashMap::new();
        let now = parse_iso8601_unix("2026-12-19T12:00:00Z").unwrap();
        let ctx = EvalContext {
            favorites: &favs,
            play_counts: &counts,
            now_unix: now,
        };

        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::Title, RuleOp::Contains, "rain")),
                &tracks,
                &ctx
            ),
            vec!["t1"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::Title, RuleOp::NotContains, "a")),
                &tracks,
                &ctx
            ),
            Vec::<String>::new()
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::Artist,
                    RuleOp::Equals,
                    "aurelie vance"
                )),
                &tracks,
                &ctx
            ),
            vec!["t2"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::Artist,
                    RuleOp::NotEquals,
                    "kairo"
                )),
                &tracks,
                &ctx
            ),
            vec!["t1", "t2", "t4"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::Album, RuleOp::Contains, "velvet")),
                &tracks,
                &ctx
            ),
            vec!["t3"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::Genre,
                    RuleOp::Equals,
                    "electronic"
                )),
                &tracks,
                &ctx
            ),
            vec!["t1", "t4"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::Genre,
                    RuleOp::NotContains,
                    "electronic"
                )),
                &tracks,
                &ctx
            ),
            vec!["t3", "t2"]
        );
    }

    #[test]
    fn malformed_date_added_is_excluded_by_date_rules_and_sorts_last() {
        let mut tracks = sample_tracks();
        tracks.truncate(3);
        tracks[0].date_added = Some("2026-12-10T12:00:00+1é1".into());
        let ctx = EvalContext {
            favorites: &HashSet::new(),
            play_counts: &HashMap::new(),
            now_unix: crate::play_stats::parse_iso8601_unix("2026-12-19").unwrap(),
        };
        let playlist = rule_playlist(SmartRule::new(
            RuleField::DateAddedDays,
            RuleOp::WithinDays,
            "30",
        ));
        assert_eq!(eval_ids(&playlist, &tracks, &ctx), vec!["t3"]);
        for descending in [false, true] {
            sort_tracks(&mut tracks, SmartSort::DateAdded, descending, &ctx);
            assert_eq!(tracks.last().unwrap().id, "t1");
        }
    }

    #[test]
    fn every_numeric_field_and_operator_evaluates_accurately() {
        let tracks = sample_tracks();
        let favs = HashSet::new();
        let mut counts = HashMap::new();
        counts.insert("t1".into(), 12);
        counts.insert("t2".into(), 5);
        counts.insert("t3".into(), 0);
        let now = parse_iso8601_unix("2026-12-19T12:00:00Z").unwrap();
        let ctx = EvalContext {
            favorites: &favs,
            play_counts: &counts,
            now_unix: now,
        };

        // ReleaseYear
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::ReleaseYear,
                    RuleOp::GreaterThan,
                    "2023"
                )),
                &tracks,
                &ctx
            ),
            vec!["t3", "t1"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::ReleaseYear,
                    RuleOp::LessThan,
                    "2022"
                )),
                &tracks,
                &ctx
            ),
            vec!["t4"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::ReleaseYear,
                    RuleOp::Equals,
                    "2022"
                )),
                &tracks,
                &ctx
            ),
            vec!["t2"]
        );

        // DurationSecs (t1=210, t2=320, t3=145, t4=240)
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::DurationSecs,
                    RuleOp::GreaterThan,
                    "230"
                )),
                &tracks,
                &ctx
            ),
            vec!["t2", "t4"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::DurationSecs,
                    RuleOp::LessThan,
                    "200"
                )),
                &tracks,
                &ctx
            ),
            vec!["t3"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::DurationSecs,
                    RuleOp::Equals,
                    "210"
                )),
                &tracks,
                &ctx
            ),
            vec!["t1"]
        );

        // DateAddedDays (now = 2026-12-19T12:00Z; t1 = 9d, t2 = 48d, t3 = 1.5d, t4 = None)
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::DateAddedDays,
                    RuleOp::WithinDays,
                    "30"
                )),
                &tracks,
                &ctx
            ),
            vec!["t3", "t1"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::DateAddedDays,
                    RuleOp::OlderThanDays,
                    "30"
                )),
                &tracks,
                &ctx
            ),
            vec!["t2"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::DateAddedDays,
                    RuleOp::LessThan,
                    "9"
                )),
                &tracks,
                &ctx
            ),
            vec!["t3"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::DateAddedDays,
                    RuleOp::Equals,
                    "9"
                )),
                &tracks,
                &ctx
            ),
            vec!["t1"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::DateAddedDays,
                    RuleOp::GreaterThan,
                    "10"
                )),
                &tracks,
                &ctx
            ),
            vec!["t2"]
        );

        // PlayCount
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(
                    RuleField::PlayCount,
                    RuleOp::GreaterThan,
                    "5"
                )),
                &tracks,
                &ctx
            ),
            vec!["t1"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::PlayCount, RuleOp::Equals, "5")),
                &tracks,
                &ctx
            ),
            vec!["t2"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::PlayCount, RuleOp::LessThan, "1")),
                &tracks,
                &ctx
            ),
            vec!["t3", "t4"]
        );
    }

    #[test]
    fn every_boolean_field_and_operator_evaluates_accurately() {
        let tracks = sample_tracks();
        let mut favs = HashSet::new();
        favs.insert("t2".into());
        favs.insert("t4".into());
        let counts = HashMap::new();
        let now = parse_iso8601_unix("2026-12-19T12:00:00Z").unwrap();
        let ctx = EvalContext {
            favorites: &favs,
            play_counts: &counts,
            now_unix: now,
        };

        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::Favorite, RuleOp::IsTrue, "")),
                &tracks,
                &ctx
            ),
            vec!["t2", "t4"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::Favorite, RuleOp::IsFalse, "")),
                &tracks,
                &ctx
            ),
            vec!["t3", "t1"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::Explicit, RuleOp::IsTrue, "")),
                &tracks,
                &ctx
            ),
            vec!["t3"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::Explicit, RuleOp::IsFalse, "")),
                &tracks,
                &ctx
            ),
            vec!["t1", "t2", "t4"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::Lossless, RuleOp::IsTrue, "")),
                &tracks,
                &ctx
            ),
            vec!["t1", "t2"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::Lossless, RuleOp::IsFalse, "")),
                &tracks,
                &ctx
            ),
            vec!["t3", "t4"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::HiResLossless, RuleOp::IsTrue, "")),
                &tracks,
                &ctx
            ),
            vec!["t1"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::DolbyAtmos, RuleOp::IsTrue, "")),
                &tracks,
                &ctx
            ),
            vec!["t3", "t1"]
        );
        assert_eq!(
            eval_ids(
                &rule_playlist(SmartRule::new(RuleField::DolbyAtmos, RuleOp::IsFalse, "")),
                &tracks,
                &ctx
            ),
            vec!["t2", "t4"]
        );
    }

    #[test]
    fn match_mode_empty_rules_dedup_sorting_and_limit_work() {
        let mut tracks = sample_tracks();
        tracks.push(tracks[0].clone()); // duplicate t1
        let favs = HashSet::new();
        let mut counts = HashMap::new();
        counts.insert("t1".into(), 10);
        counts.insert("t2".into(), 3);
        counts.insert("t3".into(), 20);
        counts.insert("t4".into(), 1);
        let now = parse_iso8601_unix("2026-12-19T12:00:00Z").unwrap();
        let ctx = EvalContext {
            favorites: &favs,
            play_counts: &counts,
            now_unix: now,
        };

        // Empty rules match all tracks and deduplicate by ID.
        let empty = SmartPlaylist {
            id: "all".into(),
            name: "All".into(),
            description: String::new(),
            match_mode: MatchMode::All,
            rules: vec![],
            limit: None,
        };
        assert_eq!(
            eval_ids(&empty, &tracks, &ctx),
            vec!["t3", "t1", "t2", "t4"]
        );

        // MatchMode::All vs MatchMode::Any
        let rules = vec![
            SmartRule::new(RuleField::Genre, RuleOp::Equals, "Electronic"),
            SmartRule::new(RuleField::DolbyAtmos, RuleOp::IsTrue, ""),
        ];
        let all_sp = SmartPlaylist {
            match_mode: MatchMode::All,
            rules: rules.clone(),
            ..empty.clone()
        };
        assert_eq!(eval_ids(&all_sp, &tracks, &ctx), vec!["t1"]);

        let any_sp = SmartPlaylist {
            match_mode: MatchMode::Any,
            rules,
            ..empty.clone()
        };
        assert_eq!(eval_ids(&any_sp, &tracks, &ctx), vec!["t3", "t1", "t4"]);

        // Sort + SmartLimit truncation across sort modes
        let top_played = SmartPlaylist {
            limit: Some(SmartLimit {
                max_tracks: 2,
                sort_by: SmartSort::PlayCount,
                descending: true,
            }),
            ..empty.clone()
        };
        assert_eq!(eval_ids(&top_played, &tracks, &ctx), vec!["t3", "t1"]);

        let by_title_asc = SmartPlaylist {
            limit: Some(SmartLimit {
                max_tracks: 4,
                sort_by: SmartSort::Title,
                descending: false,
            }),
            ..empty.clone()
        };
        assert_eq!(
            eval_ids(&by_title_asc, &tracks, &ctx),
            vec!["t2", "t1", "t4", "t3"]
        );

        let by_duration_asc = SmartPlaylist {
            limit: Some(SmartLimit {
                max_tracks: 2,
                sort_by: SmartSort::Duration,
                descending: false,
            }),
            ..empty.clone()
        };
        assert_eq!(eval_ids(&by_duration_asc, &tracks, &ctx), vec!["t3", "t1"]);

        let by_release_desc = SmartPlaylist {
            limit: Some(SmartLimit {
                max_tracks: 3,
                sort_by: SmartSort::ReleaseYear,
                descending: true,
            }),
            ..empty
        };
        assert_eq!(
            eval_ids(&by_release_desc, &tracks, &ctx),
            vec!["t1", "t3", "t2"]
        );
    }

    #[test]
    fn valid_ops_and_summary_cover_all_fields() {
        for field in RuleField::ALL {
            assert!(
                field.valid_ops().contains(&field.default_op()),
                "default_op must be in valid_ops for {field:?}"
            );
        }
        let sp = SmartPlaylist {
            id: "s".into(),
            name: "Fresh Lossless".into(),
            description: String::new(),
            match_mode: MatchMode::All,
            rules: vec![
                SmartRule::new(RuleField::DateAddedDays, RuleOp::WithinDays, "30"),
                SmartRule::new(RuleField::Lossless, RuleOp::IsTrue, ""),
            ],
            limit: None,
        };
        assert_eq!(sp.summary(), "All of: Added within 30 days · Lossless");
    }

    #[test]
    fn persistence_round_trips_with_strict_unix_permissions_and_defaults() {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("lyra");
        let file = dir.join(FILE_NAME);

        // Missing file populates starter presets.
        let (defaults, saver) = load(Some(file.clone()));
        assert_eq!(defaults.len(), 4);
        assert_eq!(defaults[0].id, "smart-recent-30");
        assert_eq!(defaults[1].id, "smart-lossless");
        assert_eq!(defaults[2].id, "smart-atmos");
        assert_eq!(defaults[3].id, "smart-favorites");

        // Save custom list and verify round-trip + permissions + no lingering temp files.
        let mut custom = defaults;
        custom.push(SmartPlaylist {
            id: "smart-custom".into(),
            name: "Night Electronic".into(),
            description: "Late night synth tracks".into(),
            match_mode: MatchMode::All,
            rules: vec![
                SmartRule::new(RuleField::Genre, RuleOp::Contains, "Electronic"),
                SmartRule::new(RuleField::DurationSecs, RuleOp::GreaterThan, "180"),
            ],
            limit: Some(SmartLimit {
                max_tracks: 50,
                sort_by: SmartSort::ReleaseYear,
                descending: true,
            }),
        });
        saver.save(&custom).unwrap();

        let reloaded = load(Some(file.clone())).0;
        assert_eq!(reloaded, custom);

        let entries: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec![FILE_NAME.to_string()]);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "smart playlist dir must be 0700");
            let file_mode = std::fs::metadata(&file).unwrap().permissions().mode() & 0o777;
            assert_eq!(file_mode, 0o600, "smart-playlists.json must be 0600");
        }
    }

    #[test]
    fn corrupt_and_partial_smart_playlists_json_back_up_and_recover() {
        let root = tempfile::tempdir().unwrap();
        let file = root.path().join(FILE_NAME);
        let bak = root.path().join(format!("{FILE_NAME}.bak"));

        // 1. Malformed JSON is backed up to smart-playlists.json.bak and falls back to presets.
        let corrupt = b"{not an array!!!";
        std::fs::write(&file, corrupt).unwrap();
        let loaded = load(Some(file.clone())).0;
        assert_eq!(loaded.len(), default_smart_playlists().len());
        assert!(
            bak.exists(),
            "corrupt smart-playlists.json must back up to .bak"
        );
        assert_eq!(std::fs::read(&bak).unwrap(), corrupt);
        let _ = std::fs::remove_file(&bak);

        // 2. Partial entry with an unknown future RuleField skips only that entry, keeping
        //    valid user playlists intact and backing up the original file to .bak.
        let partial = serde_json::json!([
            {
                "id": "smart-good",
                "name": "Keep Me",
                "description": "",
                "match_mode": "All",
                "rules": [{"field": "Genre", "op": "Contains", "value": "Jazz"}],
                "limit": null
            },
            {
                "id": "smart-future",
                "name": "Future Rule",
                "description": "",
                "match_mode": "All",
                "rules": [{"field": "BpmTempo", "op": "GreaterThan", "value": "120"}],
                "limit": null
            }
        ]);
        let raw_partial = serde_json::to_vec_pretty(&partial).unwrap();
        std::fs::write(&file, &raw_partial).unwrap();

        let recovered = load(Some(file.clone())).0;
        assert_eq!(recovered.len(), 1);
        assert_eq!(recovered[0].id, "smart-good");
        assert_eq!(recovered[0].name, "Keep Me");
        assert!(
            bak.exists(),
            "partial recovery must back up original to .bak"
        );
        assert_eq!(std::fs::read(&bak).unwrap(), raw_partial);
    }

    #[test]
    fn rule_validation_rejects_blank_text_and_invalid_numbers() {
        assert!(
            SmartRule::new(RuleField::Genre, RuleOp::Contains, "   ")
                .validate()
                .is_some()
        );
        assert!(
            SmartRule::new(RuleField::Title, RuleOp::Equals, "")
                .validate()
                .is_some()
        );
        assert!(
            SmartRule::new(RuleField::Genre, RuleOp::Contains, "Electronic")
                .validate()
                .is_none()
        );

        assert!(
            SmartRule::new(RuleField::ReleaseYear, RuleOp::GreaterThan, "abc")
                .validate()
                .is_some()
        );
        assert!(
            SmartRule::new(RuleField::ReleaseYear, RuleOp::Equals, "99")
                .validate()
                .is_some()
        );
        assert!(
            SmartRule::new(RuleField::ReleaseYear, RuleOp::Equals, "2024")
                .validate()
                .is_none()
        );

        assert!(
            SmartRule::new(RuleField::DurationSecs, RuleOp::GreaterThan, "3:75")
                .validate()
                .is_some()
        );
        assert!(
            SmartRule::new(RuleField::DurationSecs, RuleOp::GreaterThan, "3:30")
                .validate()
                .is_none()
        );
        assert!(
            SmartRule::new(RuleField::DateAddedDays, RuleOp::WithinDays, "-5")
                .validate()
                .is_some()
        );
        assert!(
            SmartRule::new(RuleField::PlayCount, RuleOp::GreaterThan, "")
                .validate()
                .is_some()
        );
        assert!(
            SmartRule::new(RuleField::DolbyAtmos, RuleOp::IsTrue, "")
                .validate()
                .is_none()
        );
    }
}
