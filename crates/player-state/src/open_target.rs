//! Lexically validated local source and optional playlist occurrence.
//! Construction never inspects the filesystem; the background owner checks identity.
use crate::{Budget, Error, ItemId};
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OpenTarget {
    path: PathBuf,
    item: Option<ItemId>,
}
impl OpenTarget {
    pub fn new(path: PathBuf, item: Option<ItemId>) -> Result<Self, Error> {
        let text = path
            .to_str()
            .ok_or_else(|| crate::corrupt("source path is not Unicode"))?;
        let mut budget = Budget::default();
        budget.text(text, true)?;
        if let Some(id) = &item {
            budget.text(&id.0, true)?;
        }
        Ok(Self { path, item })
    }
    pub fn path(&self) -> &Path {
        &self.path
    }
    pub fn item(&self) -> Option<&ItemId> {
        self.item.as_ref()
    }
}
