//! Page edits over staged documents. Content/font/image objects remain outside
//! the allowed-change set; reopened page identity and effective attributes are checked.
use crate::transaction::{Mutation, Staged};
use crate::verify::{AllowedChanges, failure, same_dict_as_written};
use dfv_pdf_protocol::{
    ExecutionControl,
    errors::{ErrorBody, INVALID_ARGUMENT, NOT_FOUND, RESOURCE_LIMIT},
};
use pdfcraft_cos::{Document, Object};
use serde_json::{Map, Value, json};
use std::collections::{BTreeSet, HashSet};

pub const KINDS: [&str; 3] = ["page.rotate", "page.delete", "page.reorder"];
const INHERITED: [&[u8]; 4] = [b"Resources", b"MediaBox", b"CropBox", b"Rotate"];
const GRAPH_LIMIT: usize = 100_000;
fn bad(message: impl Into<String>) -> ErrorBody {
    ErrorBody::new(INVALID_ARGUMENT, message)
}
fn checkpoint(control: Option<&ExecutionControl>) -> Result<(), ErrorBody> {
    control.map_or(Ok(()), ExecutionControl::check)
}
fn limit() -> ErrorBody {
    ErrorBody::new(
        RESOURCE_LIMIT,
        "Page structure exceeds the native edit budget.",
    )
    .reason("page_operation_limit")
}

pub struct PageMutation {
    kind: String,
    indices: Vec<usize>,
    degrees: i64,
}
impl PageMutation {
    pub fn parse(command: &Map<String, Value>, count: usize) -> Result<Self, ErrorBody> {
        let kind = command["kind"].as_str().unwrap_or("").to_owned();
        let key = if kind == "page.reorder" {
            "order"
        } else {
            "pages"
        };
        let values = command
            .get(key)
            .filter(|v| !v.is_null())
            .and_then(Value::as_array);
        let mut indices = Vec::new();
        if let Some(values) = values {
            if values.len() > 20_000 {
                return Err(limit());
            }
            for value in values {
                let index = value.as_u64().and_then(|n| usize::try_from(n).ok()).filter(|n| *n < count)
                    .ok_or_else(|| ErrorBody::new(NOT_FOUND, format!("No such page: {value}. This document has {count} page(s), numbered 0 to {}.", count.saturating_sub(1))))?;
                indices.push(index);
            }
        }
        let degrees = command
            .get("degrees")
            .filter(|v| !v.is_null())
            .map(|v| {
                v.as_i64()
                    .ok_or_else(|| bad("Rotation must be an integer."))
            })
            .transpose()?
            .unwrap_or(0);
        if kind == "page.rotate" && degrees % 90 != 0 {
            return Err(bad(format!(
                "Rotation must be a multiple of 90 degrees; got {degrees}."
            )));
        }
        if kind == "page.delete" && indices.is_empty() {
            return Err(bad("No pages given."));
        }
        Ok(Self {
            kind,
            indices,
            degrees,
        })
    }
    fn order(&self, count: usize) -> Result<Vec<usize>, ErrorBody> {
        if self.kind == "page.reorder" {
            let mut sorted = self.indices.clone();
            sorted.sort_unstable();
            if sorted != (0..count).collect::<Vec<_>>() {
                return Err(bad(
                    "ValueError: New order must be a permutation of every page.",
                ));
            }
            Ok(self.indices.clone())
        } else if self.kind == "page.delete" {
            let gone: BTreeSet<_> = self.indices.iter().copied().collect();
            if gone.len() >= count {
                return Err(bad("ValueError: Refusing to delete every page."));
            }
            Ok((0..count).filter(|p| !gone.contains(p)).collect())
        } else {
            Ok((0..count).collect())
        }
    }
}

