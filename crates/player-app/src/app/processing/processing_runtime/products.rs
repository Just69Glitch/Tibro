use super::*;

enum Read {
    Waiting,
    Missing,
    Found(Product),
}
fn read(ticket: &mut AssetTicket) -> Result<Read, String> {
    let Some(report) = ticket.try_take_detailed() else {
        return Ok(Read::Waiting);
    };
    if let Some(e) = report.failure {
        return Err(failure(e));
    }
    match report.completion {
        AssetCompletion::Read {
            lease,
            receipt,
            reused,
        } => Ok(Read::Found(Product {
            lease,
            receipt,
            reused,
        })),
        AssetCompletion::Missing => Ok(Read::Missing),
        _ => Err("Media asset service could not deliver this request".into()),
    }
}
pub(super) fn required(ticket: &mut AssetTicket) -> Result<Option<Product>, String> {
    match read(ticket)? {
        Read::Waiting => Ok(None),
        Read::Found(p) => Ok(Some(p)),
        Read::Missing => Err("Prepared product disappeared before acquisition".into()),
    }
}
impl Run {
    pub(super) fn lookup(&self, manifest: bool) -> Result<AssetTicket, String> {
        let source = self.subject.source();
        let key = if manifest {
            producer::manifest_key(source)
        } else {
            producer::media_key(source)
        }
        .map_err(failure)?;
        self.client()?.lookup(key).map_err(|e| e.to_string())
    }
    fn source_spec(&mut self, state: &State) -> Result<Arc<PreparationSpec>, String> {
        if let Some(spec) = self.idle_spec.take() {
            return Ok(spec);
        }
        let s = self
            .subject
            .session()
            .ok_or("Inspected idle audio inventory unavailable")?;
        let info = state
            .snapshot
            .as_ref()
            .filter(|v| v.session == s && v.source_identity.as_ref() == Some(self.subject.source()))
            .and_then(|v| v.media_info.as_ref())
            .ok_or("Current discovered audio inventory unavailable")?;
        let spec = Arc::new(PreparationSpec {
            source: self.subject.source().clone(),
            tracks: info
                .tracks
                .iter()
                .filter(|t| t.kind == TrackKind::Audio)
                .cloned()
                .collect(),
        });

        Ok(spec)
    }
    fn report_progress(&mut self, state: &mut State, done: u64, total: Option<u64>) {
        if self.progress != Some((done, total)) {
            self.subject.finish(
                state,
                PreparationFeedback::Progress {
                    completed: done,
                    total,
                },
            );
            self.progress = Some((done, total));
        }
    }
    fn job_progress(&mut self, state: &mut State, ticket: &AssetTicket, completed_stages: u64) {
        match ticket.progress().map(|p| p.progress) {
            Some(Progress::Units { done, total }) => self.report_progress(state, done, Some(total)),
            _ => self.report_progress(state, completed_stages, Some(2)),
        }
    }
    fn correlation(&self) -> Correlation {
        Correlation {
            consumer: self.subject.session().map_or(0, |s| s.0),
            request_generation: self.subject.generation(),
        }
    }
    fn pair(
        &mut self,
        state: &mut State,
        media: Product,
        manifest: Product,
    ) -> Result<Option<Stage>, String> {
        if !media.receipt.same_cache_epoch(&manifest.receipt) {
            return Err("Prepared audio products belong to different cache generations".into());
        }
        if self.subject.session().is_none() {
            self.subject.finish(
                state,
                if manifest.reused {
                    PreparationFeedback::CachedIdle
                } else {
                    PreparationFeedback::Verified
                },
            );
            return Ok(None);
        }
        let key = self
            .initial_key
            .ok_or("Current playback timeline unavailable")?;
        let binding = PreparedAudioBinding {
            request: state.commands.next_id(),
            key,
            generation: self.subject.generation(),
        };
        self.receipts = Some(PairReceipts::observed(&media, &manifest));
        let pair = PreparedAudioPair {
            source: self.subject.source().clone(),
            media: media.lease,
            manifest: manifest.lease,
        };
        Ok(Some(Stage::Admission {
            binding,
            pair,
            until: Instant::now() + Duration::from_secs(10),
        }))
    }
    pub(super) fn products(
        &mut self,
        state: &mut State,
        stage: Stage,
    ) -> Result<Option<Stage>, String> {
        let next = match stage {
            Stage::Start if matches!(self.subject, Subject::Lookup(_)) => {
                Stage::LookupMedia(self.lookup(false)?)
            }
            Stage::Start => {
                let spec = self.source_spec(state)?;
                let d = self.directive()?;
                if !matches!(
                    d.action,
                    PreparationAction::RequestForeground | PreparationAction::RequestIdle
                ) || !spec.tracks.iter().map(|t| &t.id).eq(&d.tracks)
                {
                    return Err("Prepared source inventory or action changed".into());
                }
                let maximum = state
                    .cache_capacity_effective_limits()
                    .ok_or("Audio cache capacity unavailable")?
                    .artifact_bytes
                    .min(player_core::jobs::Limits::default().max_temporary_bytes);
                let (request, factory) = producer::media_job(
                    spec.as_ref().clone(),
                    d.priority,
                    self.correlation(),
                    maximum,
                )
                .map_err(failure)?;
                let ticket = self
                    .client()?
                    .publish(request, factory)
                    .map_err(|e| e.to_string())?;
                self.report_progress(state, 0, Some(2));
                Stage::Media { spec, ticket }
            }
            Stage::LookupMedia(mut ticket) => match read(&mut ticket)? {
                Read::Waiting => Stage::LookupMedia(ticket),
                result => Stage::LookupManifest {
                    media: match result {
                        Read::Found(p) => Some(p),
                        _ => None,
                    },
                    ticket: self.lookup(true)?,
                },
            },
            Stage::LookupManifest { media, mut ticket } => match read(&mut ticket)? {
                Read::Waiting => Stage::LookupManifest { media, ticket },
                result => {
                    if let (Some(media), Read::Found(manifest)) = (media, result) {
                        return self.pair(state, media, manifest);
                    }
                    if let Subject::Lookup(r) = &self.subject {
                        state.finish_processing_lookup(r, AvailabilityOutcome::Missing);
                    }
                    return Ok(None);
                }
            },
            Stage::Media { spec, mut ticket } => {
                if let Some(product) = required(&mut ticket)? {
                    let media = MediaStamp {
                        id: product.lease.id(),
                        receipt: product.receipt,
                    };
                    let (request, factory) = producer::manifest_job(
                        Arc::try_unwrap(spec).unwrap_or_else(|spec| spec.as_ref().clone()),
                        product.lease,
                        self.directive()?.priority,
                        self.correlation(),
                    )
                    .map_err(failure)?;
                    let ticket = self
                        .client()?
                        .publish(request, factory)
                        .map_err(|e| e.to_string())?;
                    self.report_progress(state, 1, Some(2));
                    Stage::Manifest { media, ticket }
                } else {
                    self.job_progress(state, &ticket, 0);
                    Stage::Media { spec, ticket }
                }
            }
            Stage::Manifest { media, mut ticket } => {
                if let Some(manifest) = required(&mut ticket)? {
                    if !media.receipt.same_cache_epoch(&manifest.receipt) {
                        return Err("Cache generation changed during audio preparation".into());
                    }
                    self.report_progress(state, 2, Some(2));
                    Stage::Reacquire {
                        media,
                        manifest,
                        ticket: self.lookup(false)?,
                    }
                } else {
                    self.job_progress(state, &ticket, 1);
                    Stage::Manifest { media, ticket }
                }
            }
            Stage::Reacquire {
                media,
                manifest,
                mut ticket,
            } => {
                let Some(product) = required(&mut ticket)? else {
                    return Ok(Some(Stage::Reacquire {
                        media,
                        manifest,
                        ticket,
                    }));
                };
                if product.lease.id() != media.id
                    || !media.receipt.same_cache_epoch(&product.receipt)
                {
                    return Err("Prepared audio media changed before manifest acquisition".into());
                }
                return self.pair(state, product, manifest);
            }
            _ => unreachable!("native stage dispatched separately"),
        };
        Ok(Some(next))
    }
}
