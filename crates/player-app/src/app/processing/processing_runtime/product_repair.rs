//! Explicit retry of a pair whose current native verifier diagnosed actual corruption.
use super::*;

pub(super) struct PairReceipts {
    media: MediaStamp,
    manifest: MediaStamp,
}
impl PairReceipts {
    pub(super) fn observed(media: &Product, manifest: &Product) -> Self {
        Self {
            media: MediaStamp::observed(media),
            manifest: MediaStamp::observed(manifest),
        }
    }
}
impl MediaStamp {
    fn observed(p: &Product) -> Self {
        Self {
            id: p.lease.id(),
            receipt: p.receipt.clone(),
        }
    }
    fn matches(&self, p: &Product) -> bool {
        self.id == p.lease.id() && self.receipt.same_cache_epoch(&p.receipt)
    }
}
pub(super) struct Diagnosis {
    pub(super) session: SessionId,
    pub(super) source: SourceIdentity,
    pub(super) generation: u64,
    pub(super) authorized: bool,
    pub(super) pair: PairReceipts,
}
pub(super) enum Repair {
    Start(PairReceipts),
    CheckMedia {
        pair: PairReceipts,
        ticket: AssetTicket,
    },
    CheckManifest {
        pair: PairReceipts,
        ticket: AssetTicket,
    },
    RetireManifest {
        media: MediaStamp,
        ticket: AssetTicket,
    },
    RetireMedia(AssetTicket),
}
fn retired(ticket: &mut AssetTicket) -> Result<bool, String> {
    let Some(r) = ticket.try_take_detailed() else {
        return Ok(false);
    };
    if let Some(e) = r.failure {
        return Err(failure(e));
    }
    match r.completion {
        AssetCompletion::Retired { changed: true } => Ok(true),
        AssetCompletion::Retired { changed: false } => {
            Err("Diagnosed audio product was replaced before retirement".into())
        }
        _ => Err("Exact audio retirement could not be completed".into()),
    }
}
impl Run {
    pub(super) fn repair(
        &mut self,
        state: &mut State,
        stage: Repair,
    ) -> Result<Option<Stage>, String> {
        let next = match stage {
            Repair::Start(pair) => {
                if self.applied(state) {
                    self.subject.finish(state, PreparationFeedback::Applied);
                    return Ok(None);
                }
                Repair::CheckMedia {
                    pair,
                    ticket: self.lookup(false)?,
                }
            }
            Repair::CheckMedia { pair, mut ticket } => {
                let Some(now) = products::required(&mut ticket)? else {
                    return Ok(Some(Stage::Repair(Repair::CheckMedia { pair, ticket })));
                };
                if !pair.media.matches(&now) {
                    return Err("Previously diagnosed audio media changed before retry".into());
                }
                Repair::CheckManifest {
                    pair,
                    ticket: self.lookup(true)?,
                }
            }
            Repair::CheckManifest { pair, mut ticket } => {
                let Some(now) = products::required(&mut ticket)? else {
                    return Ok(Some(Stage::Repair(Repair::CheckManifest { pair, ticket })));
                };
                if !pair.manifest.matches(&now)
                    || !pair.media.receipt.same_cache_epoch(&now.receipt)
                {
                    return Err("Previously diagnosed audio manifest changed before retry".into());
                }
                let ticket = self
                    .client()?
                    .retire(pair.manifest.receipt)
                    .map_err(|e| e.to_string())?;
                Repair::RetireManifest {
                    media: pair.media,
                    ticket,
                }
            }
            Repair::RetireManifest { media, mut ticket } => {
                if !retired(&mut ticket)? {
                    return Ok(Some(Stage::Repair(Repair::RetireManifest {
                        media,
                        ticket,
                    })));
                }
                Repair::RetireMedia(
                    self.client()?
                        .retire(media.receipt)
                        .map_err(|e| e.to_string())?,
                )
            }
            Repair::RetireMedia(mut ticket) => {
                if !retired(&mut ticket)? {
                    return Ok(Some(Stage::Repair(Repair::RetireMedia(ticket))));
                }
                return Ok(Some(Stage::Start));
            }
        };
        Ok(Some(Stage::Repair(next)))
    }
}
