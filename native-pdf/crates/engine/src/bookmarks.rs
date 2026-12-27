//! Surgical outline edits via the pinned organizer, fenced by complete ownership and readback checks.
use crate::transaction::{Mutation, Staged};
use crate::verify::{AllowedChanges, failure};
use dfv_pdf_protocol::ExecutionControl;
use dfv_pdf_protocol::errors::{ErrorBody, INVALID_ARGUMENT, REFUSED, RESOURCE_LIMIT};
use pdfcraft_cos::{Dict, Document, ObjRef, Object};
use pdfcraft_organize::{self as outline, OutlineEntry};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashMap, HashSet};

pub const KINDS: [&str; 7] = [
    "bookmark.add",
    "bookmark.rename",
    "bookmark.target",
    "bookmark.move",
    "bookmark.delete",
    "bookmark.open",
    "bookmark.promote",
];
const MAX_ITEMS: usize = 10_000;
const MAX_DEPTH: usize = 32;
fn bad(message: &str) -> ErrorBody {
    ErrorBody::new(INVALID_ARGUMENT, message)
}
fn unsupported() -> ErrorBody {
    ErrorBody::new(
        REFUSED,
        "This bookmark tree has malformed, shared or unsupported links. It was left unchanged.",
    )
    .reason("bookmark_structure_unsupported")
}
fn limit() -> ErrorBody {
    ErrorBody::new(
        RESOURCE_LIMIT,
        "Bookmarks exceed the native item, depth or title budget.",
    )
    .reason("bookmark_limit")
}
fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}
fn dict(document: &Document, object: ObjRef) -> Result<Dict, ErrorBody> {
    document
        .try_get(object.num)
        .ok()
        .and_then(|o| o.as_dict().cloned())
        .ok_or_else(unsupported)
}
fn link(dict: &Dict, key: &[u8]) -> Result<Option<ObjRef>, ErrorBody> {
    match dict.get(key) {
        None | Some(Object::Null) => Ok(None),
        Some(Object::Ref(r)) => Ok(Some(*r)),
        _ => Err(unsupported()),
    }
}
fn stored_title(document: &Document, dict: &Dict) -> Result<String, ErrorBody> {
    let value = document.resolve(dict.get(b"Title").ok_or_else(unsupported)?);
    let text = match value.as_ref() {
        Object::String(s) if s.bytes.len() <= 16_386 => s.to_text(),
        Object::Name(n) if n.len() <= 8192 => String::from_utf8_lossy(n).into_owned(),
        _ => return Err(unsupported()),
    };
    if text.len() > 8192 {
        return Err(limit());
    }
    Ok(text)
}
struct Node {
    object: ObjRef,
    path: Vec<usize>,
    dict: Dict,
}
struct Tree {
    catalog: ObjRef,
    root: Option<ObjRef>,
    nodes: Vec<Node>,
    children: HashMap<Option<ObjRef>, Vec<ObjRef>>,
}
impl Tree {
    fn read(document: &Document, control: Option<&ExecutionControl>) -> Result<Self, ErrorBody> {
        checkpoint(control)?;
        let catalog = document.root().ok_or_else(unsupported)?;
        let root = link(&dict(document, catalog)?, b"Outlines")?;
        let mut tree = Self {
            catalog,
            root,
            nodes: Vec::new(),
            children: HashMap::from([(None, Vec::new())]),
        };
        let Some(root) = root else {
            return Ok(tree);
        };
        let model_pages = pdfcraft_model::pages(document);
        let mut pages: HashSet<_> = HashSet::from([catalog.num]);
        for page in &model_pages {
            let mut next = Some(page.obj);
            let mut depth = 0;
            while let Some(object) = next {
                if !pages.insert(object.num) {
                    break;
                }
                depth += 1;
                if depth > 128 {
                    return Err(limit());
                }
                next = link(&dict(document, object)?, b"Parent")?;
            }
        }
        if let Some(root) = link(&dict(document, catalog)?, b"Pages")? {
            pages.insert(root.num);
        }
        if pages.contains(&root.num) {
            return Err(unsupported());
        }
        let mut seen = HashSet::from([root.num]);
        let mut pending = vec![(root, None, Vec::<usize>::new())];
        let mut bytes = 0usize;
        while let Some((owner, key, path)) = pending.pop() {
            checkpoint(control)?;
            let parent = dict(document, owner)?;
            if owner == root && parent.name(b"Type").is_some_and(|t| t != b"Outlines") {
                return Err(unsupported());
            }
            let mut next = link(&parent, b"First")?;
            let mut previous = None;
            let mut children = Vec::new();
            while let Some(object) = next {
                checkpoint(control)?;
                if tree.nodes.len() >= MAX_ITEMS || path.len() >= MAX_DEPTH {
                    return Err(limit());
                }
                if !seen.insert(object.num) || pages.contains(&object.num) {
                    return Err(unsupported());
                }
                let d = dict(document, object)?;
                if d.name(b"Type").is_some_and(|t| t != b"OutlineItem") {
                    return Err(unsupported());
                }
                if link(&d, b"Parent")? != Some(owner) || link(&d, b"Prev")? != previous {
                    return Err(unsupported());
                }
                if d.get(b"Count").is_some_and(|v| {
                    !matches!(v, Object::Null)
                        && !v
                            .as_int()
                            .is_some_and(|v| v.checked_abs().is_some_and(|v| v <= MAX_ITEMS as i64))
                }) {
                    return Err(unsupported());
                }
                bytes = bytes.saturating_add(stored_title(document, &d)?.len());
                if bytes > 1 << 20 {
                    return Err(limit());
                }
                let mut child_path = path.clone();
                child_path.push(children.len());
                next = link(&d, b"Next")?;
                pending.push((object, Some(object), child_path.clone()));
                tree.nodes.push(Node {
                    object,
                    path: child_path,
                    dict: d,
                });
                children.push(object);
                previous = Some(object);
            }
            if link(&parent, b"Last")? != previous {
                return Err(unsupported());
            }
            tree.children.insert(key, children);
        }
        tree.nodes.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(tree)
    }
    fn at(&self, path: &[usize]) -> Result<&Node, ErrorBody> {
        self.nodes
            .iter()
            .find(|n| n.path == path)
            .ok_or_else(|| bad("The bookmark no longer exists at that location."))
    }
    fn parent(&self, path: &[usize]) -> Result<Option<ObjRef>, ErrorBody> {
        if path.is_empty() {
            Ok(None)
        } else {
            Ok(Some(self.at(path)?.object))
        }
    }
}
fn path(value: Option<&Value>, empty: bool) -> Result<Vec<usize>, ErrorBody> {
    let values = value
        .and_then(Value::as_array)
        .filter(|v| v.len() <= MAX_DEPTH && (empty || !v.is_empty()))
        .ok_or_else(|| bad("Choose a valid bookmark path."))?;
    values
        .iter()
        .map(|v| {
            v.as_u64()
                .and_then(|n| usize::try_from(n).ok())
                .filter(|n| *n < MAX_ITEMS)
                .ok_or_else(|| bad("The bookmark path is invalid."))
        })
        .collect()
}
fn title(value: Option<&Value>) -> Result<String, ErrorBody> {
    value
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty() && s.len() <= 8192)
        .map(str::to_owned)
        .ok_or_else(|| bad("Enter a bookmark title within 8192 UTF-8 bytes."))
}
fn index(value: Option<&Value>) -> Result<usize, ErrorBody> {
    match value {
        None => Ok(MAX_ITEMS),
        Some(v) => v
            .as_u64()
            .and_then(|v| usize::try_from(v).ok())
            .filter(|v| *v <= MAX_ITEMS)
            .ok_or_else(|| bad("The bookmark insertion position is invalid.")),
    }
}
enum Edit {
    Add {
        parent: Vec<usize>,
        index: usize,
        title: String,
        page: usize,
    },
    Rename {
        path: Vec<usize>,
        title: String,
    },
    Target {
        path: Vec<usize>,
        page: usize,
    },
    Move {
        path: Vec<usize>,
        parent: Vec<usize>,
        index: usize,
    },
    Delete(Vec<usize>),
    Open {
        path: Vec<usize>,
        open: bool,
    },
    Promote {
        title: String,
        entries: Vec<OutlineEntry>,
    },
}
pub struct BookmarkMutation {
    kind: String,
    edit: Edit,
}
impl BookmarkMutation {
    pub fn parse(command: &Map<String, Value>, pages: usize) -> Result<Self, ErrorBody> {
        let page = |value: Option<&Value>| {
            value
                .and_then(Value::as_u64)
                .and_then(|p| usize::try_from(p).ok())
                .filter(|p| *p < pages)
                .ok_or_else(|| bad("Choose a page in this document."))
        };
        let kind = command.get("kind").and_then(Value::as_str).unwrap_or("");
        let edit = match kind {
            "bookmark.add" => Edit::Add {
                parent: path(command.get("parent"), true)?,
                index: index(command.get("index"))?,
                title: title(command.get("title"))?,
                page: page(command.get("page"))?,
            },
            "bookmark.rename" => Edit::Rename {
                path: path(command.get("path"), false)?,
                title: title(command.get("title"))?,
            },
            "bookmark.target" => Edit::Target {
                path: path(command.get("path"), false)?,
                page: page(command.get("page"))?,
            },
            "bookmark.move" => Edit::Move {
                path: path(command.get("path"), false)?,
                parent: path(command.get("parent"), true)?,
                index: index(command.get("index"))?,
            },
            "bookmark.delete" => Edit::Delete(path(command.get("path"), false)?),
            "bookmark.open" => Edit::Open {
                path: path(command.get("path"), false)?,
                open: command
                    .get("open")
                    .and_then(Value::as_bool)
                    .ok_or_else(|| bad("Choose expanded or collapsed."))?,
            },
            "bookmark.promote" => {
                let raw = command
                    .get("entries")
                    .and_then(Value::as_array)
                    .filter(|a| !a.is_empty() && a.len() < MAX_ITEMS)
                    .ok_or_else(|| bad("Select detected headings to add as bookmarks."))?;
                let mut bytes = 0;
                let entries = raw
                    .iter()
                    .map(|v| {
                        let title = title(v.get("title"))?;
                        bytes += title.len();
                        if bytes > 1 << 20 {
                            return Err(limit());
                        }
                        let level = v
                            .get("level")
                            .and_then(Value::as_u64)
                            .filter(|v| (1..MAX_DEPTH as u64).contains(v))
                            .ok_or_else(|| {
                                bad("Heading nesting exceeds the supported bookmark depth.")
                            })? as u8;
                        Ok(OutlineEntry {
                            level,
                            title,
                            page: page(v.get("page"))?,
                            element: None,
                        })
                    })
                    .collect::<Result<Vec<_>, ErrorBody>>()?;
                Edit::Promote {
                    title: title(command.get("title"))?,
                    entries,
                }
            }
            _ => return Err(bad("This bookmark operation is unsupported.")),
        };
        Ok(Self {
            kind: kind.to_owned(),
            edit,
        })
    }
}
impl Mutation for BookmarkMutation {
    fn label(&self) -> &str {
        &self.kind
    }
    fn apply(
        &self,
        document: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        let tree = Tree::read(document, control)?;
        let added = match &self.edit {
            Edit::Add { .. } => 1,
            Edit::Promote { entries, .. } => entries.len() + 1,
            _ => 0,
        };
        if tree.nodes.len() + added > MAX_ITEMS {
            return Err(limit());
        }
        if let Edit::Rename { path, title } = &self.edit
            && stored_title(document, &tree.at(path)?.dict)? == *title {
                return Ok(None);
            }
        if let Edit::Open { path, open } = &self.edit {
            let item = tree.at(path)?;
            if tree.children[&Some(item.object)].is_empty()
                || (item.dict.int(b"Count").unwrap_or(0) > 0) == *open
            {
                return Ok(None);
            }
        }
        let result = match &self.edit {
            Edit::Add {
                parent,
                index,
                title,
                page,
            } => outline::add_bookmark(document, parent, *index, title, *page).map(Some),
            Edit::Rename { path, title } => {
                outline::rename_bookmark(document, path, title).map(|_| None)
            }
            Edit::Target { path, page } => {
                outline::set_bookmark_page(document, path, *page).map(|_| None)
            }
            Edit::Move {
                path,
                parent,
                index,
            } => outline::move_bookmark(document, path, parent, *index).map(Some),
            Edit::Delete(path) => outline::delete_bookmark(document, path).map(|_| None),
            Edit::Open { path, open } => {
                outline::set_bookmark_open(document, path, *open).map(|_| None)
            }
            Edit::Promote { title, entries } => {
                outline::add_bookmark_tree(document, title, entries).map(Some)
            }
        }
        .map_err(|_| {
            ErrorBody::new(
                REFUSED,
                "The bookmark operation was refused; the document was left unchanged.",
            )
            .reason("bookmark_edit_refused")
        })?;
        checkpoint(control)?;
        let mut objects = BTreeSet::from([tree.catalog.num]);
        objects.extend(tree.root.into_iter().map(|r| r.num));
        objects.extend(tree.nodes.iter().map(|n| n.object.num));
        Ok(Some(Staged {
            allowed: AllowedChanges {
                objects,
                new_objects: added > 0,
                ..Default::default()
            },
            fields: Map::from_iter([
                ("reason".into(), json!("Bookmarks updated.")),
                ("bookmark_path".into(), json!(result)),
            ]),
        }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let old = Tree::read(before, None)?;
        let new = Tree::read(after, None)?;
        let a = pdfcraft_model::pages(before);
        let b = pdfcraft_model::pages(after);
        if a.len() != b.len()
            || a.iter()
                .zip(&b)
                .any(|(a, b)| a.obj != b.obj || a.dict != b.dict)
        {
            return Err(failure(
                "bookmark_pages",
                "A bookmark edit changed page content or geometry.",
            ));
        }
        let mut catalog = dict(before, old.catalog)?;
        let mut actual = dict(after, new.catalog)?;
        catalog.remove(b"Outlines");
        actual.remove(b"Outlines");
        if old.catalog != new.catalog
            || catalog != actual
            || (old.root.is_some() && old.root != new.root)
        {
            return Err(failure(
                "bookmark_catalog",
                "A bookmark edit changed unrelated document metadata.",
            ));
        }
        if let Some(root) = old.root {
            let mut a = dict(before, root)?;
            let mut b = dict(after, root)?;
            for key in [b"First".as_slice(), b"Last"] {
                a.remove(key);
                b.remove(key);
            }
            if !matches!(self.edit, Edit::Rename { .. } | Edit::Target { .. }) {
                a.remove(b"Count");
                b.remove(b"Count");
            }
            if a != b {
                return Err(failure(
                    "bookmark_metadata",
                    "The outline root's metadata changed.",
                ));
            }
        }
        let mut expected = old.children.clone();
        let old_by_id: HashMap<_, _> = old.nodes.iter().map(|n| (n.object, n)).collect();
        let added: Vec<_> = new
            .nodes
            .iter()
            .filter(|n| !old_by_id.contains_key(&n.object))
            .collect();
        let mut changed = None;
        let mut removed = HashSet::new();
        match &self.edit {
            Edit::Add {
                parent,
                index,
                title,
                page,
            } => {
                if added.len() != 1 {
                    return Err(failure(
                        "bookmark_count",
                        "The number of new bookmarks is incorrect.",
                    ));
                }
                let item = added[0];
                check_target(after, &item.dict, title, *page)?;
                let kids = expected
                    .get_mut(&old.parent(parent)?)
                    .ok_or_else(unsupported)?;
                kids.insert((*index).min(kids.len()), item.object);
                expected.insert(Some(item.object), Vec::new());
            }
            Edit::Rename { path, title } => {
                let item = old.at(path)?;
                changed = Some((item.object, b"Title".as_slice()));
                if stored_title(after, &dict(after, item.object)?)? != *title {
                    return Err(failure(
                        "bookmark_title",
                        "The bookmark title did not read back exactly.",
                    ));
                }
            }
            Edit::Target { path, page } => {
                let item = old.at(path)?;
                changed = Some((item.object, b"Dest".as_slice()));
                check_target(
                    after,
                    &dict(after, item.object)?,
                    &stored_title(before, &item.dict)?,
                    *page,
                )?;
            }
            Edit::Move {
                path,
                parent,
                index,
            } => {
                let object = old.at(path)?.object;
                for kids in expected.values_mut() {
                    kids.retain(|r| *r != object);
                }
                let kids = expected
                    .get_mut(&old.parent(parent)?)
                    .ok_or_else(unsupported)?;
                kids.insert((*index).min(kids.len()), object);
            }
            Edit::Delete(path) => {
                removed.extend(
                    old.nodes
                        .iter()
                        .filter(|n| n.path.starts_with(path))
                        .map(|n| n.object),
                );
                expected.retain(|parent, _| !parent.is_some_and(|p| removed.contains(&p)));
                for kids in expected.values_mut() {
                    kids.retain(|r| !removed.contains(r));
                }
            }
            Edit::Open { path, open } => {
                let item = old.at(path)?;
                let actual = dict(after, item.object)?;
                if !old.children[&Some(item.object)].is_empty()
                    && (actual.int(b"Count").unwrap_or(0) > 0) != *open
                {
                    return Err(failure(
                        "bookmark_open",
                        "The bookmark expansion state did not read back exactly.",
                    ));
                }
            }
            Edit::Promote { title, entries } => {
                if added.len() != entries.len() + 1 {
                    return Err(failure(
                        "bookmark_count",
                        "The promoted heading count is incorrect.",
                    ));
                }
                let parent = added[0];
                if stored_title(after, &parent.dict)? != *title {
                    return Err(failure(
                        "bookmark_title",
                        "The heading group title changed.",
                    ));
                }
                expected
                    .get_mut(&None)
                    .ok_or_else(unsupported)?
                    .insert(0, parent.object);
                expected.insert(Some(parent.object), Vec::new());
                let mut stack = vec![(0u8, parent.object)];
                for (entry, item) in entries.iter().zip(added.iter().skip(1)) {
                    check_target(after, &item.dict, &entry.title, entry.page)?;
                    while stack.last().is_some_and(|(level, _)| *level >= entry.level) {
                        stack.pop();
                    }
                    let owner = stack.last().ok_or_else(unsupported)?.1;
                    expected
                        .get_mut(&Some(owner))
                        .ok_or_else(unsupported)?
                        .push(item.object);
                    expected.insert(Some(item.object), Vec::new());
                    stack.push((entry.level, item.object));
                }
            }
        }
        if expected != new.children {
            return Err(failure(
                "bookmark_order",
                "Bookmark identity, order or nesting did not read back exactly.",
            ));
        }
        if !matches!(self.edit, Edit::Rename { .. } | Edit::Target { .. }) {
            let opened = match &self.edit {
                Edit::Add { parent, .. } => old.parent(parent)?.map(|r| (r, true)),
                Edit::Open { path, open } => Some((old.at(path)?.object, *open)),
                _ => None,
            };
            let mut visible = HashMap::<ObjRef, i64>::new();
            let mut expanded = HashMap::<ObjRef, bool>::new();
            for item in new.nodes.iter().rev() {
                let children = &new.children[&Some(item.object)];
                let count = children
                    .iter()
                    .map(|r| 1 + if expanded[r] { visible[r] } else { 0 })
                    .sum::<i64>();
                let open = opened
                    .filter(|(r, _)| *r == item.object)
                    .map(|(_, open)| open)
                    .unwrap_or_else(|| {
                        old_by_id
                            .get(&item.object)
                            .map(|n| n.dict.int(b"Count").unwrap_or(0) > 0)
                            .unwrap_or(matches!(self.edit, Edit::Promote { .. }))
                    });
                let wanted = (!children.is_empty()).then_some(if open { count } else { -count });
                if item.dict.get(b"Count").and_then(Object::as_int) != wanted {
                    return Err(failure(
                        "bookmark_count",
                        "Bookmark expansion counts did not read back exactly.",
                    ));
                }
                visible.insert(item.object, count);
                expanded.insert(item.object, open);
            }
            if let Some(root) = new.root {
                let children = &new.children[&None];
                let count = children
                    .iter()
                    .map(|r| 1 + if expanded[r] { visible[r] } else { 0 })
                    .sum::<i64>();
                if dict(after, root)?.get(b"Count").and_then(Object::as_int)
                    != (!children.is_empty()).then_some(count)
                {
                    return Err(failure(
                        "bookmark_count",
                        "The outline root's expansion count is incorrect.",
                    ));
                }
            }
        }
        for item in &old.nodes {
            let mut wanted = item.dict.clone();
            let mut actual = dict(after, item.object)?;
            if !removed.contains(&item.object) {
                for key in [b"Parent".as_slice(), b"Prev", b"Next", b"First", b"Last"] {
                    wanted.remove(key);
                    actual.remove(key);
                }
                if !matches!(self.edit, Edit::Rename { .. } | Edit::Target { .. }) {
                    wanted.remove(b"Count");
                    actual.remove(b"Count");
                }
                if let Some((object, key)) = changed
                    && object == item.object {
                        wanted.remove(key);
                        actual.remove(key);
                        if key == b"Dest" {
                            wanted.remove(b"A");
                            actual.remove(b"A");
                        }
                    }
            }
            if wanted != actual {
                return Err(failure(
                    "bookmark_metadata",
                    "A bookmark edit changed unrelated title, action, style or metadata.",
                ));
            }
        }
        Ok(())
    }
}
fn check_target(
    document: &Document,
    dict: &Dict,
    title: &str,
    page: usize,
) -> Result<(), ErrorBody> {
    let pages = pdfcraft_model::pages(document);
    let target = pages.get(page).ok_or_else(unsupported)?.obj;
    let expected = Object::Array(vec![
        Object::Ref(target),
        Object::name("XYZ"),
        Object::Null,
        Object::Null,
        Object::Null,
    ]);
    if stored_title(document, dict)? != title
        || dict.get(b"Dest") != Some(&expected)
        || dict.get(b"A").is_some()
    {
        return Err(failure(
            "bookmark_destination",
            "The bookmark title or destination did not read back exactly.",
        ));
    }
    Ok(())
}
