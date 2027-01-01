use super::*;
/// Parsebin exposes a dynamic pad before its sticky STREAM_START exists.
/// Link immediately and choose the real destination on that first event.
pub(super) fn attach(
    source: &gst::Element,
    pipeline: &gst::Pipeline,
    fault: Arc<AtomicBool>,
    route: impl Fn(&gst::Pipeline, &gst::Pad, &str) -> bool + Send + Sync + 'static,
) {
    let graph = pipeline.downgrade();
    let route = Arc::new(route);
    let pads = AtomicUsize::new(0);
    source.connect_pad_added(move |_, pad| {
        if pads.fetch_add(1, Ordering::AcqRel) >= 128 {
            fault.store(true, Ordering::Release);
            return;
        }
        let attached = (|| -> Option<()> {
            let pipeline = graph.upgrade()?;
            let router = gst::ElementFactory::make("identity")
                .property("silent", true)
                .build()
                .ok()?;
            pipeline.add(&router).ok()?;
            let input = router.static_pad("sink")?;
            let output = router.static_pad("src")?.downgrade();
            let graph = graph.clone();
            let route = route.clone();
            let failed = fault.clone();
            input.add_probe(gst::PadProbeType::EVENT_DOWNSTREAM, move |_, info| {
                let Some(event) = info.event() else {
                    return gst::PadProbeReturn::Ok;
                };
                let gst::EventView::StreamStart(start) = event.view() else {
                    return gst::PadProbeReturn::Ok;
                };
                let id = start.stream_id();
                if !bounded(id)
                    || !graph
                        .upgrade()
                        .zip(output.upgrade())
                        .is_some_and(|(p, out)| route(&p, &out, id))
                {
                    failed.store(true, Ordering::Release);
                }
                gst::PadProbeReturn::Remove
            })?;
            router.sync_state_with_parent().ok()?;
            pad.link(&input).ok()?;
            Some(())
        })();
        if attached.is_none() {
            fault.store(true, Ordering::Release);
        }
    });
}
pub(super) fn discard(pipeline: &gst::Pipeline, out: &gst::Pad) -> bool {
    let Ok(sink) = gst::ElementFactory::make("fakesink")
        .property("sync", false)
        .property("async", false)
        .property("enable-last-sample", false)
        .build()
    else {
        return false;
    };
    pipeline.add(&sink).is_ok()
        && sink
            .static_pad("sink")
            .is_some_and(|i| out.link(&i).is_ok())
        && sink.sync_state_with_parent().is_ok()
}
