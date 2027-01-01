#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SpeculativePageBudget {
    Unlimited,
    Admissions(u64),
}
pub(crate) struct Budget {
    pub remaining: SpeculativePageBudget,
    pub pause_revision: u64,
}
impl Budget {
    pub fn new(remaining: SpeculativePageBudget) -> Self {
        Self {
            remaining,
            pause_revision: 0,
        }
    }
    pub fn reserve(&mut self) -> Option<u64> {
        match &mut self.remaining {
            SpeculativePageBudget::Unlimited => Some(self.pause_revision),
            SpeculativePageBudget::Admissions(0) => None,
            SpeculativePageBudget::Admissions(n) => {
                *n -= 1;
                Some(self.pause_revision)
            }
        }
    }
    pub fn set(&mut self, value: SpeculativePageBudget) -> Result<(), ()> {
        let next = if value == SpeculativePageBudget::Admissions(0) {
            self.pause_revision.checked_add(1).ok_or(())?
        } else {
            self.pause_revision
        };
        self.remaining = value;
        self.pause_revision = next;
        Ok(())
    }
    pub fn revoked(&self, tag: u64) -> bool {
        tag != self.pause_revision
    }
}
