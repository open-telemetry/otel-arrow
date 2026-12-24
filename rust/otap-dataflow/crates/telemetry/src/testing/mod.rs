// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Testing helpers for the internal telemetry system.

use crate::attributes::{AttributeSetHandler, AttributeValue};
use crate::descriptor::AttributesDescriptor;

/// The empty attribute set descriptor.
static EMPTY_ATTRIBUTES_DESCRIPTOR: AttributesDescriptor = AttributesDescriptor {
    name: "empty_metrics",
    fields: &[],
};

/// Empty attribute set for testing.
pub struct EmptyAttributes();

impl AttributeSetHandler for EmptyAttributes {
    fn descriptor(&self) -> &'static AttributesDescriptor {
        &EMPTY_ATTRIBUTES_DESCRIPTOR
    }

    fn attribute_values(&self) -> std::borrow::Cow<'_, [AttributeValue]> {
        std::borrow::Cow::Borrowed(&[])
    }
}

/// Runs `f` and returns its result with the `error` field of every event named
/// `event_name` that it logged on this thread.
#[cfg(test)]
pub(crate) fn capture_errors<T>(
    event_name: &'static str,
    f: impl FnOnce() -> T,
) -> (T, Vec<String>) {
    use std::fmt::Debug;
    use std::sync::{Arc, Mutex};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    #[derive(Clone)]
    struct Errors {
        event_name: &'static str,
        messages: Arc<Mutex<Vec<String>>>,
    }

    impl<S: tracing::Subscriber> Layer<S> for Errors {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            struct ErrorField<'a>(&'a mut Vec<String>);
            impl tracing::field::Visit for ErrorField<'_> {
                fn record_debug(&mut self, field: &tracing::field::Field, value: &dyn Debug) {
                    if field.name() == "error" {
                        self.0.push(format!("{value:?}"));
                    }
                }
            }
            if event.metadata().name() == self.event_name {
                assert_eq!(*event.metadata().level(), tracing::Level::ERROR);
                event.record(&mut ErrorField(
                    &mut self.messages.lock().expect("not poisoned"),
                ));
            }
        }
    }

    let errors = Errors {
        event_name,
        messages: Arc::default(),
    };
    let subscriber = tracing_subscriber::registry().with(errors.clone());
    let result = tracing::subscriber::with_default(subscriber, f);
    let messages = errors.messages.lock().expect("not poisoned").clone();
    (result, messages)
}
