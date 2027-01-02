//! Bounded parallel offset pagination for Apple Music list endpoints.
//!
//! The first page always comes from the caller so it can be shown immediately. Later offsets
//! are fetched in small parallel batches only when the server gave an unambiguous offset step
//! (an explicit `limit`, or a regular cursor delta when no limit is known). Order is kept by
//! processing each batch in offset order; a short page ends the regular offset run, discards any
//! later speculative responses, and follows its own cursor when it still carries one. Every
//! cursor is normalised, host-checked and loop-checked.

use std::collections::{HashSet, VecDeque};
use std::sync::Arc;

use lyra_core::{Error, Result};

use crate::spawn_owned_inheriting;

/// Maximum later pages fetched in one parallel batch.
pub(crate) const PAGE_BATCH: usize = 4;

/// One decoded page of raw items and its `next` cursor.
pub(crate) struct Page<T> {
    pub items: Vec<T>,
    pub next: Option<String>,
}

/// Where a pagination pass starts. `Fetched` delivers and plans from an already fetched page;
/// `After` starts from the cursor after a page the caller already delivered.
pub(crate) enum PageStart<T> {
    Fetched {
        page: Page<T>,
        url: String,
        offset: Option<usize>,
    },
    After {
        previous_len: usize,
        url: String,
        offset: Option<usize>,
        next: String,
    },
}

fn query_param<'a>(url: &'a str, key: &str) -> Option<&'a str> {
    let query = url.split_once('?')?.1;
    let query = query.split('#').next().unwrap_or(query);
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (raw_key, raw_value) = pair.split_once('=').unwrap_or((pair, ""));
        if crate::percent_decode_key(raw_key).as_ref() == key {
            return Some(raw_value);
        }
    }
    None
}

pub(crate) fn offset_of(url: &str) -> Option<usize> {
    query_param(url, "offset").and_then(|value| value.trim().parse().ok())
}

pub(crate) fn limit_of(url: &str) -> Option<usize> {
    query_param(url, "limit")
        .and_then(|value| value.trim().parse().ok())
        .filter(|limit| *limit > 0)
}

/// Returns `url` with its `offset` query parameter replaced, preserving every other parameter
/// byte for byte (including encoded filter names) and any fragment.
pub(crate) fn with_offset(url: &str, offset: usize) -> Option<String> {
    let (base, fragment) = match url.split_once('#') {
        Some((base, fragment)) => (base, Some(fragment)),
        None => (url, None),
    };
    let (path, query) = base.split_once('?')?;
    let mut found = false;
    let pairs: Vec<String> = query
        .split('&')
        .map(|pair| {
            if pair.is_empty() {
                return String::new();
            }
            let (raw_key, _) = pair.split_once('=').unwrap_or((pair, ""));
            if crate::percent_decode_key(raw_key).as_ref() == "offset" {
                found = true;
                format!("offset={offset}")
            } else {
                pair.to_string()
            }
        })
        .collect();
    if !found {
        return None;
    }
    let mut out = format!("{path}?{}", pairs.join("&"));
    if let Some(fragment) = fragment {
        out.push('#');
        out.push_str(fragment);
    }
    Some(out)
}

fn canonical_candidate<A, L>(url: &str, to_absolute: &A, allow: &L) -> Result<Option<String>>
where
    A: Fn(&str) -> String,
    L: Fn(&str) -> bool,
{
    let absolute = to_absolute(url);
    if !allow(&absolute) {
        log::warn!("stopped pagination: next link is not on amp-api");
        return Ok(None);
    }
    Ok(Some(
        absolute.split('#').next().unwrap_or(&absolute).to_string(),
    ))
}

fn accept_new_url<A, L>(
    url: &str,
    seen: &mut HashSet<String>,
    to_absolute: &A,
    allow: &L,
) -> Result<String>
where
    A: Fn(&str) -> String,
    L: Fn(&str) -> bool,
{
    let Some(canonical) = canonical_candidate(url, to_absolute, allow)? else {
        return Err(Error::Other(
            "pagination next link is not on amp-api".into(),
        ));
    };
    if !seen.insert(canonical.clone()) {
        return Err(Error::Other("pagination loop".into()));
    }
    Ok(canonical)
}

fn budget_error(max_pages: usize) -> Error {
    Error::Other(format!(
        "pagination page budget exhausted after {max_pages} pages"
    ))
}

