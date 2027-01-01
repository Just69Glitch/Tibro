use super::*;
use std::time::Instant;

// Parsed stream objects can acquire their final caps after the collection is
// posted. Keep at most one provisional collection under the source file guard.
const POLL: Duration = Duration::from_millis(25);
// Expiry gives the film up for good, so a busy PC must not reach it (250 ms did).
pub(super) const SETTLE_LIMIT: Duration = Duration::from_secs(5);

#[derive(Default)]
pub(super) enum Readiness {
    #[default]
    Missing,
    Settling {
        native: gst::StreamCollection,
        deadline: Instant,
        next: Instant,
    },
    Accepted,
}

fn changed() -> JobFailure {
    problem(
        FailureClass::SourceChanged,
        "encoded audio collection differs from playback discovery",
    )
}

// A structural change remains terminal. Only a collection-wide signature
// difference on otherwise identical audio rows may wait for its final caps.
fn matches(
    native: &gst::StreamCollection,
    spec: &PreparationSpec,
    _report: bool,
) -> Result<bool, JobFailure> {
    let observed = player_engine::session::preparation_collection(
        Path::new(&spec.source.canonical_path),
        native,
    )
    .map_err(|_| failure("could not authenticate preparation stream collection"))?;
    let mut exact = true;
    let mut audio = observed.iter().filter(|(t, _)| t.kind == TrackKind::Audio);
    for expected in &spec.tracks {
        let Some((actual, raw)) = audio.next() else {
            return Err(failure("missing expected encoded audio track"));
        };
        let same_row = actual.source_index == expected.source_index
            && actual.codec == expected.codec
            && raw_id(expected) == Some(raw.as_str());
        let same_id = actual.id == expected.id;

        if !same_row {
            return Err(changed());
        }
        exact &= same_id;
    }
    if audio.next().is_some() {
        return Err(failure("uncaptured audio track in preparation source"));
    }
    Ok(exact)
}

impl Readiness {
    pub(super) fn accepted(&self) -> bool {
        matches!(self, Self::Accepted)
    }

    pub(super) fn observe(
        &mut self,
        c: gst::StreamCollection,
        spec: &PreparationSpec,
        now: Instant,
    ) -> Result<(), JobFailure> {
        if let Self::Settling {
            native, deadline, ..
        } = self
        {
            // Duplicate notifications retain the original next poll and deadline.
            return if *native == c && now < *deadline {
                Ok(())
            } else {
                Err(changed())
            };
        }
        if matches(&c, spec, true)? {
            *self = Self::Accepted;
        } else if self.accepted() {
            return Err(changed());
        } else {
            *self = Self::Settling {
                native: c,
                deadline: now + SETTLE_LIMIT,
                next: now + POLL,
            };
        }
        Ok(())
    }

    pub(super) fn poll(
        &mut self,
        spec: &PreparationSpec,
        now: Instant,
        eos: bool,
    ) -> Result<(), JobFailure> {
        let Self::Settling {
            native,
            deadline,
            next,
        } = self
        else {
            return Ok(());
        };
        if now >= *deadline {
            return Err(changed());
        }
        if !eos && now < *next {
            return Ok(());
        }
        if matches(native, spec, eos)? {
            *self = Self::Accepted;
        } else if eos {
            return Err(changed());
        } else {
            *next = now + POLL;
        }
        Ok(())
    }
}
