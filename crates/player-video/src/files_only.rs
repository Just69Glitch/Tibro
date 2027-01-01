use gstreamer as gst;
use std::sync::Once;

/// Starts GStreamer for files. What could reach the network goes, so that a file which only lists
/// web addresses cannot make the player ask for them.
pub fn init() -> Result<(), gst::glib::Error> {
    static ONCE: Once = Once::new();
    gst::init()?;
    ONCE.call_once(|| {
        let registry = gst::Registry::get();
        let factories =
            gst::ElementFactory::factories_with_type(gst::ElementFactoryType::ANY, gst::Rank::NONE);
        for factory in factories {
            if reaches_out(&factory) {
                registry.remove_feature(&factory);
            }
        }
    });
    Ok(())
}

fn reaches_out(factory: &gst::ElementFactory) -> bool {
    let class = factory.metadata("klass").unwrap_or_default();
    let reads = factory.uri_type() == gst::URIType::Src;
    let protocols = factory.uri_protocols();
    ["Network", "Adaptive"]
        .iter()
        .any(|word| class.contains(word))
        || (reads
            && !(protocols.iter()).any(|protocol| matches!(protocol.as_str(), "file" | "appsrc")))
}
