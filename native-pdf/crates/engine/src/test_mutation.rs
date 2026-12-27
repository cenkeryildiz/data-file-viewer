//! Test-only internal mutation exercising the D4.6 transaction framework end to end.
//! Compiled only for unit tests or the non-default `test-mutations` feature; never advertised
//! in capabilities and absent from production builds. It is not a user edit kind.
use crate::transaction::{Fault, Mutation, Staged};
use crate::verify::{AllowedChanges, failure};
use dfv_pdf_protocol::ExecutionControl;
use dfv_pdf_protocol::errors::{ErrorBody, INVALID_ARGUMENT, NOT_FOUND};
use pdfcraft_cos::{Dict, Document, Object};
use serde_json::{Map, Value, json};

pub const KIND: &str = "test.mutation";
const ACTIONS: [&str; 17] = [
    "touch",
    "touch_text",
    "layout",
    "add_object",
    "noop",
    "outside",
    "undeclared_new",
    "trailer",
    "page_count",
    "semantic_fail",
    "corrupt_prefix",
    "truncate",
    "fail_publish",
    "cancel_before_publication",
    "pause_before_publication",
    "pause_after_publication",
    "catalog",
];

#[derive(Debug, Clone)]
pub struct TestMutation {
    pub action: String,
    pub page: usize,
}

impl TestMutation {
    pub fn parse(command: &Map<String, Value>, page_count: usize) -> Result<Self, ErrorBody> {
        let action = command
            .get("action")
            .and_then(Value::as_str)
            .filter(|a| ACTIONS.contains(a))
            .ok_or_else(|| {
                ErrorBody::new(INVALID_ARGUMENT, "Unknown test mutation action.")
                    .detail("allowed", json!(ACTIONS))
            })?;
        let page = command
            .get("page")
            .and_then(Value::as_u64)
            .and_then(|p| usize::try_from(p).ok())
            .filter(|p| *p < page_count)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?;
        Ok(Self {
            action: action.to_owned(),
            page,
        })
    }

    fn touch(staged: &mut Document, page: usize) -> Result<u32, ErrorBody> {
        let pages = pdfcraft_model::pages(staged);
        let target = pages
            .get(page)
            .ok_or_else(|| ErrorBody::new(NOT_FOUND, "No such page."))?
            .obj;
        let next = match staged
            .dict(&Object::Ref(target))
            .and_then(|d| d.get(b"DfvTestRevision").cloned())
        {
            Some(Object::Int(n)) => n + 1,
            _ => 1,
        };
        staged
            .update_dict(target, |d| {
                d.set(b"DfvTestRevision".to_vec(), Object::Int(next))
            })
            .map_err(|_| ErrorBody::new(INVALID_ARGUMENT, "The page is not a dictionary."))?;
        Ok(target.num)
    }
}

impl Mutation for TestMutation {
    fn label(&self) -> &str {
        KIND
    }

    fn apply(
        &self,
        staged: &mut Document,
        _control: Option<&ExecutionControl>,
    ) -> Result<Option<Staged>, ErrorBody> {
        if self.action == "noop" {
            return Ok(None);
        }
        let page_obj = Self::touch(staged, self.page)?;
        let mut allowed = AllowedChanges {
            pages: [self.page].into(),
            objects: [page_obj].into(),
            ..AllowedChanges::default()
        };
        match self.action.as_str() {
            "touch_text" => allowed.moves_text = true,
            "layout" => allowed.layout = true,
            "add_object" | "undeclared_new" => {
                let added = staged.add(Object::Dict(Dict::new()));
                let target = pdfcraft_model::pages(staged)[self.page].obj;
                staged
                    .update_dict(target, |d| {
                        d.set(b"DfvTestRef".to_vec(), Object::Ref(added))
                    })
                    .map_err(|_| {
                        ErrorBody::new(INVALID_ARGUMENT, "The page is not a dictionary.")
                    })?;
                allowed.new_objects = self.action == "add_object";
            }
            "outside" => {
                let count = pdfcraft_model::pages(staged).len();
                if count > 1 {
                    Self::touch(staged, (self.page + 1) % count)?;
                } else if let Some(root) = staged.root() {
                    staged
                        .update_dict(root, |d| d.set(b"DfvTestOutside".to_vec(), Object::Int(1)))
                        .map_err(|_| ErrorBody::new(INVALID_ARGUMENT, "No catalog."))?;
                }
            }
            "catalog" => {
                if let Some(root) = staged.root() {
                    staged
                        .update_dict(root, |d| d.set(b"DfvTestCatalog".to_vec(), Object::Int(1)))
                        .map_err(|_| ErrorBody::new(INVALID_ARGUMENT, "No catalog."))?;
                }
            }
            "trailer" => staged
                .trailer_mut()
                .set(b"DfvTestTrailer".to_vec(), Object::Int(1)),
            "page_count" => allowed.page_count = Some(pdfcraft_model::pages(staged).len() + 1),
            _ => {}
        }
        let mut fields = Map::new();
        fields.insert(
            "reason".into(),
            json!(format!("test mutation {}", self.action)),
        );
        Ok(Some(Staged { allowed, fields }))
    }

    fn check(&self, _before: &Document, after: &Document) -> Result<(), ErrorBody> {
        if self.action == "semantic_fail" {
            return Err(failure(
                "semantic",
                "The kind-specific check rejected the result.",
            ));
        }
        // The reopened candidate must carry the staged marker on the declared page.
        let page = pdfcraft_model::pages(after)
            .get(self.page)
            .map(|p| p.obj)
            .and_then(|r| after.dict(&Object::Ref(r)));
        if page.is_none_or(|d| !matches!(d.get(b"DfvTestRevision"), Some(Object::Int(_)))) {
            return Err(failure("semantic", "The edited marker did not read back."));
        }
        Ok(())
    }

    fn fault(&self) -> Fault {
        match self.action.as_str() {
            "corrupt_prefix" => Fault::CorruptPrefix,
            "truncate" => Fault::Truncate,
            "fail_publish" => Fault::FailPublish,
            "cancel_before_publication" => Fault::CancelBeforePublication,
            "pause_before_publication" => Fault::PauseBeforePublication,
            "pause_after_publication" => Fault::PauseAfterPublication,
            _ => Fault::None,
        }
    }
}
