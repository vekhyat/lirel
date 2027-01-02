//! Bounded parallel offset pagination for Apple Music list endpoints.
//!
//! The first page always comes from the caller so it can be shown immediately. Later offsets
//! are fetched in small parallel batches only when the server gave an unambiguous offset step
//! (an explicit `limit`, or a regular cursor delta when no limit is known). Order is kept by
//! processing each batch in offset order; the first short page ends the batch and discards any
//! later speculative responses. Every cursor is normalised, host-checked and loop-checked.

use std::collections::HashSet;

use lyra_core::{Error, Result};

use crate::spawn_inheriting;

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
) -> Result<Option<String>>
where
    A: Fn(&str) -> String,
    L: Fn(&str) -> bool,
{
    let Some(canonical) = canonical_candidate(url, to_absolute, allow)? else {
        return Ok(None);
    };
    if !seen.insert(canonical.clone()) {
        return Err(Error::Other("pagination loop".into()));
    }
    Ok(Some(canonical))
}

fn fetch_batch<T, F>(fetch: &F, urls: &[(String, usize)]) -> Vec<Result<Page<T>>>
where
    T: Send,
    F: Fn(&str) -> Result<Page<T>> + Sync,
{
    std::thread::scope(|scope| {
        let handles: Vec<_> = urls
            .iter()
            .map(|(url, _)| {
                let url = url.as_str();
                spawn_inheriting(scope, move || fetch(url))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err(Error::Other("pagination worker panicked".into())))
            })
            .collect()
    })
}

/// Streams pages from `start`, mapping each raw item and handing each mapped page to `on_page`.
/// `max_pages` counts pages fetched/delivered by this call. Returning `false` stops at once.
#[allow(clippy::too_many_arguments)]
pub(crate) fn stream_pages<T, U, F, M, A, L>(
    start: PageStart<T>,
    limit_hint: Option<usize>,
    max_pages: usize,
    fetch: F,
    mut map: M,
    to_absolute: A,
    allow: L,
    on_page: &mut dyn FnMut(Vec<U>) -> bool,
) -> Result<()>
where
    T: Send,
    F: Fn(&str) -> Result<Page<T>> + Sync,
    M: FnMut(T) -> Option<U>,
    A: Fn(&str) -> String,
    L: Fn(&str) -> bool,
{
    if max_pages == 0 {
        return Ok(());
    }
    let mut seen = HashSet::new();
    let mut current_url;
    let mut current_offset;
    let mut current_raw_len = 0usize;
    let mut accepted = 0usize;
    let mut pending_page = None;
    let mut pending_cursor = None;

    match start {
        PageStart::Fetched { page, url, offset } => {
            let Some(url) = accept_new_url(&url, &mut seen, &to_absolute, &allow)? else {
                return Ok(());
            };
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
            let Some(url) = accept_new_url(&url, &mut seen, &to_absolute, &allow)? else {
                return Ok(());
            };
            current_offset = offset.or_else(|| offset_of(&url));
            current_url = url;
            current_raw_len = previous_len;
            pending_cursor = Some(next);
        }
    }

    loop {
        if let Some(page) = pending_page.take() {
            if accepted >= max_pages {
                return Ok(());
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
                return Ok(());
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
            return Ok(());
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
                        break;
                    };
                    if seen.contains(&url) {
                        return Err(Error::Other("pagination loop".into()));
                    }
                    urls.push((url, target_offset));
                }
                if urls.is_empty() {
                    return Ok(());
                }
                if urls.len() == 1 {
                    let (url, offset) = urls.pop().unwrap();
                    seen.insert(url.clone());
                    let page = fetch(&url)?;
                    current_url = url;
                    current_offset = Some(offset);
                    pending_page = Some(page);
                    continue;
                }

                let results = fetch_batch(&fetch, &urls);
                let mut next_cursor = None;
                let mut retry_cursor = None;
                for (index, result) in results.into_iter().enumerate() {
                    let page = result?;
                    if accepted >= max_pages {
                        return Ok(());
                    }
                    let raw_len = page.items.len();
                    let next = page.next;
                    let (url, offset) = urls[index].clone();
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
                        // A short page is the end of the list. Later speculative pages and
                        // its cursor are intentionally ignored.
                        return Ok(());
                    }
                    if accepted >= max_pages {
                        return Ok(());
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

        let Some(url) = accept_new_url(&cursor, &mut seen, &to_absolute, &allow)? else {
            return Ok(());
        };
        let page = fetch(&url)?;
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
        let requested = std::sync::Mutex::new(Vec::new());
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
            |url: &str| {
                requested.lock().unwrap().push(url.to_string());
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
            |url: &str| {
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
            |url: &str| {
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
}
