//! The signed-in account's photo, display name and subscription details.
//!
//! Uses the existing authorized catalog transport for `/v1/me/account?meta=subscription`
//! and the optional `/v1/me/social/profile`. Missing fields stay missing, explicit inactive
//! subscriptions stay inactive, and avatar URLs are accepted only when pure HTTPS with no
//! credentials or unexpected URL-template placeholders.

use lyra_core::{AccountProfile, AccountSubscription, Artwork, Error};
use serde_json::Value;

use crate::AppleMusic;

pub(crate) fn account_profile(client: &AppleMusic) -> lyra_core::Result<AccountProfile> {
    client.require_user()?;
    let account: Value = client.get_query_typed("/v1/me/account", &[("meta", "subscription")])?;
    let account = parse_account(&account)?;
    // The social profile is optional: some accounts never created one. Its failure must not
    // hide the account/subscription details that Apple did return.
    let social: Value = client
        .get_api_typed("/v1/me/social/profile")
        .unwrap_or(Value::Null);
    let social = parse_social(&social);
    Ok(AccountProfile {
        display_name: social.name.or(account.name),
        handle: social.handle,
        subscription: account.subscription,
        storefront: account.storefront,
        avatar: account.avatar.or(social.avatar),
    })
}

#[derive(Default)]
struct AccountFields {
    name: Option<String>,
    subscription: AccountSubscription,
    storefront: Option<String>,
    avatar: Option<Artwork>,
}

#[derive(Default)]
struct SocialFields {
    name: Option<String>,
    handle: Option<String>,
    avatar: Option<Artwork>,
}

fn parse_account(value: &Value) -> lyra_core::Result<AccountFields> {
    let object = value
        .as_object()
        .ok_or_else(|| Error::Other("invalid account response".into()))?;
    let data = object
        .get("data")
        .and_then(Value::as_array)
        .ok_or_else(|| Error::Other("invalid account response".into()))?;
    let attributes = if let Some(first) = data.first() {
        let first = first
            .as_object()
            .ok_or_else(|| Error::Other("invalid account response".into()))?;
        match first.get("attributes") {
            None | Some(Value::Null) => None,
            Some(Value::Object(attrs)) => Some(attrs),
            Some(_) => return Err(Error::Other("invalid account response".into())),
        }
    } else {
        None
    };
    let name = attributes
        .and_then(|attrs| text_field(attrs, "displayName").or_else(|| text_field(attrs, "name")));
    let avatar = attributes.and_then(|attrs| private_avatar(attrs.get("avatarArtwork")));
    let mut subscription = AccountSubscription::Unknown;
    let mut storefront = None;
    if let Some(meta) = object.get("meta")
        && let Some(meta) = meta.as_object()
        && let Some(sub) = meta.get("subscription")
        && let Some(sub) = sub.as_object()
    {
        if let Some(Value::Bool(active)) = sub.get("active") {
            subscription = if *active {
                AccountSubscription::Active
            } else {
                AccountSubscription::Inactive
            };
        }
        storefront = text_field(sub, "storefront");
    }
    Ok(AccountFields {
        name,
        subscription,
        storefront,
        avatar,
    })
}

fn parse_social(value: &Value) -> SocialFields {
    let Some(attributes) = value
        .get("data")
        .and_then(Value::as_array)
        .and_then(|data| data.first())
        .and_then(Value::as_object)
        .and_then(|first| first.get("attributes"))
        .and_then(Value::as_object)
    else {
        return SocialFields::default();
    };
    SocialFields {
        name: text_field(attributes, "name"),
        handle: text_field(attributes, "handle"),
        avatar: private_avatar(attributes.get("artwork")),
    }
}

fn text_field(attributes: &serde_json::Map<String, Value>, key: &str) -> Option<String> {
    let text = attributes.get(key)?.as_str()?.trim();
    (!text.is_empty()).then(|| text.to_string())
}

fn private_avatar(value: Option<&Value>) -> Option<Artwork> {
    let object = value?.as_object()?;
    let raw = object.get("url")?.as_str()?.trim();
    let url_template = strict_private_avatar_template(raw)?;
    let side = |key: &str| {
        object
            .get(key)
            .and_then(Value::as_u64)
            .and_then(|n| u32::try_from(n).ok())
            .unwrap_or(0)
    };
    Some(Artwork {
        url_template,
        width: side("width"),
        height: side("height"),
        bg_color: None,
        text_color1: None,
        text_color2: None,
    })
}

