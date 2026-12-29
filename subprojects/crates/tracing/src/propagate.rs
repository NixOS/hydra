// Based on https://heikoseeberger.de/2023-08-28-dist-tracing-3/

use std::collections::HashMap;

#[cfg(feature = "otel")]
use opentelemetry::{global, propagation::Injector};
#[cfg(feature = "otel")]
use tracing_opentelemetry::OpenTelemetrySpanExt;

pub fn attach_context<S: std::hash::BuildHasher>(
    span: &mut tracing::Span,
    metadata: &HashMap<String, String, S>,
) {
    let _ = span;
    let _ = metadata;
    #[cfg(feature = "otel")]
    {
        let parent_context =
            global::get_text_map_propagator(|propagator| propagator.extract(metadata));
        if let Err(e) = span.set_parent(parent_context) {
            tracing::warn!("could not attach context: {e}");
        }
    }
}

#[cfg(feature = "otel")]
struct MapMetadataInjector<'a>(&'a mut HashMap<String, String>);

#[cfg(feature = "otel")]
impl Injector for MapMetadataInjector<'_> {
    fn set(&mut self, key: &str, value: String) {
        self.0.insert(key.to_owned(), value);
    }
}

#[must_use]
pub fn get_trace_metadata() -> HashMap<String, String> {
    #[cfg(feature = "otel")]
    {
        let mut metadata = HashMap::new();
        global::get_text_map_propagator(|propagator| {
            let context = tracing::Span::current().context();
            propagator.inject_context(&context, &mut MapMetadataInjector(&mut metadata));
        });
        metadata
    }
    #[cfg(not(feature = "otel"))]
    HashMap::new()
}
