//! Settings kept in files of their own: one way to load, save, retry and report all of them.
use super::*;

/// The committed settings of one kind, and how playback saving is doing.
#[derive(Clone, Debug)]
pub struct FamilyStatus<T> {
    pub playback: PersistenceStatus,
    pub settings: Option<T>,
    pub revision: u64,
    pub rejection: Option<(u64, String)>,
    pub error: Option<String>,
}
impl<T> Default for FamilyStatus<T> {
    fn default() -> Self {
        Self {
            playback: PersistenceStatus::default(),
            settings: None,
            revision: 0,
            rejection: None,
            error: None,
        }
    }
}

pub(super) struct Family<T> {
    pub(super) settings: Option<T>,
    pub(super) revision: u64,
    pub(super) rejection: Option<(u64, String)>,
    pub(super) error: Option<String>,
    pub(super) retry_ticket: Option<u64>,
}
impl<T> Default for Family<T> {
    fn default() -> Self {
        Self {
            settings: None,
            revision: 0,
            rejection: None,
            error: None,
            retry_ticket: None,
        }
    }
}

pub(super) struct Desired<T> {
    pub(super) ticket: u64,
    pub(super) value: T,
}

/// The write that waits for a retry when the player closes, and what went wrong so far.
pub(super) struct Waiting<T> {
    pub(super) desired: Option<Desired<T>>,
    pub(super) errors: ManifestErrors,
}
impl<T> Default for Waiting<T> {
    fn default() -> Self {
        Self {
            desired: None,
            errors: ManifestErrors::default(),
        }
    }
}

pub(super) trait Kept: Clone {
    const NAME: &'static str;
    fn load(store: &Store, status: &mut WorkerStatus) -> Result<Self, Error>;
    fn save(&self, store: &mut Store) -> Result<(), Error>;
    fn family(status: &mut WorkerStatus) -> &mut Family<Self>;
    fn waiting(pending: &mut PendingBundle) -> &mut Waiting<Self>;
}
macro_rules! kept {
    ($kind:ty, $name:literal, $family:ident, $load:ident, $save:ident, |$loaded:ident, $status:ident| $settings:expr) => {
        impl Kept for $kind {
            const NAME: &'static str = $name;
            fn load(store: &Store, $status: &mut WorkerStatus) -> Result<Self, Error> {
                store.$load().map(|$loaded| $settings)
            }
            fn save(&self, store: &mut Store) -> Result<(), Error> {
                store.$save(self)
            }
            fn family(status: &mut WorkerStatus) -> &mut Family<Self> {
                &mut status.$family
            }
            fn waiting(pending: &mut PendingBundle) -> &mut Waiting<Self> {
                &mut pending.$family
            }
        }
    };
}
kept!(
    CacheCapacitySettings,
    "Cache capacity",
    cache_capacity_settings,
    load_cache_capacity_settings,
    save_cache_capacity_settings,
    |loaded, _status| loaded.settings
);
kept!(
    CacheAutoCleanupSettings,
    "Automatic cleanup",
    cache_auto_cleanup_settings,
    load_cache_auto_cleanup_settings,
    save_cache_auto_cleanup_settings,
    |loaded, _status| loaded.settings
);
kept!(
    CacheExpirySettings,
    "Cache expiry",
    cache_expiry_settings,
    load_cache_expiry_settings,
    save_cache_expiry_settings,
    |loaded, _status| loaded.settings
);
kept!(
    Arc<CacheLocationSettings>,
    "Cache location",
    cache_location_settings,
    load_cache_location_settings,
    save_cache_location_settings,
    |loaded, _status| Arc::new(loaded.settings)
);
kept!(
    ThumbnailPreferences,
    "Thumbnail preferences",
    thumbnail_preferences,
    load_thumbnail_preferences,
    save_thumbnail_preferences,
    |loaded, status| {
        status.thumbnails_unchosen = !loaded.chosen;
        loaded.preferences
    }
);
kept!(
    Arc<ProcessingSettings>,
    "Audio processing settings",
    processing_settings,
    load_processing_settings,
    save_processing_settings,
    |loaded, _status| Arc::new(loaded.settings)
);
kept!(
    SubtitleProcessingPreferences,
    "Subtitle processing settings",
    subtitle_processing,
    load_subtitle_processing_preferences,
    save_subtitle_processing_preferences,
    |loaded, _status| loaded.preferences
);

