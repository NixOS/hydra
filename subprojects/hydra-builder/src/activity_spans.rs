//! Mirrors nix-daemon activities and build phases as tracing spans.
//! Spans end when dropped, so never enter them.

use std::borrow::Cow;

use harmonia_protocol::log::{Activity, ActivityResult, Field, LogMessage, ResultType, Verbosity};
use hashbrown::HashMap;
use tracing::Level;

struct ActivitySpan {
    span: tracing::Span,
    phase: Option<tracing::Span>,
}

pub(crate) struct ActivitySpans {
    root: tracing::Span,
    activities: HashMap<u64, ActivitySpan>,
}

fn nix_verbosity_to_tracing_level(verbosity: Verbosity) -> Level {
    match verbosity {
        Verbosity::Error => Level::ERROR,
        Verbosity::Warn | Verbosity::Notice => Level::WARN,
        Verbosity::Info | Verbosity::Talkative => Level::INFO,
        Verbosity::Chatty | Verbosity::Debug => Level::DEBUG,
        Verbosity::Vomit => Level::TRACE,
    }
}

macro_rules! dyn_span {
    ($lvl:ident, $($arg:tt)+) => {
        match $lvl {
            ::tracing::Level::ERROR => ::tracing::error_span!($($arg)+),
            ::tracing::Level::WARN => ::tracing::warn_span!($($arg)+),
            ::tracing::Level::INFO => ::tracing::info_span!($($arg)+),
            ::tracing::Level::DEBUG => ::tracing::debug_span!($($arg)+),
            ::tracing::Level::TRACE => ::tracing::trace_span!($($arg)+),
        }
    };
}

impl ActivitySpans {
    pub(crate) fn new(root: tracing::Span) -> Self {
        Self {
            root,
            activities: HashMap::new(),
        }
    }

    pub(crate) fn handle(&mut self, msg: &LogMessage) {
        ::tracing::trace!(name: "LogMessage", message = ?msg);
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
        let level = nix_verbosity_to_tracing_level(a.level);
        let name = if a.text.is_empty() {
            format!("{:?}", a.activity_type).into()
        } else {
            lossy(&a.text)
        };
        let parent = self
            .activities
            .get(&a.parent)
            .map_or(&self.root, |p| &p.span);
        let span = dyn_span!(
            level,
            target: "nix-daemon",
            parent: parent,
            "activity",
            otel.name = &*name,
            "nix.activity.type" = ?a.activity_type,
            // tracing has no array fields.
            "nix.fields" = serde_json::to_string(&a.fields).unwrap_or_default(),
        );
        // Using a disabled span as a parent will result in disconnected spans.
        let span = if span.is_disabled() {
            parent.clone()
        } else {
            span
        };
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
