//! A page added after a full one, of the same size and shape, for what no longer fits there and cannot go on to the
//! page that follows. It starts empty: no header, footer or page number is made up for it.
use super::*;

/// `document` with an empty page after page `index`, and the objects that changed for it.
pub(super) fn add(document: &Document, index: usize) -> Result<(Document, BTreeSet<u32>), ErrorBody> {
    let refuse = || refused("next_page_missing", "There is no next page to continue on and none could be added; nothing was changed.");
    let pages = pdfcraft_model::pages(document);
    let here = pages.get(index).ok_or_else(refuse)?;
    let mut out = document.clone();
    let mut objects = BTreeSet::new();
    let parent = here.dict.reference(b"Parent").ok_or_else(refuse)?;
    let mut page = Dict::new();
    page.set(b"Type".to_vec(), Object::name("Page"));
    page.set(b"Parent".to_vec(), Object::Ref(parent));
    page.set(b"MediaBox".to_vec(), here.dict.get(b"MediaBox").cloned().ok_or_else(refuse)?);
    page.set(b"CropBox".to_vec(), Object::Array(here.crop(document).map(num).to_vec()));
    page.set(b"Rotate".to_vec(), Object::Int(here.rotation(document) as i64));
    let mut resources = Dict::new();
    resources.set(b"Font".to_vec(), Object::Dict(Dict::new()));
    page.set(b"Resources".to_vec(), Object::Dict(resources));
    let new = out.add(Object::Dict(page));
    // Every node above counts one page more; the nearest one lists it.
    let (mut node, mut child) = (Some(parent), Some(here.obj));
    while let Some(at) = node {
        if !objects.insert(at.num) {
            return Err(refuse());
        }
        let dict = out.dict(&Object::Ref(at)).ok_or_else(refuse)?;
        let count = dict.get(b"Count").and_then(|c| out.resolve(c).as_f64()).ok_or_else(refuse)?;
        let kids = match child.take() {
            Some(child) => {
                let mut kids = dict.get(b"Kids").and_then(|k| out.resolve(k).as_array().cloned()).ok_or_else(refuse)?;
                let place = kids.iter().position(|k| k.as_ref() == Some(child)).ok_or_else(refuse)?;
                kids.insert(place + 1, Object::Ref(new));
                Some(kids)
            }
            None => None,
        };
        node = dict.reference(b"Parent");
        out.update_dict(at, |d| {
            d.set(b"Count".to_vec(), Object::Int(count as i64 + 1));
            if let Some(kids) = kids {
                d.set(b"Kids".to_vec(), Object::Array(kids));
            }
        })
        .map_err(|_| refuse())?;
    }
    labels(&mut out, index, &mut objects)?;
    let out = saved(&out)?;
    let now = pdfcraft_model::pages(&out);
    let mut same = now.iter().map(|p| p.obj).collect::<Vec<_>>();
    if same.len() != pages.len() + 1 || same.remove(index + 1) != new || !same.iter().eq(pages.iter().map(|p| &p.obj)) {
        return Err(refuse());
    }
    Ok((out, objects))
}

/// The page labels that begin after page `index` begin one page later.
/// shortcut: labels kept in a tree of several nodes are refused; walk it when a document needs that.
fn labels(document: &mut Document, index: usize, objects: &mut BTreeSet<u32>) -> Result<(), ErrorBody> {
    let refuse = || refused("next_page_labels_unsupported", "The document's page numbering could not be kept right with a page added; nothing was changed.");
    let root = document.root().ok_or_else(refuse)?;
    let catalog = document.dict(&Object::Ref(root)).ok_or_else(refuse)?;
    let Some(entry) = catalog.get(b"PageLabels").cloned() else { return Ok(()) };
    let mut tree = document.dict(&entry).ok_or_else(refuse)?;
    let mut nums = match tree.get(b"Nums").map(|n| document.resolve(n).as_array().cloned()) {
        Some(Some(nums)) if !tree.contains(b"Kids") => nums,
        _ => return Err(refuse()),
    };
    for key in nums.iter_mut().step_by(2) {
        let at = key.as_f64().ok_or_else(refuse)?;
        if at > index as f64 {
            *key = Object::Int(at as i64 + 1);
        }
    }
    tree.set(b"Nums".to_vec(), Object::Array(nums));
    match entry {
        Object::Ref(at) => {
            objects.insert(at.num);
            document.set(at, Object::Dict(tree));
        }
        _ => {
            objects.insert(root.num);
            document.update_dict(root, |d| d.set(b"PageLabels".to_vec(), Object::Dict(tree))).map_err(|_| refuse())?;
        }
    }
    Ok(())
}

/// What the edit may change besides its own objects, once a page was added.
pub(super) fn allow(staged: &mut Staged, document: &Document, objects: BTreeSet<u32>) {
    let count = pdfcraft_model::pages(document).len();
    staged.allowed.objects.extend(objects);
    staged.allowed.new_objects = true;
    staged.allowed.page_count = Some(count);
    staged.allowed.layout = true;
    staged.allowed.pages = (0..count).collect();
}

/// Whether page `index` may be followed by an added one: slides are not text that runs on.
pub(super) fn fits(document: &Document, index: usize) -> bool {
    pdfcraft_model::pages(document).get(index).is_some_and(|p| {
        let crop = p.crop(document);
        crop[2] - crop[0] <= crop[3] - crop[1]
    })
}
