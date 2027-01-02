//! Read-only playlist folders of the signed-in account.
//!
//! Apple exposes the tree through paged children endpoints below `p.playlistsroot`.
//! Lirel only browses it; folder writes are deliberately not implemented.

use std::collections::{HashMap, HashSet, VecDeque};

use lyra_core::{Error, PlaylistFolder};
use serde_json::Value;

use crate::{AppleMusic, encode_segment};

const ROOT: &str = "p.playlistsroot";
const FOLDERS_TYPE: &str = "library-playlist-folders";
const PLAYLISTS_TYPE: &str = "library-playlists";
const CHILDREN_LIMIT: &str = "100";
const MAX_DEPTH: usize = 128;

#[derive(Clone, Debug)]
enum Child {
    Folder { id: String, name: String },
    Playlist { id: String },
}

#[derive(Clone, Debug)]
struct RawFolder {
    id: String,
    name: String,
    parent: Option<String>,
    playlists: Vec<String>,
}

pub(crate) fn library_playlist_folders(
    client: &AppleMusic,
) -> lyra_core::Result<Vec<PlaylistFolder>> {
    client.require_user()?;
    let mut folders: Vec<RawFolder> = Vec::new();
    let mut seen = HashSet::from([ROOT.to_string()]);
    let mut queue: VecDeque<(Option<usize>, String)> = VecDeque::from([(None, ROOT.to_string())]);
    while let Some((parent_index, folder_id)) = queue.pop_front() {
        let children = folder_children(client, &folder_id)?;
        for child in children {
            match child {
                Child::Folder { id, name } => {
                    if !seen.insert(id.clone()) {
                        continue;
                    }
                    let parent = parent_index.map(|index| folders[index].id.clone());
                    let index = folders.len();
                    folders.push(RawFolder {
                        id: id.clone(),
                        name,
                        parent,
                        playlists: Vec::new(),
                    });
                    queue.push_back((Some(index), id));
                }
                Child::Playlist { id } => {
                    if let Some(index) = parent_index
                        && !folders[index].playlists.contains(&id)
                    {
                        folders[index].playlists.push(id);
                    }
                }
            }
        }
    }
    Ok(tidy(folders))
}

fn folder_children(client: &AppleMusic, folder: &str) -> lyra_core::Result<Vec<Child>> {
    let path = format!(
        "/v1/me/library/playlist-folders/{}/children",
        encode_segment(folder)
    );
    let query = [("limit", CHILDREN_LIMIT)];
    let mut children = Vec::new();
    let mut next: Option<String> = None;
    let mut seen_urls = HashSet::new();
    let mut pages = 0usize;
    loop {
        let value: Value = if pages == 0 {
            match client.get_query_typed(&path, &query) {
                Ok(value) => value,
                // Apple answers 404 for an empty folder (and an empty library).
                Err(Error::NotFound) => return Ok(Vec::new()),
                Err(err) => return Err(err),
            }
        } else {
            let Some(candidate) = next.take() else {
                break;
            };
            if pages >= crate::MAX_PAGES {
                return Err(Error::Incomplete);
            }
            let Some(url) = crate::accept_page_url_with(
                &candidate,
                &mut seen_urls,
                |url| client.absolute_url(url),
                |url| client.url_allowed(url),
            )
            .map_err(|_| Error::Incomplete)?
            else {
                return Err(Error::Incomplete);
            };
            let extra = crate::missing_page_query(&url, &query);
            client
                .get_query_typed(&url, &extra)
                .map_err(|_| Error::Incomplete)?
        };
        let (page, next_page) = parse_page(&value)?;
        children.extend(page);
        next = next_page;
        pages += 1;
        if next.is_none() {
            break;
        }
    }
    Ok(children)
}

fn parse_page(value: &Value) -> lyra_core::Result<(Vec<Child>, Option<String>)> {
    let object = value.as_object().ok_or(Error::Incomplete)?;
    let data = object
        .get("data")
        .and_then(Value::as_array)
        .ok_or(Error::Incomplete)?;
    let mut children = Vec::with_capacity(data.len());
    for item in data {
        let item = item.as_object().ok_or(Error::Incomplete)?;
        let id = item
            .get("id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .ok_or(Error::Incomplete)?;
        let kind = item
            .get("type")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|kind| !kind.is_empty())
            .ok_or(Error::Incomplete)?;
        match kind {
            FOLDERS_TYPE => {
                let name = item
                    .get("attributes")
                    .and_then(Value::as_object)
                    .and_then(|attrs| attrs.get("name"))
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("")
                    .to_string();
                children.push(Child::Folder {
                    id: id.to_string(),
                    name,
                });
            }
            PLAYLISTS_TYPE | "library-playlist" => {
                children.push(Child::Playlist { id: id.to_string() })
            }
            _ => {}
        }
    }
    let next = object
        .get("next")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|next| !next.is_empty())
        .map(str::to_string);
    Ok((children, next))
}

