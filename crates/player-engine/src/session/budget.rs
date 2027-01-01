//! The time a change may take, and who may cancel it.
use super::*;

/// One deadline shared by teardown, recovery rediscovery, replacement preroll
/// and target seek, or protected acquisition/discovery/initial construction.
/// Plugin entry points themselves are not forcibly interruptible.
pub(crate) struct TransitionBudget {
    pub(super) deadline: Instant,
    pub(super) cancelled: Option<Arc<AtomicBool>>,
    pub(super) owner: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    pub(crate) diagnostic: Option<crate::opening_diagnostics::OpeningDiagnostic>,
    pub(super) scope: &'static str,
}

impl TransitionBudget {
    pub(crate) fn new(
        cancelled: Option<Arc<AtomicBool>>,
        owner: Option<Arc<dyn Fn() -> bool + Send + Sync>>,
    ) -> Self {
        Self {
            deadline: Instant::now() + Duration::from_secs(10),
            cancelled,
            owner,
            diagnostic: None,
            scope: "unknown",
        }
    }
    pub(crate) fn with_diagnostic(
        mut self,
        diagnostic: crate::opening_diagnostics::OpeningDiagnostic,
        scope: &'static str,
    ) -> Self {
        diagnostic.stage(scope, "begin", Some(self.deadline));
        self.scope = scope;
        self.diagnostic = Some(diagnostic);
        self
    }
    /// Observe the same deadline/cancellation/authority at an optional route.
    pub(crate) fn observed(&self, scope: &'static str) -> Self {
        Self {
            deadline: self.deadline,
            cancelled: self.cancelled.clone(),
            owner: self.owner.clone(),
            diagnostic: self.diagnostic.clone(),
            scope: self.scope,
        }
        .with_diagnostic(
            self.diagnostic
                .clone()
                .unwrap_or_else(crate::opening_diagnostics::OpeningDiagnostic::new),
            scope,
        )
    }
    pub(crate) fn guard<T, E>(&self, result: Result<T, E>) -> Result<T, E> {
        if result.is_err() {
            self.freeze_diagnostic();
        }
        result
    }
    pub(crate) fn freeze_diagnostic(&self) {
        if let Some(diagnostic) = &self.diagnostic {
            diagnostic.freeze();
        }
    }
    pub(crate) fn native_call(
        &self,
        operation: crate::opening_diagnostics::NativeCall,
        invoke: impl FnOnce() -> Result<gst::StateChangeSuccess, gst::StateChangeError>,
    ) -> Result<gst::StateChangeSuccess, gst::StateChangeError> {
        match &self.diagnostic {
            Some(diagnostic) => diagnostic.native_call(operation, invoke),
            None => invoke(),
        }
    }
    pub(crate) fn stage(&self, phase: &'static str) {
        if let Some(d) = &self.diagnostic {
            d.stage(self.scope, phase, Some(self.deadline));
        }
    }
    pub(crate) fn observe_native(
        &self,
        target: gst::State,
        current: gst::State,
        pending: gst::State,
        bus: Option<&crate::native_bus::NativeBusSnapshot>,
    ) {
        if let Some(d) = &self.diagnostic {
            d.native(target, current, pending, bus);
        }
    }
    pub(crate) fn check(&self) -> Result<(), SessionError> {
        if self
            .cancelled
            .as_ref()
            .is_some_and(|c| c.load(Ordering::Acquire))
            || self.owner.as_ref().is_some_and(|owner| !owner())
        {
            return Err(SessionError::Obsolete);
        }
        self.remaining().map(|_| ())
    }
    pub(crate) fn remaining(&self) -> Result<Duration, SessionError> {
        self.deadline
            .checked_duration_since(Instant::now())
            .ok_or(SessionError::Timeout)
    }
}
