//! Mirrors nix-daemon activities and build phases as tracing spans.
//! Spans end when dropped, so never enter them.

use std::borrow::Cow;

use harmonia_protocol::log::{Activity, ActivityResult, Field, LogMessage, ResultType};
use hashbrown::HashMap;

struct ActivitySpan {
    span: tracing::Span,
    phase: Option<tracing::Span>,
}

pub(crate) struct ActivitySpans {
    root: tracing::Span,
    activities: HashMap<u64, ActivitySpan>,
}

impl ActivitySpans {
    pub(crate) fn new(root: tracing::Span) -> Self {
        Self {
            root,
            activities: HashMap::new(),
        }
    }

    pub(crate) fn handle(&mut self, msg: &LogMessage) {
        match msg {
            LogMessage::StartActivity(a) => self.start(a),
            LogMessage::StopActivity(a) => {
                self.activities.remove(&a.id);
            }
            LogMessage::Result(r) if r.result_type == ResultType::SetPhase => self.set_phase(r),
            LogMessage::Message(_) | LogMessage::Result(_) => {}
        }
    }

    fn start(&mut self, a: &Activity) {
        let name = if a.text.is_empty() {
            format!("{:?}", a.activity_type).into()
        } else {
            lossy(&a.text)
        };
        let parent = self
            .activities
            .get(&a.parent)
            .map_or(&self.root, |p| &p.span);
        let span = tracing::info_span!(
            target: "nix-daemon",
            parent: parent,
            "activity",
            otel.name = &*name,
            "nix.activity.type" = ?a.activity_type,
            // tracing has no array fields.
            "nix.fields" = serde_json::to_string(&a.fields).unwrap_or_default(),
        );
        self.activities
            .insert(a.id, ActivitySpan { span, phase: None });
    }

    fn set_phase(&mut self, r: &ActivityResult) {
        let Some(activity) = self.activities.get_mut(&r.id) else {
            return;
        };
        let name = match r.fields.first() {
            Some(Field::String(s)) => lossy(s),
            _ => "unknown phase".into(),
        };
        // Ends the previous phase.
        activity.phase = Some(tracing::info_span!(
            target: "nix-daemon",
            parent: &activity.span,
            "build phase",
            otel.name = &*name,
        ));
    }
}

// Replacement characters are preferable to missing spans.
#[allow(clippy::disallowed_methods)]
fn lossy(bytes: &[u8]) -> Cow<'_, str> {
    String::from_utf8_lossy(bytes)
}
