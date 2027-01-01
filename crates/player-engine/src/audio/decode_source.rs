//! Existing complete-collection selection/link checks, once per native source.
use super::*;
pub(super) struct Wiring {
    selected: Arc<Mutex<HashSet<String>>>,
    linked: Arc<Mutex<HashSet<String>>>,
    mismatch: Arc<Mutex<bool>>,
    latest: Arc<Mutex<Option<gst::StreamCollection>>>,
    expected: Vec<(String, String)>,
    public: Vec<(TrackId, String)>,
    wanted: HashSet<String>,
    failure: TrackId,
}
impl Wiring {
    pub(super) fn install(
        source: &gst::Element,
        discovery: &Discovery,
        branches: HashMap<String, gst::Element>,
        failure: TrackId,
    ) -> Self {
        let expected: HashSet<_> = branches.keys().cloned().collect();
        let selected = Arc::new(Mutex::new(HashSet::new()));
        let observed = selected.clone();
        let selection = expected.clone();
        let collection_ids: Vec<_> = discovery
            .collection
            .iter()
            .map(|(id, _)| id.clone())
            .collect();
        let mismatch = Arc::new(Mutex::new(false));
        let callback_mismatch = mismatch.clone();
        let latest = Arc::new(Mutex::new(None));
        let callback_collection = latest.clone();
        source.connect("select-stream", false, move |values| {
            let actual = values[1]
                .get::<gst::StreamCollection>()
                .expect("native stream collection argument");
            if actual.len() != collection_ids.len()
                || !actual
                    .iter()
                    .zip(&collection_ids)
                    .all(|(stream, id)| stream.stream_id().as_deref() == Some(id.as_str()))
            {
                *callback_mismatch.lock().expect("collection lock") = true;
            }
            *callback_collection.lock().expect("latest collection") = Some(actual);
            let stream = values[2]
                .get::<gst::Stream>()
                .expect("native select-stream argument");
            let id = stream
                .stream_id()
                .map(|id| id.to_string())
                .unwrap_or_default();
            let enabled = selection.contains(&id);
            if enabled {
                observed.lock().expect("selection lock").insert(id);
            }
            Some(i32::from(enabled).to_value())
        });
        let linked = Arc::new(Mutex::new(HashSet::new()));
        let linked_callback = linked.clone();
        source.connect_pad_added(move |_, pad| {
            let Some(raw) = pad.stream_id() else {
                return;
            };
            let Some(queue) = branches.get(raw.as_str()) else {
                return;
            };
            if let Some(sink) = queue.static_pad("sink")
                && pad.link(&sink).is_ok()
            {
                linked_callback
                    .lock()
                    .expect("branch lock")
                    .insert(raw.to_string());
            }
        });
        Self {
            selected,
            linked,
            mismatch,
            latest,
            expected: discovery.collection.clone(),
            public: discovery.ids.clone(),
            wanted: expected,
            failure,
        }
    }
    pub(super) fn validate(
        &self,
        graph: &AudioGraph,
        budget: &TransitionBudget,
    ) -> Result<(), SessionError> {
        loop {
            budget.check()?;
            graph.check_error()?;
            if *self.mismatch.lock().map_err(native)? {
                return Err(SessionError::TrackMismatch(self.failure.clone()));
            }
            let current = self.latest.lock().map_err(native)?.clone();
            if current
                .as_ref()
                .is_some_and(|current| collection_matches(&self.expected, current))
            {
                break;
            }
            std::thread::sleep(budget.remaining()?.min(Duration::from_millis(25)));
        }
        for raw in &self.wanted {
            if !self.selected.lock().map_err(native)?.contains(raw)
                || !self.linked.lock().map_err(native)?.contains(raw)
            {
                let id = self
                    .public
                    .iter()
                    .find(|(_, value)| value == raw)
                    .map(|(id, _)| id.clone())
                    .ok_or_else(|| native("Selected ID disappeared"))?;
                return Err(SessionError::TrackMismatch(id));
            }
        }
        Ok(())
    }
}
pub(super) fn guard_container(
    source: &gst::Element,
    discovery: &Discovery,
) -> Result<(), SessionError> {
    let expected: Arc<[String]> = discovery
        .collection
        .iter()
        .map(|(id, _)| id.clone())
        .collect();
    let bin = source
        .downcast_ref::<gst::Bin>()
        .ok_or_else(|| native("Native decoder is not a source bin"))?;
    bin.connect_deep_element_added(move |_, _, element| {
        let _ = container_start::install(element, expected.clone());
    });
    Ok(())
}
