//! Single-use off-owner verification and bounded live publication contracts.
use super::PreparedAudioPair;
use crate::{
    contracts::{DeliveryKey, RequestId, TimelineSnapshot},
    session::{FeasibilitySession, SessionError, SessionId},
};
use player_state::SourceIdentity;
use std::{
    sync::{Arc, atomic::AtomicBool},
    time::Instant,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PreparedAudioBinding {
    pub request: RequestId,
    pub key: DeliveryKey,
    pub generation: u64,
}
/// Single-use owner-minted POD context. No native playback object crosses threads.
pub struct PreparedAudioVerifier {
    pub(crate) binding: PreparedAudioBinding,
    pub(crate) source: SourceIdentity,
    pub(crate) path: std::path::PathBuf,
    pub(crate) discovery: Arc<crate::session::Discovery>,
    pub(crate) origin: u64,
    pub(crate) budget: crate::session::TransitionBudget,
}
pub struct VerifiedPreparedAudioPair {
    pub(crate) context: PreparedAudioVerifier,
    pub(crate) route: Arc<super::PreparedRoute>,
}
impl std::fmt::Debug for PreparedAudioVerifier {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedAudioVerifier")
            .field("binding", &self.binding)
            .finish_non_exhaustive()
    }
}
impl std::fmt::Debug for VerifiedPreparedAudioPair {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VerifiedPreparedAudioPair")
            .field("binding", &self.context.binding)
            .finish_non_exhaustive()
    }
}
impl FeasibilitySession {
    pub fn prepared_audio_verifier(
        &self,
        binding: PreparedAudioBinding,
        source: SourceIdentity,
        cancelled: Arc<AtomicBool>,
        deadline: Instant,
    ) -> Result<PreparedAudioVerifier, SessionError> {
        self.mint_prepared_verifier(binding, source, cancelled, deadline)
    }
    pub fn activate_verified_prepared_audio(
        &mut self,
        proof: VerifiedPreparedAudioPair,
    ) -> Result<(), SessionError> {
        self.activate_verified_pair(proof)
    }
}
impl PreparedAudioVerifier {
    pub fn verify_detailed(
        mut self,
        pair: PreparedAudioPair,
    ) -> Result<VerifiedPreparedAudioPair, PreparedAudioVerificationError> {
        self.budget.check()?;
        if pair.source != self.source {
            return Err(super::invalid("Prepared pair differs from owner source").into());
        }
        let path = self
            .path
            .canonicalize()
            .map_err(|_| super::invalid("Original source unavailable during verification"))?;
        let actual = SourceIdentity::capture(&path)
            .map_err(|_| super::invalid("Original source identity unavailable"))?;
        if actual != self.source
            || crate::session::source_stamp(&path)? != self.discovery.source_stamp
        {
            return Err(super::invalid("Original source changed before verification").into());
        }
        self.budget.check()?;
        let route = super::PreparedRoute::verify_detailed(
            pair,
            &self.discovery,
            self.origin,
            &self.budget,
        )?;
        self.path = path;
        Ok(VerifiedPreparedAudioPair {
            context: self,
            route,
        })
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreparedAudioPhase {
    Pending,
    Verifying,
    VerifiedAwaitClaim,
    Activating,
    Final,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreparedAudioSubmitError {
    Busy,
    Closed,
    WrongSession,
    DuplicateRequest,
    Stale,
    NotReady,
    WrongSource,
}
pub struct PreparedAudioAdmissionError {
    pub kind: PreparedAudioSubmitError,
    pub pair: PreparedAudioPair,
}
impl std::fmt::Debug for PreparedAudioAdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PreparedAudioAdmissionError")
            .field("kind", &self.kind)
            .finish_non_exhaustive()
    }
}
impl std::fmt::Display for PreparedAudioAdmissionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "prepared admission: {:?}", self.kind)
    }
}
impl std::error::Error for PreparedAudioAdmissionError {}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreparedAudioClaimError {
    Busy,
    Closed,
    WrongRequest,
    Stale,
    NotVerified,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedAudioStatus {
    pub binding: PreparedAudioBinding,
    pub source: SourceIdentity,
    pub phase: PreparedAudioPhase,
    pub cancel_requested: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PreparedAudioRouteState {
    pub source: SourceIdentity,
    pub session: SessionId,
    pub key: DeliveryKey,
    pub leased: bool,
    pub active: bool,
}
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PreparedAudioSnapshot {
    pub slot: Option<PreparedAudioStatus>,
    pub route: Option<PreparedAudioRouteState>,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreparedAudioFailureClass {
    CorruptPair,
    InvalidInput,
    Unsupported,
    Native,
    ResourceLimit,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreparedAudioOutcome {
    Activated,
    AvailableInactive,
    AlreadyActive,
    Cancelled,
    Stale,
    TimedOut,
    Rejected {
        class: PreparedAudioFailureClass,
        message: String,
        internal_playback_healthy: bool,
    },
}
#[derive(Clone, Debug, PartialEq)]
pub struct PreparedAudioResult {
    pub binding: PreparedAudioBinding,
    pub source: SourceIdentity,
    pub timeline: Option<TimelineSnapshot>,
    pub outcome: PreparedAudioOutcome,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PreparedArtifactCorruption {
    ManifestSyntax,
    MediaIntegrity,
}
#[derive(Debug)]
pub struct PreparedAudioVerificationError {
    pub error: SessionError,
    pub corruption: Option<PreparedArtifactCorruption>,
}
impl From<SessionError> for PreparedAudioVerificationError {
    fn from(error: SessionError) -> Self {
        Self {
            error,
            corruption: None,
        }
    }
}
impl PreparedAudioVerifier {
    pub fn verify(
        self,
        pair: PreparedAudioPair,
    ) -> Result<VerifiedPreparedAudioPair, SessionError> {
        self.verify_detailed(pair).map_err(|failure| failure.error)
    }
}

impl PreparedAudioVerificationError {
    pub(crate) fn corrupt(kind: PreparedArtifactCorruption, message: impl Into<String>) -> Self {
        Self {
            error: super::invalid(message),
            corruption: Some(kind),
        }
    }
}
