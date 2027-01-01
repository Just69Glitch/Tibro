//! Standalone diagnostic ownership only; root uses video_sink in its shared media graph.
#![forbid(unsafe_code)]
use gst::prelude::*;
use gstreamer as gst;
use std::path::Path;

/// Native transport owned only by the standalone diagnostic coordinator.
pub struct DiagnosticTransport {
    pipeline: gst::Pipeline,
    paused: bool,
    ended: bool,
}
impl DiagnosticTransport {
    pub fn new(pipeline: gst::Pipeline) -> Self {
        Self {
            pipeline,
            paused: true,
            ended: false,
        }
    }
    pub fn pipeline(&self) -> &gst::Pipeline {
        &self.pipeline
    }
    pub fn paused(&self) -> bool {
        self.paused
    }
    pub fn play(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.ended {
            self.seek(gst::ClockTime::ZERO)?;
        }
        self.pipeline.set_state(gst::State::Playing)?;
        self.paused = false;
        Ok(())
    }
    pub fn pause(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.pipeline.set_state(gst::State::Paused)?;
        self.paused = true;
        Ok(())
    }
    pub fn seek(&mut self, target: gst::ClockTime) -> Result<(), Box<dyn std::error::Error>> {
        self.pipeline
            .seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, target)?;
        self.pipeline.set_state(if self.paused {
            gst::State::Paused
        } else {
            gst::State::Playing
        })?;
        self.ended = false;
        Ok(())
    }
    pub fn handle_eos(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.pause()?;
        self.ended = true;
        Ok(())
    }
    pub fn toggle_play(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        if self.paused {
            self.play()
        } else {
            self.pause()
        }
    }
    pub fn restart(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.seek(gst::ClockTime::ZERO)?;
        self.play()
    }
    pub fn close(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        self.pipeline.set_state(gst::State::Null)?;
        self.paused = true;
        Ok(())
    }
}
impl Drop for DiagnosticTransport {
    fn drop(&mut self) {
        let _ = self.pipeline.set_state(gst::State::Null);
    }
}

pub fn video_pipeline(
    path: &Path,
    sink: &gstreamer_app::AppSink,
) -> Result<gst::Pipeline, Box<dyn std::error::Error>> {
    let pipeline = gst::Pipeline::new();
    let source = gst::ElementFactory::make("uridecodebin3")
        .name("diagnostic-source")
        .build()?;
    source.set_property(
        "uri",
        gst::glib::filename_to_uri(path.canonicalize()?, None)?.as_str(),
    );
    source.set_property("buffer-size", 2 * 1024 * 1024i32);
    source.set_property("buffer-duration", 5_000_000_000i64);
    source.set_property("caps", gst::Caps::builder("video/x-raw").build());
    // Select from the actual container collection, before decoder branch creation.
    // playbin3 render flags alone did instantiate an unselected AAC decoder.
    source.connect("select-stream", false, |values| {
        let collection = values[1]
            .get::<gst::StreamCollection>()
            .expect("native stream collection");
        let stream = values[2].get::<gst::Stream>().expect("native stream");
        let first_video = collection
            .iter()
            .find(|s| s.stream_type().contains(gst::StreamType::VIDEO))
            .and_then(|s| s.stream_id().map(|id| id.to_string()));
        let selected = stream.stream_type().contains(gst::StreamType::VIDEO)
            && stream
                .stream_id()
                .is_some_and(|id| first_video.as_deref() == Some(id.as_str()));
        Some(i32::from(selected).to_value())
    });
    pipeline.connect_deep_element_added(|_, _, element| {
        if element.factory().is_some_and(|factory| {
            matches!(factory.name().as_str(), "queue" | "queue2" | "multiqueue")
        }) {
            element.set_property("max-size-buffers", 8u32);
            element.set_property("max-size-bytes", 10 * 1024 * 1024u32);
            element.set_property("max-size-time", 1_000_000_000u64);
            if element
                .factory()
                .is_some_and(|factory| factory.name() == "multiqueue")
            {
                element.set_property("extra-size-buffers", 0u32);
                element.set_property("extra-size-bytes", 0u32);
                element.set_property("extra-size-time", 0u64);
            }
        }
    });
    let queue = gst::ElementFactory::make("queue").build()?;
    let convert = gst::ElementFactory::make("videoconvert").build()?;
    pipeline.add_many([&source, &queue, &convert, sink.upcast_ref()])?;
    queue.set_property("max-size-buffers", 2u32);
    queue.set_property("max-size-bytes", 64 * 1024 * 1024u32);
    queue.set_property("max-size-time", 250_000_000u64);
    // Backpressure must preserve frames until the sink clock schedules them.
    // LatestFrame still replaces stale UI frames after that scheduling point.
    queue.set_property_from_str("leaky", "no");
    gst::Element::link_many([&queue, &convert, sink.upcast_ref()])?;
    let input = queue
        .static_pad("sink")
        .ok_or("video queue has no sink pad")?;
    source.connect_pad_added(move |_, pad| {
        if !input.is_linked()
            && pad
                .stream()
                .is_some_and(|stream| stream.stream_type().contains(gst::StreamType::VIDEO))
        {
            let _ = pad.link(&input);
        }
    });
    pipeline.use_clock(Some(&gst::SystemClock::obtain()));
    Ok(pipeline)
}