fn spawn_batch<T, E, F>(
    fetch: &Arc<F>,
    urls: &[(String, usize)],
) -> VecDeque<std::thread::JoinHandle<std::result::Result<Page<T>, E>>>
where
    T: Send + 'static,
    E: Send + 'static,
    F: Fn(&str) -> std::result::Result<Page<T>, E> + Send + Sync + 'static,
{
    urls.iter()
        .map(|(url, _)| {
            let fetch = Arc::clone(fetch);
            let url = url.clone();
            spawn_owned_inheriting(move || fetch(&url))
        })
        .collect()
}

/// Streams pages from `start`, mapping each raw item and handing each mapped page to `on_page`.
/// `max_pages` counts pages fetched/delivered by this call. Returning `false` stops at once.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_pages<T, U, F, M, A, L, E>(
    start: PageStart<T>,
    limit_hint: Option<usize>,
    max_pages: usize,
    fetch: F,
    mut map: M,
    to_absolute: A,
    allow: L,
    on_page: &mut dyn FnMut(Vec<U>) -> bool,
) -> std::result::Result<(), E>
where
    T: Send + 'static,
    F: Fn(&str) -> std::result::Result<Page<T>, E> + Send + Sync + 'static,
    M: FnMut(T) -> Option<U>,
    A: Fn(&str) -> String,
    L: Fn(&str) -> bool,
    E: From<Error> + Send + 'static,
{
    if max_pages == 0 {
        return Ok(());
    }
    let fetch = Arc::new(fetch);
    let mut seen = HashSet::new();
    let mut current_url;
    let mut current_offset;
    let mut current_raw_len = 0usize;
    let mut accepted = 0usize;
    let mut pending_page = None;
    let mut pending_cursor = None;

    match start {
        PageStart::Fetched { page, url, offset } => {
            let url = accept_new_url(&url, &mut seen, &to_absolute, &allow)?;
            current_offset = offset.or_else(|| offset_of(&url));
            current_url = url;
            pending_page = Some(page);
        }
        PageStart::After {
            previous_len,
            url,
            offset,
            next,
        } => {
            let url = accept_new_url(&url, &mut seen, &to_absolute, &allow)?;
            current_offset = offset.or_else(|| offset_of(&url));
            current_url = url;
            current_raw_len = previous_len;
            pending_cursor = Some(next);
        }
    }

    loop {
        if let Some(page) = pending_page.take() {
            if accepted >= max_pages {
                return Err(budget_error(max_pages).into());
            }
            let raw_len = page.items.len();
            let next = page.next;
            accepted += 1;
            let mapped: Vec<U> = page.items.into_iter().filter_map(&mut map).collect();
            if !on_page(mapped) {
                return Ok(());
            }
            current_raw_len = raw_len;
            if accepted >= max_pages {
                return match next.filter(|next| !next.is_empty()) {
                    Some(_) => Err(budget_error(max_pages).into()),
                    None => Ok(()),
                };
            }
            match next {
                Some(next) if !next.is_empty() => pending_cursor = Some(next),
                _ => return Ok(()),
            }
        }

        let Some(cursor) = pending_cursor.take() else {
            return Ok(());
        };
        if accepted >= max_pages {
            return Err(budget_error(max_pages).into());
        }

        let page_limit = limit_of(&current_url).or(limit_hint);
        let next_offset = offset_of(&cursor);
        let cur_offset = current_offset
            .or_else(|| offset_of(&current_url))
            .unwrap_or(0);
        let inferred_step = next_offset
            .and_then(|next| (next > cur_offset).then_some(next.saturating_sub(cur_offset)));
        let step = page_limit.or(inferred_step).filter(|step| *step > 0);
        let regular_next = match (next_offset, step) {
            (Some(next), Some(step)) => next == cur_offset.saturating_add(step),
            _ => false,
        };
        let effective_limit = if regular_next {
            page_limit.or(step)
        } else {
            page_limit
        };
        let full = effective_limit.is_some_and(|limit| current_raw_len >= limit);

        if regular_next && full {
            let step = effective_limit.unwrap_or(0);
            let remaining = max_pages.saturating_sub(accepted);
            if step > 0 && remaining > 0 {
                let batch_len = remaining.min(PAGE_BATCH);
                let base = next_offset.unwrap_or(cur_offset);
                let mut urls: Vec<(String, usize)> = Vec::with_capacity(batch_len);
                for k in 0..batch_len {
                    let target_offset = base.saturating_add(k.saturating_mul(step));
                    let candidate = if k == 0 {
                        cursor.clone()
                    } else {
                        let Some(url) = with_offset(&cursor, target_offset) else {
                            break;
                        };
                        url
                    };
                    let Some(url) = canonical_candidate(&candidate, &to_absolute, &allow)? else {
                        if k == 0 {
                            return Err(Error::Other(
                                "pagination next link is not on amp-api".into(),
                            )
                            .into());
                        }
                        break;
                    };
                    if seen.contains(&url) {
                        return Err(Error::Other("pagination loop".into()).into());
                    }
                    urls.push((url, target_offset));
                }
                if urls.is_empty() {
                    return Err(Error::Other("pagination next link unavailable".into()).into());
                }
                if urls.len() == 1 {
                    let (url, offset) = urls.pop().unwrap();
                    seen.insert(url.clone());
                    let page = fetch.as_ref()(&url)?;
                    current_url = url;
                    current_offset = Some(offset);
                    pending_page = Some(page);
                    continue;
                }

                let mut handles = spawn_batch(&fetch, &urls);
                let mut next_cursor = None;
                let mut retry_cursor = None;
                for (index, (url, offset)) in urls.iter().enumerate() {
                    let handle = handles
                        .pop_front()
                        .ok_or_else(|| Error::Other("missing pagination worker".into()))?;
                    let result: std::result::Result<Page<T>, E> =
                        handle.join().unwrap_or_else(|_| {
                            Err(Error::Other("pagination worker panicked".into()).into())
                        });
                    let page = result?;
                    if accepted >= max_pages {
                        return Err(budget_error(max_pages).into());
                    }
                    let raw_len = page.items.len();
                    let next = page.next;
                    let (url, offset) = (url.clone(), *offset);
                    // Only pages actually accepted count as seen; discarded speculative
                    // URLs must stay usable if a later server cursor points at them.
                    seen.insert(url.clone());
                    accepted += 1;
                    let mapped: Vec<U> = page.items.into_iter().filter_map(&mut map).collect();
                    if !on_page(mapped) {
                        return Ok(());
                    }
                    current_url = url;
                    current_offset = Some(offset);
                    current_raw_len = raw_len;
                    if raw_len < step {
                        // A short page ends the regular offset run. Later speculative pages in
                        // this batch are discarded, but a server `next` cursor still points at
                        // valid pages and must be followed in cursor order.
                        if let Some(next) = next.filter(|next| !next.is_empty()) {
                            retry_cursor = Some(next);
                            break;
                        }
                        return Ok(());
                    }
                    if accepted >= max_pages {
                        return match next.filter(|next| !next.is_empty()) {
                            Some(_) => Err(budget_error(max_pages).into()),
                            None => Ok(()),
                        };
                    }
                    if index + 1 < urls.len() {
                        let Some(next) = next else {
                            return Ok(());
                        };
                        let expected_url = urls[index + 1].0.as_str();
                        let actual_absolute = to_absolute(&next);
                        let actual_canonical = actual_absolute
                            .split('#')
                            .next()
                            .unwrap_or(&actual_absolute);
                        if allow(&actual_absolute) && actual_canonical == expected_url {
                            continue;
                        }
                        retry_cursor = Some(next);
                        break;
                    } else {
                        next_cursor = next;
                    }
                }
                if let Some(cursor) = retry_cursor {
                    pending_cursor = Some(cursor);
                    continue;
                }
                if let Some(cursor) = next_cursor.filter(|cursor| !cursor.is_empty()) {
                    pending_cursor = Some(cursor);
                    continue;
                }
                return Ok(());
            }
        }

        let url = accept_new_url(&cursor, &mut seen, &to_absolute, &allow)?;
        let page = fetch.as_ref()(&url)?;
        current_url = url;
        current_offset = offset_of(&current_url);
        pending_page = Some(page);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn query_helpers_preserve_encoded_parameters_and_replace_only_offset() {
        let url = "/v1/me/library/songs?limit=100&include%5Blibrary-songs%5D=catalog%2Calbums&offset=100&sort=-dateAdded#frag";
        assert_eq!(offset_of(url), Some(100));
        assert_eq!(limit_of(url), Some(100));
        let next = with_offset(url, 200).unwrap();
        assert_eq!(
            next,
            "/v1/me/library/songs?limit=100&include%5Blibrary-songs%5D=catalog%2Calbums&offset=200&sort=-dateAdded#frag"
        );
        assert_eq!(offset_of(&next), Some(200));
        assert!(with_offset("/v1/me/library/songs?limit=100", 100).is_none());
    }

    #[test]
    fn stream_pages_keeps_order_stops_at_short_page_and_rejects_loops() {
        let requested = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requested_bg = Arc::clone(&requested);
        let mut got = Vec::new();
        stream_pages(
            PageStart::Fetched {
                page: Page {
                    items: vec![0, 1],
                    next: Some("/v1/me/library/albums?limit=2&offset=2".into()),
                },
                url: "/v1/me/library/albums?limit=2&offset=0".into(),
                offset: Some(0),
            },
            Some(2),
            100,
            move |url: &str| -> Result<Page<usize>> {
                requested_bg.lock().unwrap().push(url.to_string());
                let offset = offset_of(url).unwrap();
                let items = match offset {
                    0 | 2 => vec![offset, offset + 1],
                    4 => vec![4],
                    _ => vec![offset, offset + 1],
                };
                Ok(Page {
                    items,
                    next: (offset != 4)
                        .then(|| format!("/v1/me/library/albums?limit=2&offset={}", offset + 2)),
                })
            },
            Some,
            |url: &str| format!("https://amp-api.music.apple.com{url}"),
            |_| true,
            &mut |page| {
                got.extend(page);
                true
            },
        )
        .unwrap();
        assert_eq!(got, [0, 1, 2, 3, 4]);
        // First page + speculative batch (2,4,6,8): offset 4 is short, so 6/8 are
        // requested with the batch but never delivered.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while !requested
            .lock()
            .unwrap()
            .iter()
            .any(|url| url.contains("offset=8"))
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        assert!(
            requested
                .lock()
                .unwrap()
                .iter()
                .any(|url| url.contains("offset=8"))
        );
        assert_eq!(got.last(), Some(&4));

        let mut looped = false;
        let looped_result = stream_pages(
            PageStart::Fetched {
                page: Page {
                    items: vec![0, 1],
                    next: Some("/v1/me/library/albums?limit=2&offset=2".into()),
                },
                url: "/v1/me/library/albums?limit=2&offset=0".into(),
                offset: Some(0),
            },
            Some(2),
            10,
            |url: &str| -> Result<Page<usize>> {
                let offset = offset_of(url).unwrap();
                Ok(Page {
                    items: if offset == 0 { vec![0, 1] } else { vec![2, 3] },
                    next: Some("/v1/me/library/albums?limit=2&offset=0".into()),
                })
            },
            Some,
            |url: &str| format!("https://amp-api.music.apple.com{url}"),
            |_| true,
            &mut |_| {
                looped = true;
                true
            },
        );
        assert!(looped_result.is_err());
        // The fetched first page is delivered before the loop is discovered.
        assert!(looped);
    }

    #[test]
    fn stream_pages_follows_changed_cursor_and_does_not_mark_discarded_pages_seen() {
        let mut got = Vec::new();
        stream_pages(
            PageStart::Fetched {
                page: Page {
                    items: vec![0, 1],
                    next: Some("/v1/me/library/albums?limit=2&offset=2".into()),
                },
                url: "/v1/me/library/albums?limit=2&offset=0".into(),
                offset: Some(0),
            },
            Some(2),
            100,
            |url: &str| -> Result<Page<usize>> {
                let offset = offset_of(url).unwrap();
                let (items, next) = if url.contains("filter=changed") {
                    (vec![4], None)
                } else if offset == 2 {
                    (
                        vec![2, 3],
                        Some("/v1/me/library/albums?limit=2&offset=4&filter=changed".to_string()),
                    )
                } else if offset == 4 {
                    (
                        vec![40, 41],
                        Some("/v1/me/library/albums?limit=2&offset=6".into()),
                    )
                } else {
                    (vec![offset, offset + 1], None)
                };
                Ok(Page { items, next })
            },
            Some,
            |url: &str| format!("https://amp-api.music.apple.com{url}"),
            |_| true,
            &mut |page| {
                got.extend(page);
                true
            },
        )
        .unwrap();
        assert_eq!(got, [0, 1, 2, 3, 4]);
    }

    #[test]
    fn stream_pages_follows_cursor_after_short_page_in_batch() {
        let requested = Arc::new(std::sync::Mutex::new(Vec::new()));
        let requested_bg = Arc::clone(&requested);
        let mut got = Vec::new();
        stream_pages(
            PageStart::Fetched {
                page: Page {
                    items: vec![0, 1],
                    next: Some("/v1/me/library/albums?limit=2&offset=2".into()),
                },
                url: "/v1/me/library/albums?limit=2&offset=0".into(),
                offset: Some(0),
            },
            Some(2),
            100,
            move |url: &str| -> Result<Page<usize>> {
                requested_bg.lock().unwrap().push(url.to_string());
                let offset = offset_of(url).unwrap();
                let (items, next) = match offset {
                    0 => (
                        vec![0, 1],
                        Some("/v1/me/library/albums?limit=2&offset=2".into()),
                    ),
                    2 => (
                        vec![2, 3],
                        Some("/v1/me/library/albums?limit=2&offset=4".into()),
                    ),
                    4 => (
                        vec![4],
                        Some("/v1/me/library/albums?limit=2&offset=6".into()),
                    ),
                    6 => (
                        vec![6, 7],
                        Some("/v1/me/library/albums?limit=2&offset=8".into()),
                    ),
                    8 => (vec![8, 9], None),
                    _ => (Vec::new(), None),
                };
                Ok(Page { items, next })
            },
            Some,
            |url: &str| format!("https://amp-api.music.apple.com{url}"),
            |_| true,
            &mut |page| {
                got.extend(page);
                true
            },
        )
        .unwrap();
        assert_eq!(got, [0, 1, 2, 3, 4, 6, 7, 8, 9]);
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(1);
        while requested
            .lock()
            .unwrap()
            .iter()
            .filter(|url| url.contains("offset=6"))
            .count()
            < 2
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let requested = requested.lock().unwrap();
        assert!(requested.iter().any(|url| url.contains("offset=8")));
        assert_eq!(
            requested
                .iter()
                .filter(|url| url.contains("offset=6"))
                .count(),
            2,
            "offset 6 is refetched after the short page's cursor sends us there"
        );
    }

    #[test]
    fn stream_pages_fails_on_required_off_host_cursor_and_exhausted_budget() {
        let mut got = Vec::new();
        let rejected: std::result::Result<(), Error> = stream_pages(
            PageStart::Fetched {
                page: Page {
                    items: vec![0, 1],
                    next: Some("https://evil.example/next?offset=2".into()),
                },
                url: "/v1/me/library/albums?limit=2&offset=0".into(),
                offset: Some(0),
            },
            Some(2),
            10,
            |_: &str| -> std::result::Result<Page<usize>, Error> {
                panic!("off-host cursor must not be fetched")
            },
            Some,
            |url: &str| {
                if url.starts_with("https://") {
                    url.to_string()
                } else {
                    format!("https://amp-api.music.apple.com{url}")
                }
            },
            |url: &str| url.starts_with("https://amp-api.music.apple.com/"),
            &mut |page| {
                got.extend(page);
                true
            },
        );
        assert!(rejected.unwrap_err().to_string().contains("not on amp-api"));
        assert_eq!(got, [0, 1]);

        let exhausted: std::result::Result<(), Error> = stream_pages(
            PageStart::Fetched {
                page: Page {
                    items: vec![0, 1],
                    next: Some("/v1/me/library/albums?limit=2&offset=2".into()),
                },
                url: "/v1/me/library/albums?limit=2&offset=0".into(),
                offset: Some(0),
            },
            Some(2),
            1,
            |_: &str| -> std::result::Result<Page<usize>, Error> {
                panic!("budget is exhausted before the next page")
            },
            Some,
            |url: &str| format!("https://amp-api.music.apple.com{url}"),
            |_| true,
            &mut |_| true,
        );
        assert!(
            exhausted
                .unwrap_err()
                .to_string()
                .contains("budget exhausted")
        );
    }

    #[test]
    fn stream_pages_does_not_wait_for_or_propagate_skipped_speculative_workers() {
        let mut got = Vec::new();
        let began = std::time::Instant::now();
        let result: std::result::Result<(), Error> = stream_pages(
            PageStart::Fetched {
                page: Page {
                    items: vec![0, 1],
                    next: Some("/v1/me/library/albums?limit=2&offset=2".into()),
                },
                url: "/v1/me/library/albums?limit=2&offset=0".into(),
                offset: Some(0),
            },
            Some(2),
            100,
            |url: &str| -> std::result::Result<Page<usize>, Error> {
                let offset = offset_of(url).unwrap();
                match offset {
                    2 => Ok(Page {
                        items: vec![2, 3],
                        next: Some("/v1/me/library/albums?limit=2&offset=4".into()),
                    }),
                    4 => Ok(Page {
                        items: vec![4],
                        next: None,
                    }),
                    6 => {
                        std::thread::sleep(std::time::Duration::from_millis(800));
                        Err(Error::Other("unused speculative failure".into()))
                    }
                    8 => {
                        std::thread::sleep(std::time::Duration::from_millis(800));
                        Err(Error::SessionExpired)
                    }
                    _ => Ok(Page {
                        items: vec![offset],
                        next: None,
                    }),
                }
            },
            Some,
            |url: &str| format!("https://amp-api.music.apple.com{url}"),
            |_| true,
            &mut |page| {
                got.extend(page);
                true
            },
        );
        assert!(result.is_ok(), "{result:?}");
        assert_eq!(got, [0, 1, 2, 3, 4]);
        assert!(
            began.elapsed() < std::time::Duration::from_millis(500),
            "terminal page waited for speculative workers: {:?}",
            began.elapsed()
        );
    }
}
