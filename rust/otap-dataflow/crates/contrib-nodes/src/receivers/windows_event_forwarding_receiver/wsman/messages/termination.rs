// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! WS-Eventing 2004/08 SubscriptionEnd notices (MS-WSMV section 4.6).
//!
//! The source's SubscriptionManager endpoint is descriptive, never contacted
//! or used as collector identity. Its Identifier can differ from the collector's
//! header Identifier. Reasons and extension data are validated within the
//! envelope's limits but neither retained nor logged. Notices do not cancel
//! pending deliveries, remove sources, or erase committed bookmarks.

use super::{ADDRESSING, EVENTING, Error, Node, reject_text, scalar_text, unique_child};

/// Bounded classification of an extensible WS-Eventing termination status URI.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminationStatus {
    /// The source could not deliver notifications.
    DeliveryFailure,
    /// The source is shutting down.
    SourceShuttingDown,
    /// The source cancelled its subscription.
    SourceCancelling,
    /// Another absolute status URI, allowed by WS-Eventing's open status type.
    Other,
}

impl TerminationStatus {
    /// Stable diagnostic value; never includes untrusted status or reason text.
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::DeliveryFailure => "delivery_failure",
            Self::SourceShuttingDown => "source_shutting_down",
            Self::SourceCancelling => "source_cancelling",
            Self::Other => "other",
        }
    }
}

pub(super) fn validate(payload: Node<'_, '_>) -> Result<TerminationStatus, Error> {
    reject_text(payload)?;
    let manager = unique_child(payload, EVENTING, "SubscriptionManager")?
        .ok_or(Error::InvalidEnvelope("missing SubscriptionManager"))?;
    reject_text(manager)?;
    let address = unique_child(manager, ADDRESSING, "Address")?.ok_or(Error::InvalidEnvelope(
        "missing SubscriptionManager Address",
    ))?;
    let _ = absolute_uri(address, "SubscriptionManager Address")?;
    if let Some(properties) = unique_child(manager, ADDRESSING, "ReferenceProperties")? {
        reject_text(properties)?;
        if let Some(identifier) = unique_child(properties, EVENTING, "Identifier")? {
            let _ = scalar_text(identifier, "SubscriptionManager Identifier")?;
        }
    }
    if let Some(parameters) = unique_child(manager, ADDRESSING, "ReferenceParameters")? {
        reject_text(parameters)?;
    }
    for name in ["PortType", "ServiceName"] {
        if let Some(element) = unique_child(manager, ADDRESSING, name)? {
            let _ = scalar_text(element, name)?;
        }
    }
    for child in manager.children().filter(Node::is_element) {
        match (child.tag_name().namespace(), child.tag_name().name()) {
            (
                Some(ADDRESSING),
                "Address"
                | "ReferenceProperties"
                | "ReferenceParameters"
                | "PortType"
                | "ServiceName",
            ) => {}
            (Some(namespace), _) if namespace != ADDRESSING => {}
            _ => {
                return Err(Error::InvalidEnvelope(
                    "unsupported SubscriptionManager field",
                ));
            }
        }
    }
    let status = unique_child(payload, EVENTING, "Status")?
        .ok_or(Error::InvalidEnvelope("missing SubscriptionEnd Status"))?;
    let status = absolute_uri(status, "SubscriptionEnd Status")?;
    // The schema orders manager, status, localized reasons, then foreign extensions.
    let mut children = payload.children().filter(Node::is_element);
    if !children
        .next()
        .is_some_and(|n| n.has_tag_name((EVENTING, "SubscriptionManager")))
        || !children
            .next()
            .is_some_and(|n| n.has_tag_name((EVENTING, "Status")))
    {
        return Err(Error::InvalidEnvelope(
            "invalid SubscriptionEnd field order",
        ));
    }
    let mut extensions = false;
    for child in children {
        if !extensions && child.has_tag_name((EVENTING, "Reason")) {
            // Unlike scalar identifiers, a localized reason may be empty.
            if child.first_element_child().is_some() {
                return Err(Error::InvalidEnvelope("nested SubscriptionEnd Reason"));
            }
        } else if child
            .tag_name()
            .namespace()
            .is_some_and(|ns| ns != EVENTING)
        {
            extensions = true;
        } else {
            return Err(Error::InvalidEnvelope("unsupported SubscriptionEnd field"));
        }
    }
    Ok(match status.as_str() {
        "http://schemas.xmlsoap.org/ws/2004/08/eventing/DeliveryFailure" => {
            TerminationStatus::DeliveryFailure
        }
        "http://schemas.xmlsoap.org/ws/2004/08/eventing/SourceShuttingDown" => {
            TerminationStatus::SourceShuttingDown
        }
        "http://schemas.xmlsoap.org/ws/2004/08/eventing/SourceCancelling" => {
            TerminationStatus::SourceCancelling
        }
        _ => TerminationStatus::Other,
    })
}

fn absolute_uri(node: Node<'_, '_>, name: &'static str) -> Result<String, Error> {
    let value = scalar_text(node, name)?;
    // anyURI collapses XML whitespace; do not apply this to correlation strings.
    let value = value.trim_matches([' ', '\t', '\r', '\n']);
    if value.chars().any(|c| c.is_whitespace() || c.is_control()) || url::Url::parse(value).is_err()
    {
        return Err(Error::InvalidEnvelope(name));
    }
    Ok(value.to_owned())
}
