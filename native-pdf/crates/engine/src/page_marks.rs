//! Removable pagination marks through the pinned writer; existing content objects stay immutable.
use crate::transaction::{Mutation, Staged};
use crate::verify::{AllowedChanges, failure};
use chrono::Datelike;
use dfv_pdf_protocol::{ExecutionControl, errors::{ErrorBody, INVALID_ARGUMENT, REFUSED}};
use pdfcraft_cos::{Document, Object};
use pdfcraft_edit::{Context, HeaderFooter, MarkKind, Watermark};
use serde_json::{Map, Value, json};
use std::collections::BTreeSet;

pub const KINDS: [&str; 4] = ["page.header_footer", "page.remove_header_footer", "page.watermark", "page.remove_watermark"];
fn bad(message: &str)->ErrorBody {ErrorBody::new(INVALID_ARGUMENT,message)}
fn refused(message: &str)->ErrorBody {ErrorBody::new(REFUSED,message).reason("page_mark_unsupported")}
pub struct MarkMutation {kind:String,pages:Vec<usize>,header:Option<HeaderFooter>,watermark:Option<Watermark>,context:Context}
impl MarkMutation {
    pub fn parse(command:&Map<String,Value>,count:usize)->Result<Self,ErrorBody> {
        let kind=command.get("kind").and_then(Value::as_str).unwrap_or("").to_owned();
        let raw=command.get("pages").and_then(Value::as_array).filter(|v|!v.is_empty() && v.len()<=10_000).ok_or_else(||bad("Choose a nonempty page range."))?;
        let mut pages=raw.iter().map(|v|v.as_u64().and_then(|n|usize::try_from(n).ok()).filter(|p|*p<count).ok_or_else(||bad("A selected page does not exist."))).collect::<Result<Vec<_>,_>>()?;
        pages.sort_unstable(); if pages.windows(2).any(|p|p[0]==p[1]) {return Err(bad("A page may be selected only once."));}
        let mut header=None;let mut watermark=None;
        if kind=="page.header_footer" {
            let raw=command.get("text").and_then(Value::as_array).filter(|v|v.len()==6).ok_or_else(||bad("Supply the six header/footer slots."))?;
            let mut hf=HeaderFooter::default();
            for (slot,value) in hf.text.iter_mut().zip(raw) {*slot=value.as_str().filter(|s|s.len()<=4096).ok_or_else(||bad("Header/footer text exceeds its limit."))?.to_owned();}
            hf.font_size=crate::drawing::number(command.get("font_size"),10.0,1.0,200.0)?;
            if let Some(v)=command.get("color") {hf.color=crate::drawing::color(v)?;}
            if let Some(v)=command.get("margins") {hf.margins=crate::drawing::values(v)?;if hf.margins.iter().any(|m|*m<0.0 || *m>10000.0){return Err(bad("Margins must be between 0 and 10000 points."));}}
            hf.start_number=command.get("start_number").map(|v|v.as_u64().and_then(|n|u32::try_from(n).ok()).filter(|n|*n>0).ok_or_else(||bad("Choose a positive page start number."))).transpose()?.unwrap_or(1);
            if hf.first_undrawable().is_some(){return Err(refused("The header/footer font cannot draw this text. Use Western European characters."));}
            header=Some(hf);
        } else if kind=="page.watermark" {
            let text=command.get("text").and_then(Value::as_str).filter(|s|!s.trim().is_empty() && s.len()<=4096).ok_or_else(||bad("Enter watermark text within 4096 bytes."))?.to_owned();
            let mut wm=Watermark{text,..Default::default()};
            wm.opacity=crate::drawing::number(command.get("opacity"),0.25,0.0,1.0)?;
            wm.rotation=crate::drawing::number(command.get("rotation"),45.0,-360.0,360.0)?;
            wm.font_size=crate::drawing::number(command.get("font_size"),0.0,0.0,300.0)?;
            if let Some(v)=command.get("color") {wm.color=crate::drawing::color(v)?;}
            if wm.first_undrawable().is_some(){return Err(refused("The watermark font cannot draw this text. Use Western European characters."));}
            watermark=Some(wm);
        }
        let date=chrono::Utc::now().date_naive();
        Ok(Self{kind,pages,header,watermark,context:Context{date:(date.year() as i64,date.month(),date.day())}})
    }
    fn write(&self,doc:&mut Document)->Result<(),ErrorBody> {
        let result=match self.kind.as_str() {
            "page.header_footer"=>pdfcraft_edit::add_header_footer(doc,&self.pages,self.header.as_ref().ok_or_else(||bad("Missing header settings."))?,true,&self.context),
            "page.watermark"=>pdfcraft_edit::add_watermark(doc,&self.pages,self.watermark.as_ref().ok_or_else(||bad("Missing watermark settings."))?,true),
            "page.remove_header_footer"=>pdfcraft_edit::remove_marks(doc,&self.pages,MarkKind::HeaderFooter).map(|_|()),
            "page.remove_watermark"=>pdfcraft_edit::remove_marks(doc,&self.pages,MarkKind::Watermark).map(|_|()),
            _=>return Err(bad("Unsupported page mark operation.")),
        };
        result.map_err(|_|refused("The page mark could not be written safely. Nothing was saved."))
    }
}
impl Mutation for MarkMutation {
    fn label(&self)->&str {&self.kind}
    fn apply(&self,doc:&mut Document,control:Option<&ExecutionControl>)->Result<Option<Staged>,ErrorBody> {
        let pages=pdfcraft_model::pages(doc);let adding=self.header.is_some() || self.watermark.is_some();
        let mut candidate=doc.clone();self.write(&mut candidate)?;let updated=pdfcraft_model::pages(&candidate);
        for &p in &self.pages {
            if let Some(c)=control {c.check()?;}
            let page=&pages[p];
            if (page.user_unit(doc)-1.0).abs()>1e-9 {return Err(refused("Pagination marks currently require ordinary PDF units."));}
            if adding {
                // Fixed writer resource names must never replace a definition used by original content.
                if let Some(raw)=page.dict.get(b"Resources") {
                    let old=doc.resolve(raw);let old=old.as_dict().ok_or_else(||refused("Page resources are malformed."))?;
                    let new=candidate.resolve(updated[p].dict.get(b"Resources").ok_or_else(||refused("Missing page resources."))?);
                    let new=new.as_dict().ok_or_else(||refused("Page resources are malformed."))?;
                    for (key,value) in old.iter() {
                        if key.as_slice()==b"Font" || key.as_slice()==b"ExtGState" {
                            let old=doc.resolve(value);let old=old.as_dict().ok_or_else(||refused("Malformed page font or graphics resources."))?;
                            let fresh=new.get(key).map(|v|candidate.resolve(v)).ok_or_else(||refused("Missing page resources."))?;
                            let fresh=fresh.as_dict().ok_or_else(||refused("Malformed new page resources."))?;
                            if old.iter().any(|(k,v)|fresh.get(k)!=Some(v)) {return Err(refused("A reserved pagination resource is already used by page content."));}
                        } else if new.get(key)!=Some(value) {return Err(refused("Pagination would replace an existing resource."));}
                    }
                }
            }
        }
        *doc=candidate;
        let objects:BTreeSet<_>=self.pages.iter().map(|p|pages[*p].obj.num).collect();
        Ok(Some(Staged{allowed:AllowedChanges{objects,new_objects:adding,pages:self.pages.iter().copied().collect(),moves_text:true,..Default::default()},fields:Map::from_iter([("reason".into(),json!(if adding {"Page marks saved."} else {"Generated page marks removed."}))])}))
    }
    fn check(&self,before:&Document,after:&Document)->Result<(),ErrorBody> {
        let old=pdfcraft_model::pages(before);let new=pdfcraft_model::pages(after);
        let mut reference=before.clone();self.write(&mut reference)?;let expected=pdfcraft_model::pages(&reference);
        if old.len()!=new.len(){return Err(failure("mark_pages","Pagination changed the page count."));}
        for (p,(a,b)) in old.iter().zip(&new).enumerate() {
            if a.obj!=b.obj || b.dict!=expected[p].dict {return Err(failure("mark_properties","Pagination properties did not read back exactly."));}
            if !self.pages.contains(&p) && a.dict!=b.dict {return Err(failure("mark_scope","An unselected page changed."));}
            if self.pages.contains(&p) {
                let streams=|doc:&Document,d:&pdfcraft_cos::Dict|->Result<Vec<Vec<u8>>,ErrorBody>{
                    let Some(raw)=d.get(b"Contents") else{return Ok(Vec::new());};let value=doc.resolve(raw);
                    let list=match value.as_ref(){Object::Array(a)=>a.clone(),Object::Null=>Vec::new(),_=>vec![raw.clone()]};
                    if list.len()>100_000 {return Err(refused("Too many page content streams."));}
                    list.iter().map(|r|{let value=doc.resolve(r);let Object::Stream(s)=value.as_ref() else {return Err(refused("Malformed page content."));};s.decoded_within(16<<20).map_err(|_|refused("Page content exceeds the mark verification budget."))}).collect()
                };
                if streams(after,&b.dict)?!=streams(&reference,&expected[p].dict)? {return Err(failure("mark_content","Pagination content did not read back exactly."));}
            }
        }
        Ok(())
    }
}