/// Explicit structural branches the selected operations may reach. Never follow
/// page /Contents, resource /Font or appearance/image streams into the content graph.
fn structural_objects(
    document: &Document,
    control: Option<&ExecutionControl>,
) -> Result<BTreeSet<u32>, ErrorBody> {
    let Some(root) = document.root() else {
        return Err(bad("The document has no catalog."));
    };
    let mut stack = vec![(Object::Ref(root), false, 0usize)];
    let mut seen = HashSet::new();
    let mut allowed = BTreeSet::new();
    let mut work = 0;
    while let Some((object, dynamic, depth)) = stack.pop() {
        checkpoint(control)?;
        work += 1;
        if work > GRAPH_LIMIT || stack.len() > GRAPH_LIMIT || depth > 64 {
            return Err(limit());
        }
        match object {
            Object::Ref(r) => {
                if !seen.insert(r) {
                    continue;
                }
                let value = document
                    .try_get(r.num)
                    .map_err(|_| bad("A page-structure object cannot be read."))?;
                if matches!(value.as_ref(), Object::Stream(_)) {
                    continue;
                }
                allowed.insert(r.num);
                // Each object is visited once, so only nesting within one counts: bookmarks form long /Next chains.
                stack.push(((*value).clone(), dynamic, 0));
            }
            Object::Array(items) => {
                if items.len().saturating_add(stack.len()) > GRAPH_LIMIT {
                    return Err(limit());
                }
                stack.extend(items.into_iter().map(|v| (v, dynamic, depth + 1)));
            }
            Object::Dict(dict) => {
                let typed = dict.name(b"Type").is_some();
                for (key, value) in dict.iter() {
                    let follow = matches!(
                        key.as_slice(),
                        b"Pages"
                            | b"Kids"
                            | b"Parent"
                            | b"Annots"
                            | b"Outlines"
                            | b"First"
                            | b"Last"
                            | b"Next"
                            | b"Prev"
                            | b"Dests"
                            | b"AcroForm"
                            | b"Fields"
                            | b"PageLabels"
                            | b"Nums"
                            | b"OpenAction"
                            | b"A"
                            | b"D"
                            | b"Dest"
                    );
                    if key.as_slice() == b"Names" && !dynamic {
                        // The catalog's name dictionary contains unrelated embedded files
                        // and JavaScript; only its destination branch belongs to page edits.
                        if let Some(names) = document.resolve(value).as_dict() {
                            if let Object::Ref(r) = value {
                                allowed.insert(r.num);
                            }
                            if let Some(dests) = names.get(b"Dests") {
                                stack.push((dests.clone(), true, depth + 1));
                            }
                        }
                    } else if follow || dynamic && !typed {
                        let all = matches!(
                            key.as_slice(),
                            b"Dests" | b"PageLabels" | b"Nums" | b"Names"
                        );
                        stack.push((value.clone(), all || dynamic && !typed, depth + 1));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(allowed)
}

impl Mutation for PageMutation {
    fn label(&self) -> &str {
        &self.kind
    }
    fn apply(
        &self,
        document: &mut Document,
        control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        checkpoint(control)?;
        let before = pdfcraft_model::pages(document);
        let count = before.len();
        let order = self.order(count)?;
        if self.kind == "page.rotate"
            && (self.degrees.rem_euclid(360) == 0 || self.indices.is_empty())
            || self.kind == "page.reorder" && order.iter().enumerate().all(|(a, b)| a == *b)
        {
            return Ok(None);
        }
        let mut objects: BTreeSet<u32> = if self.kind == "page.rotate" {
            self.indices.iter().map(|p| before[*p].obj.num).collect()
        } else {
            structural_objects(document, control)?
        };
        if self.kind == "page.rotate" {
            // Pinned public implementation preserves inherited rotations and repeated indices.
            pdfcraft_organize::rotate_pages(document, &self.indices, self.degrees)
                .map_err(|e| bad(e.to_string()))?;
        } else if self.kind == "page.delete" {
            // The pinned implementation also removes dead named/outline/link destinations
            // and widgets, adjusts label ranges, and refuses deleting every page.
            let whole = document.clone();
            pdfcraft_organize::delete_pages(document, &self.indices)
                .map_err(|e| bad(e.to_string()))?;
            crate::below::tagging::depart(&whole, document, &mut objects)?;
        } else {
            let root = document
                .root()
                .and_then(|r| document.dict(&Object::Ref(r)))
                .and_then(|d| d.reference(b"Pages"))
                .ok_or_else(|| bad("The document has no page tree."))?;
            for page in &before {
                checkpoint(control)?;
                document
                    .update_dict(page.obj, |dict| {
                        for key in INHERITED {
                            if !dict.contains(key)
                                && let Some(value) = page.dict.get(key)
                            {
                                dict.set(key.to_vec(), value.clone());
                            }
                        }
                        dict.set(b"Parent".to_vec(), Object::Ref(root));
                    })
                    .map_err(|e| bad(e.to_string()))?;
            }
            document
                .update_dict(root, |dict| {
                    dict.set(b"Type".to_vec(), Object::name("Pages"));
                    dict.set(
                        b"Kids".to_vec(),
                        Object::Array(order.iter().map(|i| Object::Ref(before[*i].obj)).collect()),
                    );
                    dict.set(b"Count".to_vec(), Object::Int(count as i64));
                    for key in INHERITED {
                        dict.remove(key);
                    }
                    dict.remove(b"Parent");
                })
                .map_err(|e| bad(e.to_string()))?;
            // PageLabels describe physical positions: leave their rules unchanged.
        }
        checkpoint(control)?;
        Ok(Some(Staged {
            allowed: AllowedChanges {
                objects,
                new_objects: self.kind == "page.delete",
                free_objects: self.kind == "page.delete",
                page_count: Some(order.len()),
                layout: true,
                pages: (0..order.len()).collect(),
                ..Default::default()
            },
            fields: Map::from_iter([("pages".into(), json!(order.len()))]),
        }))
    }
    fn check(&self, before: &Document, after: &Document) -> Result<(), ErrorBody> {
        let old = pdfcraft_model::pages(before);
        let new = pdfcraft_model::pages(after);
        let order = self.order(old.len())?;
        if new.len() != order.len() {
            return Err(failure("page_order", "The edited page count is wrong."));
        }
        for (index, &source) in order.iter().enumerate() {
            if new[index].obj != old[source].obj {
                return Err(failure(
                    "page_order",
                    "The saved page order differs from the requested order.",
                ));
            }
            let mut expected = old[source].dict.clone();
            let mut got = new[index].dict.clone();
            expected.remove(b"Parent");
            got.remove(b"Parent");
            if self.kind == "page.rotate" {
                let turns = self.indices.iter().filter(|p| **p == source).count() as i64;
                let rotation = (old[source].rotation(before)
                    + self.degrees.rem_euclid(360) * turns)
                    .rem_euclid(360);
                if new[index].rotation(after) != rotation {
                    return Err(failure(
                        "page_rotation",
                        "The saved rotation differs from the requested rotation.",
                    ));
                }
                expected.remove(b"Rotate");
                got.remove(b"Rotate");
            }
            if expected != got && !same_dict_as_written(&expected, &got) {
                return Err(failure(
                    "page_content",
                    "The page edit changed content or attributes outside its declared structure.",
                ));
            }
        }
        Ok(())
    }
}
