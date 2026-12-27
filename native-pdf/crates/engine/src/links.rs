//! Link properties over the existing annotation writer and verified transaction boundary.
use crate::annotations::{dict_for, entries};
use crate::transaction::{Mutation, Staged};
use crate::verify::{AllowedChanges, failure, same_dict_as_written};
use dfv_pdf_protocol::{ExecutionControl, errors::{ErrorBody, INVALID_ARGUMENT, REFUSED, RESOURCE_LIMIT}};
use pdfcraft_annot::links::{self, Highlight, LinkAction, LinkStyle};
use pdfcraft_cos::{Document, ObjRef, Object};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

pub const KINDS: [&str; 3] = ["link.add", "link.set", "link.delete"];
fn bad(message: &str) -> ErrorBody { ErrorBody::new(INVALID_ARGUMENT, message) }
fn unsupported() -> ErrorBody { ErrorBody::new(REFUSED, "This link has unsupported or shared ownership; it was left unchanged.").reason("link_structure_unsupported") }
pub struct LinkMutation {
    kind: String, page: usize, index: Option<usize>, object: Option<ObjRef>,
    rect: Option<[f64; 4]>, action: Option<LinkAction>, style: Option<LinkStyle>,
}
impl LinkMutation {
    pub fn parse(doc: &Document, command: &Map<String, Value>) -> Result<Self, ErrorBody> {
        let kind = command.get("kind").and_then(Value::as_str).unwrap_or("").to_owned();
        let pages = pdfcraft_model::pages(doc);
        let page = command.get("page").and_then(Value::as_u64).and_then(|p|usize::try_from(p).ok())
            .filter(|p|*p < pages.len()).ok_or_else(||bad("Choose a page in this document."))?;
        let mut index = None; let mut object = None;
        if kind != "link.add" {
            let xref = command.get("xref").and_then(Value::as_u64).and_then(|n|u32::try_from(n).ok()).filter(|n|*n>0).ok_or_else(unsupported)?;
            let mut scanned = 0usize;
            for (p, owner) in pages.iter().enumerate() {
                for (i, raw) in entries(doc, owner)?.iter().enumerate() {
                    scanned += 1;
                    if scanned > 100_000 { return Err(ErrorBody::new(RESOURCE_LIMIT, "Link ownership exceeds the annotation budget.")); }
                    if raw.as_ref().is_some_and(|r|r.num == xref) {
                        let d = dict_for(doc, raw)?;
                        if object.is_some() || p != page || d.name(b"Subtype") != Some(b"Link")
                            || d.int(b"F").unwrap_or(0) & (16 | 64 | 128 | 512) != 0
                            || d.get(b"Popup").is_some() || d.get(b"IRT").is_some()
                            || d.reference(b"P").is_some_and(|r|r != owner.obj) { return Err(unsupported()); }
                        index=Some(i); object=raw.as_ref();
                    }
                }
            }
            if object.is_none() { return Err(unsupported()); }
        }
        let rect = command.get("rect").map(|v|crate::drawing::rect(doc, &pages[page], v)).transpose()?;
        let action = command.get("destination").map(|v| {
            match v.get("kind").and_then(Value::as_str) {
                Some("page") => v.get("page").and_then(Value::as_u64).and_then(|n|usize::try_from(n).ok())
                    .filter(|p|*p<pages.len()).map(LinkAction::Page).ok_or_else(||bad("Choose a destination page.")),
                Some("uri") => {
                    let uri=v.get("uri").and_then(Value::as_str).ok_or_else(||bad("Enter a web or email address."))?;
                    if !uri.is_ascii() || uri.len()>4096 || uri.bytes().any(|b|b<=32 || b==127)
                        || !["https://", "http://", "mailto:"].iter().any(|p|uri.get(..p.len()).is_some_and(|s|s.eq_ignore_ascii_case(p)))
                        || uri.contains('\\') || (!uri.get(..7).is_some_and(|s|s.eq_ignore_ascii_case("mailto:")) && uri.split_once("://").is_none_or(|(_,rest)| {let host=rest.split(['/','?','#']).next().unwrap_or("");host.is_empty() || host.contains('@')})) {
                        return Err(bad("Use an ASCII http, https or mailto address without credentials or spaces."));
                    }
                    Ok(LinkAction::Uri(uri.to_owned()))
                },
                _=>Err(bad("Choose a page or web/email destination.")),
            }
        }).transpose()?;
        let style = command.get("style").map(|v| {
            let boolean=|key|v.get(key).and_then(Value::as_bool).ok_or_else(||bad("Link appearance needs explicit choices."));
            let color=crate::drawing::color(v.get("color").unwrap_or(&Value::Null))?;
            let width=crate::drawing::number(v.get("width"),1.0,0.0,100.0)? / pages[page].user_unit(doc);
            let highlight=match v.get("highlight").and_then(Value::as_str) { Some("none")=>Highlight::None,Some("invert")=>Highlight::Invert,Some("outline")=>Highlight::Outline,Some("inset")=>Highlight::Inset,_=>return Err(bad("Choose a link highlight.")) };
            Ok(LinkStyle{visible:boolean("visible")?,color,width,dashed:boolean("dashed")?,underline:boolean("underline")?,highlight})
        }).transpose()?;
        if kind=="link.add" && (rect.is_none() || action.is_none()) { return Err(bad("A new link needs an area and destination.")); }
        if kind=="link.set" && rect.is_none() && action.is_none() && style.is_none() { return Err(bad("Choose a link property to change.")); }
        Ok(Self{kind,page,index,object,rect,action,style})
    }
    fn write(&self, doc: &mut Document) -> Result<usize, ErrorBody> {
        let result=match self.kind.as_str() {
            "link.add"=>links::add(doc,self.page,self.rect.ok_or_else(unsupported)?,self.action.as_ref().ok_or_else(unsupported)?,&self.style.unwrap_or_default()),
            "link.set"=>links::set(doc,self.page,self.index.ok_or_else(unsupported)?,self.rect,self.action.as_ref(),self.style.as_ref()).map(|_|self.index.unwrap()),
            "link.delete"=>links::delete(doc,self.page,self.index.ok_or_else(unsupported)?).map(|_|self.index.unwrap()),
            _=>return Err(bad("Unsupported link operation.")),
        };
        result.map_err(|_|unsupported())
    }
}
impl Mutation for LinkMutation {
    fn label(&self)->&str { &self.kind }
    fn apply(&self,doc:&mut Document,control:Option<&ExecutionControl>)->Result<Option<Staged>,ErrorBody> {
        if let Some(control)=control {control.check()?;}
        let page=&pdfcraft_model::pages(doc)[self.page];
        let mut objects=BTreeSet::from([page.obj.num]);
        if let Some(Object::Ref(r))=page.dict.get(b"Annots") { objects.insert(r.num); }
        if let Some(r)=self.object {objects.insert(r.num);}
        if entries(doc,page)?.len()>=100_000 && self.kind=="link.add" {return Err(ErrorBody::new(RESOURCE_LIMIT,"The annotation budget is full."));}
        let index=self.write(doc)?;
        let mut fields=Map::from_iter([("reason".into(),json!(if self.kind=="link.delete" {"Link deleted."} else {"Link saved."}))]);
        if self.kind!="link.delete" {
            let page=&pdfcraft_model::pages(doc)[self.page];
            let list=entries(doc,page)?;
            fields.insert("link".into(),json!({"page":self.page,"xref":list.get(index).and_then(Object::as_ref).ok_or_else(unsupported)?.num}));
        }
        Ok(Some(Staged{allowed:AllowedChanges{objects,pages:[self.page].into(),new_objects:self.kind=="link.add",..Default::default()},fields}))
    }
    fn check(&self,before:&Document,after:&Document)->Result<(),ErrorBody> {
        let a=pdfcraft_model::pages(before);let b=pdfcraft_model::pages(after);
        if a.len()!=b.len() {return Err(failure("link_pages","Link editing changed page count."));}
        let old=entries(before,&a[self.page])?;let new=entries(after,&b[self.page])?;
        let mut expected=old.clone();
        match self.kind.as_str() {
            "link.add"=> {if new.len()!=old.len()+1 {return Err(failure("link_count","The new link count is incorrect."));}expected.push(new.last().unwrap().clone());},
            "link.delete"=>{expected.remove(self.index.ok_or_else(unsupported)?);},
            _=>{},
        }
        if expected!=new {return Err(failure("link_order","Link editing changed unrelated annotations or their order."));}
        for (p,(a,b)) in a.iter().zip(&b).enumerate() {
            let mut ad=a.dict.clone();let mut bd=b.dict.clone();
            if p==self.page {ad.remove(b"Annots");bd.remove(b"Annots");}
            else if entries(before,a)?!=entries(after,b)? {return Err(failure("link_owner","An annotation array is shared with another page."));}
            if a.obj!=b.obj || !same_dict_as_written(&ad,&bd) {return Err(failure("link_content","Link editing changed page content or geometry."));}
        }
        for raw in &old {
            if raw.as_ref()==self.object && self.kind=="link.set" {continue;}
            if !same_dict_as_written(&dict_for(before,raw)?,&dict_for(after,raw)?) {return Err(failure("link_metadata","An unrelated annotation changed."));}
        }
        if self.kind=="link.delete" {return Ok(());}
        let actual=dict_for(after,new.get(self.index.unwrap_or(old.len())).ok_or_else(unsupported)?)?;
        // Reuse the writer on an isolated clone to require exact properties, including opaque fields.
        let mut reference=before.clone();let index=self.write(&mut reference)?;
        let page=&pdfcraft_model::pages(&reference)[self.page];
        let expected=dict_for(&reference,&entries(&reference,page)?[index])?;
        if actual.name(b"Subtype")!=Some(b"Link") {return Err(failure("link_type","Link annotation type changed."));}
        if !same_dict_as_written(&actual,&expected) {return Err(failure("link_properties","Link properties did not read back exactly."));}
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use pdfcraft_cos::Dict;

    /// Two pages; page 0 carries one existing link (a direct dictionary other writers produce) and one indirect link.
    fn pdf(annot: &str) -> Vec<u8> {
        let objects = [
            "<< /Type /Catalog /Pages 2 0 R >>".to_owned(),
            "<< /Type /Pages /Kids [3 0 R 4 0 R] /Count 2 >>".to_owned(),
            format!("<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200.0 300.00] /Rotate 0.0 /Annots [{annot}] >>"),
            "<< /Type /Page /Parent 2 0 R /MediaBox [0 0 200 300] >>".to_owned(),
            "<< /Type /Annot /Subtype /Link /Rect [10 10 60 30] /Border [0 0 1] /C [1 0 0] /A << /S /URI /URI (https://example.org/a) >> >>".to_owned(),
        ];
        let mut out = b"%PDF-1.7\n".to_vec();
        let mut offsets = Vec::new();
        for (index, body) in objects.iter().enumerate() {
            offsets.push(out.len());
            out.extend_from_slice(format!("{} 0 obj\n{body}\nendobj\n", index + 1).as_bytes());
        }
        let xref = out.len();
        out.extend_from_slice(format!("xref\n0 {}\n0000000000 65535 f \n", objects.len() + 1).as_bytes());
        for offset in offsets {
            out.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
        }
        out.extend_from_slice(format!("trailer\n<< /Size {} /Root 1 0 R >>\nstartxref\n{xref}\n%%EOF\n", objects.len() + 1).as_bytes());
        out
    }

    /// Open the PDF in a real session, apply one link command and return the reopened published bytes.
    fn run(commands: &[Value]) -> (Vec<Result<Value, ErrorBody>>, Document) {
        use crate::session::Sessions;
        let dir = std::env::temp_dir().join(format!("dfv-link-test-{}", crate::transaction::random_hex(8).unwrap()));
        std::fs::create_dir(&dir).unwrap();
        let source = dir.join("source.pdf");
        std::fs::write(&source, pdf("5 0 R")).unwrap();
        let mut sessions = Sessions::default();
        let opened = sessions.open(json!({"source_path":source}).as_object().unwrap()).unwrap();
        let sid = opened["session_id"].as_str().unwrap().to_owned();
        let mut results = Vec::new();
        for command in commands {
            let state = sessions.state(&sid).unwrap();
            let mut command = command.clone();
            command["doc"] = state["document_id"].clone();
            command["layout"] = state["layout"].clone();
            let params = json!({"command":command});
            results.push(sessions.apply_edit(&sid, state["revision"].as_u64(), None, params.as_object().unwrap(), None));
        }
        let (_, bytes) = sessions.verified_bytes(&sid).map(|(_, v)| ((), v)).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        (results, Document::open(bytes).unwrap())
    }
    fn links_of(doc: &Document, page: usize) -> Vec<Dict> {
        let page = &pdfcraft_model::pages(doc)[page];
        entries(doc, page).unwrap().iter().map(|raw| dict_for(doc, raw).unwrap()).collect()
    }
    fn uri(link: &Dict, doc: &Document) -> String {
        let action = doc.resolve(link.get(b"A").unwrap()).as_dict().unwrap().clone();
        String::from_utf8(doc.resolve(action.get(b"URI").unwrap()).as_string().unwrap().bytes.clone()).unwrap()
    }

    /// A page whose geometry is written with integral real numbers (`200.0`) is rewritten with integers when its
    /// annotation list changes. That is the same geometry: the edit must succeed and read back.
    #[test]
    fn link_edits_succeed_and_read_back_on_pages_with_real_number_geometry() {
        let (results, doc) = run(&[
            json!({"kind":"link.add","page":0,"rect":[20,20,120,60],"destination":{"kind":"uri","uri":"https://example.org/x?a=(b)"},
                   "style":{"visible":true,"dashed":false,"underline":true,"highlight":"outline","color":[0.1,0.25,0.9],"width":2}}),
            json!({"kind":"link.add","page":0,"rect":[20.3,70.7,120.1,110.9],"destination":{"kind":"page","page":1}}),
            json!({"kind":"link.set","page":0,"xref":5,"destination":{"kind":"uri","uri":"mailto:a@b.org"}}),
        ]);
        for (i, r) in results.iter().enumerate() {
            assert!(r.is_ok(), "command {i} was refused: {r:?}");
        }
        let links = links_of(&doc, 0);
        assert_eq!(links.len(), 3);
        assert_eq!(uri(&links[0], &doc), "mailto:a@b.org");
        assert_eq!(uri(&links[1], &doc), "https://example.org/x?a=(b)");
        assert_eq!(links[1].name(b"H"), Some(b"O".as_slice()));
        let rect: Vec<f64> = doc.resolve(links[1].get(b"Rect").unwrap()).as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect();
        assert_eq!(rect, [20.0, 240.0, 120.0, 280.0], "display y is flipped against the 300-point page");
        assert!(links[2].get(b"Dest").is_some());
        // The page keeps its real-number geometry values (as integers) and nothing else changed.
        let page = &pdfcraft_model::pages(&doc)[0];
        assert_eq!(page.dict.get(b"MediaBox").map(|m| doc.resolve(m).as_array().unwrap().iter().map(|v| v.as_f64().unwrap()).collect::<Vec<_>>()), Some(vec![0.0, 0.0, 200.0, 300.0]));
        let (results, doc) = run(&[json!({"kind":"link.delete","page":0,"xref":5})]);
        assert!(results[0].is_ok(), "{results:?}");
        assert!(links_of(&doc, 0).is_empty());
    }

    #[test]
    fn credential_and_unsafe_addresses_stay_refused_and_change_nothing() {
        let commands: Vec<Value> = ["https://user:pass@example.org/", "https://example.org/a b", "javascript:alert(1)", "https://example.org\\x", "ftp://example.org/"]
            .iter()
            .map(|u| json!({"kind":"link.add","page":0,"rect":[20,20,120,60],"destination":{"kind":"uri","uri":u}}))
            .collect();
        let (results, doc) = run(&commands);
        for r in &results {
            assert_eq!(r.as_ref().unwrap_err().code, INVALID_ARGUMENT, "{r:?}");
        }
        assert_eq!(links_of(&doc, 0).len(), 1);
    }
}