/// Merges Apple's duplicate folder copies, orders parents before children, and keeps each
/// playlist only in its innermost folder. Missing parents and any duplicate/cyclic entries
/// are already kept out of the traversal, and a hard depth cap protects the UI.
fn tidy(raw: Vec<RawFolder>) -> Vec<PlaylistFolder> {
    let mut children: HashMap<Option<String>, Vec<RawFolder>> = HashMap::new();
    for folder in raw {
        children
            .entry(folder.parent.clone())
            .or_default()
            .push(folder);
    }
    let mut out = Vec::new();
    let mut depths = Vec::new();
    build_tree(None, &mut children, &mut out, &mut depths, 0);
    let mut home: HashMap<String, usize> = HashMap::new();
    for (index, folder) in out.iter().enumerate() {
        for id in &folder.playlists {
            match home.get(id).copied() {
                Some(earlier) if depths[index] > depths[earlier] => {
                    home.insert(id.clone(), index);
                }
                None => {
                    home.insert(id.clone(), index);
                }
                _ => {}
            }
        }
    }
    for (index, folder) in out.iter_mut().enumerate() {
        let mut kept = HashSet::new();
        folder
            .playlists
            .retain(|id| home.get(id) == Some(&index) && kept.insert(id.clone()));
    }
    out
}

fn build_tree(
    parent: Option<String>,
    children: &mut HashMap<Option<String>, Vec<RawFolder>>,
    out: &mut Vec<PlaylistFolder>,
    depths: &mut Vec<usize>,
    depth: usize,
) {
    if depth > MAX_DEPTH {
        return;
    }
    let Some(list) = children.remove(&parent) else {
        return;
    };
    let mut groups: Vec<(String, Vec<RawFolder>)> = Vec::new();
    for folder in list {
        let name = folder.name.trim();
        if !name.is_empty()
            && let Some((_, group)) = groups.iter_mut().find(|(group_name, _)| group_name == name)
        {
            group.push(folder);
            continue;
        }
        groups.push((name.to_string(), vec![folder]));
    }
    for (_, group) in groups {
        let id = group
            .iter()
            .map(|folder| folder.id.as_str())
            .min()
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            continue;
        }
        let name = group
            .iter()
            .find(|folder| folder.id == id)
            .map(|folder| folder.name.clone())
            .unwrap_or_else(|| group[0].name.clone());
        let mut playlists = Vec::new();
        let mut merged_children = Vec::new();
        for folder in group {
            playlists.extend(folder.playlists);
            if let Some(mut kids) = children.remove(&Some(folder.id)) {
                for kid in &mut kids {
                    kid.parent = Some(id.clone());
                }
                merged_children.append(&mut kids);
            }
        }
        if !merged_children.is_empty() {
            children
                .entry(Some(id.clone()))
                .or_default()
                .append(&mut merged_children);
        }
        out.push(PlaylistFolder {
            id: id.clone(),
            name,
            parent: parent.clone(),
            playlists: Vec::new(),
        });
        let index = out.len() - 1;
        depths.push(depth);
        build_tree(Some(id), children, out, depths, depth + 1);
        out[index].playlists = playlists;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn raw(id: &str, name: &str, parent: Option<&str>, playlists: &[&str]) -> RawFolder {
        RawFolder {
            id: id.into(),
            name: name.into(),
            parent: parent.map(str::to_string),
            playlists: playlists.iter().map(|id| (*id).to_string()).collect(),
        }
    }

    #[test]
    fn tidy_orders_parents_and_keeps_deepest_playlist_once() {
        let folders = tidy(vec![
            raw("p.top", "Top", None, &["p.song"]),
            raw("p.in", "Inside", Some("p.top"), &["p.song"]),
        ]);
        assert_eq!(folders.len(), 2);
        assert_eq!(folders[0].id, "p.top");
        assert_eq!(folders[1].parent.as_deref(), Some("p.top"));
        assert!(folders[0].playlists.is_empty());
        assert_eq!(folders[1].playlists, ["p.song"]);
    }

    #[test]
    fn tidy_merges_same_named_copies_and_their_children() {
        let folders = tidy(vec![
            raw("p.b", "Road Trip", None, &["p.1"]),
            raw("p.a", "Road Trip", None, &["p.2"]),
            raw("p.c", "Day", Some("p.b"), &["p.3"]),
            raw("p.d", "Day", Some("p.a"), &["p.4"]),
        ]);
        assert_eq!(folders.len(), 2);
        assert_eq!(folders[0].id, "p.a");
        assert_eq!(folders[0].playlists, ["p.1", "p.2"]);
        assert_eq!(folders[1].id, "p.c");
        assert_eq!(folders[1].parent.as_deref(), Some("p.a"));
        assert_eq!(folders[1].playlists, ["p.3", "p.4"]);
    }
}