pub(super) fn load<T: Kept>(
    store: Option<&Store>,
    storage_error: Option<&str>,
    status: &mut WorkerStatus,
    pending: &mut PendingBundle,
) {
    let loaded = match store {
        Some(store) => T::load(store, status).map_err(bounded),
        None => Err(storage_error.unwrap_or("State storage unavailable").into()),
    };
    let family = T::family(status);
    match loaded {
        Ok(settings) => family.settings = Some(settings),
        Err(error) => {
            family.error = Some(error.clone());
            T::waiting(pending).errors.load = Some(error);
        }
    }
}

/// Save and publish in one step, so nobody sees the one without the other.
pub(super) fn save<T: Kept>(
    shared: &Shared,
    store: Option<&mut Store>,
    waiting: &mut Waiting<T>,
    desired: Desired<T>,
    closing: bool,
) -> Result<(), Error> {
    let result = match store {
        Some(store) => desired.value.save(store),
        None => Err(Error::Corrupt(format!("{} is not readable", T::NAME))),
    };
    let mut status = shared.status.lock().unwrap();
    settle(T::family(&mut status), waiting, desired, &result, closing);
    result
}

pub(super) fn retry_at_close<T: Kept>(
    shared: &Shared,
    store: Option<&mut Store>,
    pending: &mut PendingBundle,
) {
    let waiting = T::waiting(pending);
    if let Some(desired) = waiting.desired.take() {
        // The outcome is in the published status.
        let _ = save(shared, store, waiting, desired, true);
    }
}

fn settle<T: Kept>(
    family: &mut Family<T>,
    waiting: &mut Waiting<T>,
    desired: Desired<T>,
    result: &Result<(), Error>,
    closing: bool,
) {
    let (name, ticket) = (T::NAME, desired.ticket);
    let errors = &mut waiting.errors;
    match result {
        Ok(()) => {
            family.settings = Some(desired.value);
            family.revision = ticket;
            waiting.desired = None;
            errors.io = None;
        }
        Err(error @ Error::Io(_)) if !closing => {
            waiting.desired = Some(desired);
            errors.io = Some(bounded(format!("{name} Save {ticket}: {error}")));
        }
        Err(error) => {
            if family
                .rejection
                .as_ref()
                .is_none_or(|(prior, _)| *prior <= ticket)
            {
                family.rejection = Some((ticket, bounded(error)));
            }
            if closing {
                errors.io = None;
                errors.close = Some(bounded(format!(
                    "Close retry for {name} Save {ticket}: {error}"
                )));
            } else {
                // A refused later value leaves an earlier one that waits for its retry alone.
                errors.rejected.get_or_insert_with(|| {
                    bounded(format!("{name} Save {ticket} rejected: {error}"))
                });
            }
        }
    }
    // The outcome at closing comes first: the notice is cut at a fixed length.
    family.error = if errors.close.is_some() {
        combined_errors(&errors.close, &errors.rejected)
    } else {
        errors.combined()
    };
    family.retry_ticket = waiting.desired.as_ref().map(|desired| desired.ticket);
}

impl PersistenceWorker {
    /// Whether the queue takes one more request.
    pub(super) fn admit(&self) -> Result<(), PersistenceSubmitError> {
        let inbox = self.shared.inbox.lock().unwrap();
        if inbox.closing.is_some() {
            Err(PersistenceSubmitError::Closed)
        } else if inbox.queue.len() >= 8 {
            Err(PersistenceSubmitError::Busy)
        } else {
            Ok(())
        }
    }
    /// Settings that could not be read are never overwritten.
    fn admit_family<T: Kept>(&self) -> Result<(), PersistenceSubmitError> {
        self.admit()?;
        match T::family(&mut self.shared.status.lock().unwrap()).settings {
            Some(_) => Ok(()),
            None => Err(PersistenceSubmitError::Invalid),
        }
    }
    /// The status, and the ticket of a write that waits for its retry.
    fn family<T: Kept>(&self) -> (FamilyStatus<T>, Option<u64>) {
        let mut status = self.shared.status.lock().unwrap();
        let playback = status.playback_mut().clone();
        let family = T::family(&mut status);
        (
            FamilyStatus {
                playback,
                settings: family.settings.clone(),
                revision: family.revision,
                rejection: family.rejection.clone(),
                error: family.error.clone(),
            },
            family.retry_ticket,
        )
    }