/// Accepts only private HTTPS avatar URLs: scheme `https`, non-empty host, no userinfo,
/// no whitespace/control characters, valid optional port, and only `{w}`/`{h}`/`{c}`/`{f}`
/// template placeholders. `{c}` becomes a circular crop marker and `{f}` becomes `jpg`.
fn strict_private_avatar_template(raw: &str) -> Option<String> {
    if raw.is_empty()
        || raw
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return None;
    }
    let rest = raw.strip_prefix("https://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    if authority.is_empty()
        || authority.contains('@')
        || authority.contains('{')
        || authority.contains('}')
    {
        return None;
    }
    let host = match authority.rsplit_once(':') {
        Some((host, port))
            if !host.is_empty()
                && !host.contains(':')
                && !port.is_empty()
                && port.bytes().all(|b| b.is_ascii_digit()) =>
        {
            host
        }
        Some(_) => return None,
        None => authority,
    };
    if host.is_empty() || host.starts_with('.') || host.ends_with('.') || host.contains("..") {
        return None;
    }
    let mut out = String::with_capacity(raw.len() + 4);
    let mut index = 0usize;
    while index < raw.len() {
        let remaining = &raw[index..];
        if remaining.starts_with("{c}") {
            out.push_str("cc");
            index += 3;
        } else if remaining.starts_with("{f}") {
            out.push_str("jpg");
            index += 3;
        } else if remaining.starts_with("{w}") || remaining.starts_with("{h}") {
            out.push_str(&remaining[..3]);
            index += 3;
        } else {
            let ch = remaining.chars().next()?;
            if ch == '{' || ch == '}' {
                return None;
            }
            out.push(ch);
            index += ch.len_utf8();
        }
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn avatar_template_is_strict_https_with_only_expected_placeholders() {
        assert_eq!(
            strict_private_avatar_template("https://host/a/{w}x{h}{c}.{f}").as_deref(),
            Some("https://host/a/{w}x{h}cc.jpg")
        );
        assert_eq!(
            strict_private_avatar_template("https://host:443/avatar.jpg").as_deref(),
            Some("https://host:443/avatar.jpg")
        );
        for bad in [
            "",
            "http://host/a.jpg",
            "https://user@host/a.jpg",
            "https://user:pass@host/a.jpg",
            "//host/a.jpg",
            "data:image/png;base64,abc",
            "https://host/a/{x}.jpg",
            "https://host/a/{{w}}.jpg",
            "https://host:bad/a.jpg",
            "https://.host/a.jpg",
            "https://host/a b.jpg",
            "https://host/a\n.jpg",
            "https://host/a\\b.jpg",
        ] {
            assert_eq!(
                strict_private_avatar_template(bad),
                None,
                "accepted {bad:?}"
            );
        }
    }

    #[test]
    fn missing_and_inactive_subscriptions_stay_distinct() {
        assert_eq!(AccountSubscription::default(), AccountSubscription::Unknown);
        let missing = parse_account(&serde_json::json!({"data": []})).unwrap();
        assert_eq!(missing.subscription, AccountSubscription::Unknown);
        assert_eq!(missing.storefront, None);
        let inactive = parse_account(&serde_json::json!({
            "data": [], "meta": {"subscription": {"active": false, "storefront": "it"}}
        }))
        .unwrap();
        assert_eq!(inactive.subscription, AccountSubscription::Inactive);
        assert_eq!(inactive.storefront.as_deref(), Some("it"));
        let malformed = parse_account(&serde_json::json!({
            "data": [], "meta": {"subscription": {"active": "false"}}
        }))
        .unwrap();
        assert_eq!(malformed.subscription, AccountSubscription::Unknown);
    }

    #[test]
    fn malformed_account_envelopes_are_rejected_but_partial_fields_are_kept() {
        for bad in [
            serde_json::json!({}),
            serde_json::json!({"data": "no"}),
            serde_json::json!({"data": ["no"]}),
            serde_json::json!({"data": [{"attributes": "no"}]}),
        ] {
            assert!(parse_account(&bad).is_err());
        }
        let partial = parse_account(&serde_json::json!({
            "data": [{"attributes": {
                "avatarArtwork": {
                    "url": "https://host/a/{w}x{h}{c}.{f}",
                    "width": 640, "height": 640
                }
            }}]
        }))
        .unwrap();
        assert_eq!(partial.subscription, AccountSubscription::Unknown);
        assert!(partial.avatar.is_some());
        assert_eq!(
            partial.avatar.unwrap().url(80),
            "https://host/a/80x80cc.jpg"
        );
    }
}
