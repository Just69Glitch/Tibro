//! Finite command fences, independent of filesystem and native ownership.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Fences {
    pub revision: u64,
    pub list: u64,
    pub cache: u64,
    pub hover: u64,
}
impl Fences {
    pub fn new() -> Self {
        Self {
            revision: 1,
            list: 1,
            cache: 1,
            hover: 1,
        }
    }
    pub fn change(&mut self, list: bool, cache: bool, hover: bool) -> Result<(), ()> {
        let next = Self {
            revision: self.revision.checked_add(1).ok_or(())?,
            list: self.list.checked_add(u64::from(list)).ok_or(())?,
            cache: self.cache.checked_add(u64::from(cache)).ok_or(())?,
            hover: self.hover.checked_add(u64::from(hover)).ok_or(())?,
        };
        *self = next;
        Ok(())
    }
}