    pub(crate) fn status_with_cache_location_settings_activity(
        &self,
    ) -> (CacheLocationSettingsPersistenceStatus, Option<u64>) {
        self.family()
    }

    pub fn status_with_cache_expiry_settings(&self) -> CacheExpirySettingsPersistenceStatus {
        self.family().0
    }
    pub(crate) fn status_with_cache_expiry_settings_activity(
        &self,
    ) -> (CacheExpirySettingsPersistenceStatus, Option<u64>) {
        self.family()
    }
    pub fn set_cache_expiry_settings(
        &self,
        ticket: u64,
        value: CacheExpirySettings,
    ) -> Result<(), PersistenceSubmitError> {
        self.admit_family::<CacheExpirySettings>()?;
        self.send(Request::CacheExpirySettings { ticket, value })
    }
    pub fn reset_cache_expiry_settings(&self, ticket: u64) -> Result<(), PersistenceSubmitError> {
        self.set_cache_expiry_settings(ticket, CacheExpirySettings::default())
    }

    pub fn status_with_cache_auto_cleanup_settings(
        &self,
    ) -> CacheAutoCleanupSettingsPersistenceStatus {
        self.family().0
    }
    pub(crate) fn status_with_cache_auto_cleanup_settings_activity(
        &self,
    ) -> (CacheAutoCleanupSettingsPersistenceStatus, Option<u64>) {
        self.family()
    }
    pub fn set_cache_auto_cleanup_settings(
        &self,
        ticket: u64,
        value: CacheAutoCleanupSettings,
    ) -> Result<(), PersistenceSubmitError> {
        value
            .validate()
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.admit_family::<CacheAutoCleanupSettings>()?;
        self.send(Request::CacheAutoCleanupSettings { ticket, value })
    }
    pub fn reset_cache_auto_cleanup_settings(
        &self,
        ticket: u64,
    ) -> Result<(), PersistenceSubmitError> {
        self.set_cache_auto_cleanup_settings(ticket, CacheAutoCleanupSettings::default())
    }

    pub fn set_cache_capacity_settings(
        &self,
        ticket: u64,
        value: CacheCapacitySettings,
    ) -> Result<(), PersistenceSubmitError> {
        value
            .validate()
            .map_err(|_| PersistenceSubmitError::Invalid)?;
        self.admit_family::<CacheCapacitySettings>()?;
        self.send(Request::CacheCapacitySettings { ticket, value })
    }
    pub fn reset_cache_capacity_settings(&self, ticket: u64) -> Result<(), PersistenceSubmitError> {
        self.set_cache_capacity_settings(ticket, CacheCapacitySettings::default())
    }

    /// The user has not chosen yet.
    pub fn thumbnail_preferences_unchosen(&self) -> bool {
        let status = self.shared.status.lock().unwrap();
        status.thumbnails_unchosen && status.thumbnail_preferences.revision == 0
    }
    pub fn status_with_thumbnail_preferences(&self) -> ThumbnailPreferencesPersistenceStatus {
        self.family().0
    }

    pub fn set_thumbnail_preferences(
        &self,
        ticket: u64,
        value: ThumbnailPreferences,
    ) -> Result<(), PersistenceSubmitError> {
        self.admit_family::<ThumbnailPreferences>()?;
        self.send(Request::ThumbnailPreferences { ticket, value })
    }

    pub fn status_with_processing_settings(&self) -> ProcessingSettingsStatus {
        self.family().0
    }
    pub fn set_processing_settings(
        &self,
        ticket: u64,
        value: Arc<ProcessingSettings>,
    ) -> Result<(), PersistenceSubmitError> {
        self.admit_family::<Arc<ProcessingSettings>>()?;
        self.send(Request::ProcessingSettings(Desired { ticket, value }))
    }

    pub fn status_with_subtitle_processing(&self) -> SubtitleProcessingPersistenceStatus {
        self.family().0
    }
    pub fn set_subtitle_processing_preferences(
        &self,
        ticket: u64,
        value: SubtitleProcessingPreferences,
    ) -> Result<(), PersistenceSubmitError> {
        self.admit_family::<SubtitleProcessingPreferences>()?;
        self.send(Request::SubtitleProcessing(Desired { ticket, value }))
    }
}
