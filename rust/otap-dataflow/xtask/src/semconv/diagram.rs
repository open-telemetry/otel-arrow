// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

//! Deterministic interactive SVG rendering for the semantic-convention entity graph.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use anyhow::{Context, Result, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

use super::{AttributeType, Registry, RegistryAttributeRef};

pub(super) const DEFAULT_OUTPUT: &str = "semconv/entity-signal-graph.svg";

const CANVAS_WIDTH: i32 = 1280;
const GRAPH_HEIGHT: i32 = 760;
const CARD_WIDTH: i32 = 232;
const CARD_HEIGHT: i32 = 64;

#[derive(Clone, Debug, Default)]
struct EntitySignals {
    events: BTreeSet<String>,
    metric_sets: BTreeMap<String, BTreeSet<String>>,
}

impl EntitySignals {
    fn metric_count(&self) -> usize {
        self.metric_sets.values().map(BTreeSet::len).sum()
    }
}

#[derive(Clone, Copy)]
struct NodePosition {
    entity: &'static str,
    class: &'static str,
    x: i32,
    y: i32,
}

// Reading/tab order on the wide map. The narrow outline follows the actual edges.
const NODE_POSITIONS: &[NodePosition] = &[
    NodePosition {
        entity: "otap.engine",
        class: "core",
        x: 524,
        y: 166,
    },
    NodePosition {
        entity: "otap.controller",
        class: "core",
        x: 402,
        y: 269,
    },
    NodePosition {
        entity: "otap.controller.monitor",
        class: "context",
        x: 890,
        y: 269,
    },
    NodePosition {
        entity: "otap.pipeline",
        class: "core",
        x: 402,
        y: 372,
    },
    NodePosition {
        entity: "otap.extension.scope",
        class: "extension",
        x: 36,
        y: 475,
    },
    NodePosition {
        entity: "otap.node",
        class: "node",
        x: 524,
        y: 475,
    },
    NodePosition {
        entity: "otap.flow",
        class: "context",
        x: 1012,
        y: 475,
    },
    NodePosition {
        entity: "otap.extension",
        class: "extension",
        x: 36,
        y: 578,
    },
    NodePosition {
        entity: "otap.node.custom",
        class: "node",
        x: 280,
        y: 578,
    },
    NodePosition {
        entity: "otap.node.topic",
        class: "node",
        x: 524,
        y: 578,
    },
    NodePosition {
        entity: "otap.node.channel",
        class: "node",
        x: 768,
        y: 578,
    },
    NodePosition {
        entity: "otap.node.protocol",
        class: "node",
        x: 1012,
        y: 578,
    },
    NodePosition {
        entity: "otap.extension.channel",
        class: "extension",
        x: 36,
        y: 681,
    },
    NodePosition {
        entity: "otap.node.custom.topic",
        class: "node",
        x: 280,
        y: 681,
    },
    NodePosition {
        entity: "otap.node.custom.protocol",
        class: "node",
        x: 524,
        y: 681,
    },
    NodePosition {
        entity: "otap.node.channel.custom",
        class: "node",
        x: 768,
        y: 681,
    },
];

pub(super) fn render(registry: &Registry, output: &Path) -> Result<()> {
    let svg = render_svg(registry)?;
    if let Some(parent) = output
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        fs::create_dir_all(parent)
            .with_context(|| format!("failed to create diagram directory {}", parent.display()))?;
    }
    fs::write(output, svg)
        .with_context(|| format!("failed to write entity signal graph {}", output.display()))?;
    println!("Generated {}", output.display());
    Ok(())
}

fn render_svg(registry: &Registry) -> Result<String> {
    validate_positions(registry)?;
    let signals = collect_entity_signals(registry)?;
    let metric_set_count = registry
        .metrics
        .values()
        .filter_map(|metric| metric.annotations.otap_dataflow.metric_set.as_ref())
        .collect::<BTreeSet<_>>()
        .len();

    let mut svg = String::new();
    writeln!(
        svg,
        r#"<svg xmlns="http://www.w3.org/2000/svg" id="entity-signal-graph" width="{CANVAS_WIDTH}" height="{GRAPH_HEIGHT}" viewBox="0 0 {CANVAS_WIDTH} {GRAPH_HEIGHT}" role="group" aria-labelledby="diagram-title diagram-description">
<metadata><meta xmlns="http://www.w3.org/1999/xhtml" name="viewport" content="width=device-width, initial-scale=1"/></metadata>
<title id="diagram-title">OTel-Arrow Dataflow Engine - Entity Map &amp; Signal Catalog</title>
<desc id="diagram-description">Registry types, not a running topology. Solid arrows show enclosing scopes; dashed arrows show scope variants. Select a type to explore its events and metrics.</desc>
<style><![CDATA[{}]]></style>
<defs>
  <pattern id="grid" patternUnits="userSpaceOnUse" width="18" height="18"><circle cx="1" cy="1" r="0.8" class="grid-dot"/></pattern>
  <marker id="arrow" viewBox="0 0 10 10" refX="9" refY="5" markerUnits="userSpaceOnUse" markerWidth="8" markerHeight="8" orient="auto"><path d="M1 1 L9 5 L1 9 L3 5 Z" fill="context-stroke"/></marker>
</defs>
<rect class="canvas" width="100%" height="100%"/>
<svg id="overview" width="100%" height="{GRAPH_HEIGHT}" viewBox="0 0 {CANVAS_WIDTH} {GRAPH_HEIGHT}">"#,
        include_str!("diagram.css")
    )?;
    render_header(
        &mut svg,
        registry.entities.len(),
        registry.events.len(),
        metric_set_count,
        registry.metrics.len(),
    )?;
    render_entity_topology(&mut svg, registry, &signals)?;
    svg.push_str("</svg>\n");
    render_inspector(&mut svg, registry, &signals)?;
    writeln!(
        svg,
        r#"<metadata id="signal-schema"><![CDATA[{}]]></metadata>"#,
        inspector_schema(registry)?
            .to_string()
            .replace("]]>", "]]]]><![CDATA[>")
    )?;
    writeln!(
        svg,
        "<script><![CDATA[{}]]></script>\n</svg>",
        include_str!("diagram.js")
    )?;
    Ok(svg)
}

// Signal references and entity roles are kept separate: an enclosing scope or
// variant edge is not an instruction to inherit another entity's attributes.
fn inspector_schema(registry: &Registry) -> Result<serde_json::Value> {
    use serde_json::json;

    fn refs(attributes: &[RegistryAttributeRef]) -> Vec<(&str, Option<&str>)> {
        attributes
            .iter()
            .map(|a| (a.r#ref.as_str(), a.requirement_level.as_deref()))
            .collect()
    }
    let events: BTreeMap<_, _> = registry
        .events
        .values()
        .map(|e| (&e.name, refs(&e.attributes)))
        .collect();
    let metrics: BTreeMap<_, _> = registry
        .metrics
        .values()
        .map(|m| (&m.name, refs(&m.attributes)))
        .collect();
    let entities: BTreeMap<_, _> = registry
        .entities
        .values()
        .map(|e| {
            (
                &e.r#type,
                json!({
                    "identity": refs(&e.identity), "description": refs(&e.description),
                    "dynamic": e.annotations.otap_dataflow.dynamic_identity,
                }),
            )
        })
        .collect();

    let mut attributes = BTreeMap::new();
    let used: BTreeSet<_> = events
        .values()
        .chain(metrics.values())
        .flatten()
        .map(|(key, _)| *key)
        .collect();
    for key in used {
        let attr = registry.attributes.get(key).with_context(|| {
            format!("signal attribute {key} has no local definition for the inspector")
        })?;
        let descriptor = match &attr.r#type {
            AttributeType::Primitive(ty) => json!({"type": ty, "brief": attr.brief}),
            AttributeType::Enum { members } => json!({
                "type": "enum", "brief": attr.brief,
                "values": members.iter().map(|m| &m.value).collect::<Vec<_>>(),
            }),
        };
        attributes.insert(key, descriptor);
    }

    // The inspector presents a common resource context; never turn a future
    // alternative or differing association into an unconditional resource.
    let mut resources = None;
    for (name, associations) in registry
        .events
        .values()
        .map(|e| (&e.name, &e.entity_associations))
        .chain(
            registry
                .metrics
                .values()
                .map(|m| (&m.name, &m.entity_associations)),
        )
    {
        let contract = associations
            .iter()
            .map(|a| {
                let resource = a
                    .as_str()
                    .with_context(|| format!("unsupported resource association on {name}"))?;
                anyhow::ensure!(
                    registry.entities.contains_key(resource),
                    "{name} references unknown resource {resource}"
                );
                Ok(resource)
            })
            .collect::<Result<BTreeSet<_>>>()?;
        anyhow::ensure!(!contract.is_empty(), "{name} has no resource association");
        anyhow::ensure!(
            resources.get_or_insert_with(|| contract.clone()) == &contract,
            "signals do not share a common resource context: {name}"
        );
    }
    Ok(
        json!({"attributes": attributes, "entities": entities, "events": events,
        "metrics": metrics, "resources": resources.unwrap_or_default()}),
    )
}

fn validate_positions(registry: &Registry) -> Result<()> {
    let positioned = NODE_POSITIONS
        .iter()
        .map(|position| position.entity)
        .collect::<BTreeSet<_>>();
    for entity in registry.entities.keys() {
        if !positioned.contains(entity.as_str()) {
            bail!("entity {entity} has no diagram position");
        }
    }
    for entity in positioned {
        if !registry.entities.contains_key(entity) {
            bail!("diagram position references missing entity {entity}");
        }
    }
    Ok(())
}

fn collect_entity_signals(registry: &Registry) -> Result<BTreeMap<String, EntitySignals>> {
    let mut result = registry
        .entities
        .keys()
        .map(|entity| (entity.clone(), EntitySignals::default()))
        .collect::<BTreeMap<_, _>>();

    for event in registry.events.values() {
        for entity in &event.annotations.otap_dataflow.scope_entities {
            result
                .get_mut(entity)
                .ok_or_else(|| {
                    anyhow::anyhow!("event {} references unknown entity {entity}", event.name)
                })?
                .events
                .insert(event.name.clone());
        }
    }

    for metric in registry.metrics.values() {
        let set = metric
            .annotations
            .otap_dataflow
            .metric_set
            .as_ref()
            .ok_or_else(|| {
                anyhow::anyhow!("metric {} has no metric_set annotation", metric.name)
            })?;
        for entity in &metric.annotations.otap_dataflow.scope_entities {
            result
                .get_mut(entity)
                .ok_or_else(|| {
                    anyhow::anyhow!("metric {} references unknown scope {entity}", metric.name)
                })?
                .metric_sets
                .entry(set.clone())
                .or_default()
                .insert(metric.name.clone());
        }
    }
    Ok(result)
}

fn render_header(
    svg: &mut String,
    entities: usize,
    events: usize,
    metric_sets: usize,
    metrics: usize,
) -> Result<()> {
    writeln!(
        svg,
        r#"<g id="map-banner">
<g class="masthead">
  <image x="28" y="2" width="76" height="28" aria-label="OpenTelemetry logo" href="data:image/svg+xml;base64,{logo}"/>
  <text class="kicker product" x="116" y="25">OTel-Arrow<tspan id="product-engine"> Dataflow Engine</tspan><tspan class="wide">  /  Namespace: otap</tspan></text>
  <text class="headline" x="28" y="66">Entity Map &amp; Signal Catalog</text>
</g>
<g id="map-key" transform="translate(790 28)">
  <text class="totals" x="0" y="0">{entities} types  &#183;  {events} events  &#183;  {metric_sets} metric sets  &#183;  {metrics} metrics</text>
  <path class="key-line" d="M0 25h26" marker-end="url(#arrow)"/><text class="key-label" x="36" y="29">Parent scope</text>
  <path class="key-line scope-variant" d="M146 25h26" marker-end="url(#arrow)"/><text class="key-label" x="182" y="29">Scope variant</text>
</g>
<foreignObject class="theme-control" x="100%" y="8" width="90" height="34" transform="translate(-102)">
  <label xmlns="http://www.w3.org/1999/xhtml" title="Switch between Day and Night">
    <input id="map-theme" type="checkbox" role="switch" aria-label="Day theme"/>
    <span id="theme-label">Day</span><span class="toggle-track" aria-hidden="true"><span class="toggle-thumb"></span></span>
  </label>
</foreignObject>
</g>
<g id="map-field" transform="translate(0 84)">
  <rect class="map-fill" width="100%" height="100%"/><rect width="100%" height="100%" fill="url(#grid)"/>
  <line class="rule" x2="100%"/>
  <g transform="translate(16 12)">
    <text class="deck static-hint" y="14">Registry types, not a running topology.<tspan x="0" dy="18">Open the SVG in a browser to explore its signals.</tspan></text>
    <g id="map-shortcuts" role="group" aria-label="Keyboard shortcuts">
      <text class="kicker" y="10">KEYBOARD</text>
      <text class="wide" y="28"><tspan>&#8593; &#8595;</tspan> branches &#183; <tspan>&#8592; &#8594;</tspan> across a row</text>
      <text class="compact" y="28"><tspan>&#8593; &#8595;</tspan> browse &#183; <tspan>&#8592;</tspan> parent &#183; <tspan>&#8594;</tspan> child</text>
      <text y="45"><tspan>Enter</tspan> inspect &#183; <tspan>Esc</tspan> close &#183; <tspan>/</tspan> find</text>
      <text y="62"><tspan>E</tspan> events &#183; <tspan>M</tspan> metric sets</text>
    </g>
    <g id="map-search" transform="translate(0 72)" tabindex="0" role="button" aria-label="Search all entities"><rect width="140" height="26" rx="5"/><text x="8" y="18">Search all entities</text></g>
  </g>
</g>"#,
        logo = BASE64.encode(include_bytes!(
            "../../../crates/admin/ui/opentelemetry-logo.svg"
        )),
    )?;
    Ok(())
}

fn render_entity_topology(
    svg: &mut String,
    registry: &Registry,
    signals: &BTreeMap<String, EntitySignals>,
) -> Result<()> {
    let positions = NODE_POSITIONS
        .iter()
        .map(|position| (position.entity, *position))
        .collect::<BTreeMap<_, _>>();
    let mut edges = Vec::new();
    for entity in registry.entities.values() {
        let scope = &entity.annotations.otap_dataflow;
        let parents = scope
            .parent_entities
            .iter()
            .map(|parent| (parent, "parent-scope"));
        let base = scope
            .scope_variant_of
            .iter()
            .map(|base| (base, "scope-variant"));
        for (parent, relation) in parents.chain(base) {
            let child = positions
                .get(entity.r#type.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing diagram position for {}", entity.r#type))?;
            let parent = positions
                .get(parent.as_str())
                .ok_or_else(|| anyhow::anyhow!("missing diagram position for parent {parent}"))?;
            edges.push((parent, child, relation));
        }
    }
    // The script-free map also fans out from separate ports, with longer
    // branches turning nearer the source. The JS adapts this to resized cards.
    for &(parent, child, relation) in &edges {
        let delta = child.x - parent.x;
        let rank = edges
            .iter()
            .filter(|(p, c, _)| {
                let sibling_delta = c.x - p.x;
                p.entity == parent.entity
                    && sibling_delta.signum() == delta.signum()
                    && sibling_delta.abs() <= delta.abs()
            })
            .count() as i32;
        let x = parent.x
            + CARD_WIDTH / 2
            + delta.signum() * (18 * rank).min(CARD_WIDTH / 3).min(delta.abs());
        let end_x = child.x + CARD_WIDTH / 2;
        let y = parent.y + CARD_HEIGHT;
        let end_y = child.y - 2;
        let path = if end_x == x {
            format!("M{x} {y} V{end_y}")
        } else {
            let dx = end_x - x;
            let gap = end_y - y;
            let lane = y + gap * 2 / 3 - gap * dx.abs().min(2 * CARD_WIDTH) / (6 * CARD_WIDTH);
            let r = 9
                .min(dx.abs() / 2)
                .min(lane - y)
                .min(end_y - lane - 2)
                .max(0);
            let bend = dx.signum() * r;
            format!(
                "M{x} {y} V{} Q{x} {lane} {} {lane} H{} Q{end_x} {lane} {end_x} {} V{end_y}",
                lane - r,
                x + bend,
                end_x - bend,
                lane + r
            )
        };
        writeln!(
            svg,
            r#"<path class="entity-edge {relation}" data-from="{}" data-to="{}" marker-end="url(#arrow)" d="{path}"/>"#,
            xml_escape(parent.entity),
            xml_escape(child.entity)
        )?;
    }
    for position in NODE_POSITIONS {
        let entity_signals = signals
            .get(position.entity)
            .ok_or_else(|| anyhow::anyhow!("missing signals for entity {}", position.entity))?;
        if !registry.entities.contains_key(position.entity) {
            bail!("registry is missing entity {}", position.entity);
        }
        render_entity_node(svg, position, entity_signals)?;
    }
    Ok(())
}

fn render_entity_node(
    svg: &mut String,
    position: &NodePosition,
    signals: &EntitySignals,
) -> Result<()> {
    let id = svg_id(position.entity);
    let name = xml_escape(position.entity);
    let label = xml_escape(
        position
            .entity
            .strip_prefix("otap.")
            .unwrap_or(position.entity),
    );
    let events = signals.events.len();
    let metrics = signals.metric_count();
    let (x, y) = (position.x, position.y);
    writeln!(
        svg,
        r#"<g id="entity-{id}" class="entity-node {}" transform="translate({x} {y})" data-entity="{name}" role="button" tabindex="0" aria-label="{name}, {events} events, {metrics} metrics" aria-expanded="false" aria-controls="inspector">
  <title>{name}: {events} events, {metrics} metrics</title>
  <rect class="card" width="{CARD_WIDTH}" height="{CARD_HEIGHT}" rx="10"/>
  <rect class="accent" x="0" y="17" width="4" height="30" rx="2"/>
  <text class="entity-name" x="15" y="26">{label}</text>
  <text class="counts" x="15" y="48">{events} events  &#183;  {metrics} metrics</text>
  <path class="chevron" d="M209 41l5 5-5 5"/>
</g>"#,
        position.class
    )?;
    Ok(())
}

fn render_inspector(
    svg: &mut String,
    registry: &Registry,
    signals: &BTreeMap<String, EntitySignals>,
) -> Result<()> {
    svg.push_str(r#"<foreignObject id="inspector" hidden="hidden" x="0" y="0" width="100%" height="1">
<div xmlns="http://www.w3.org/1999/xhtml" class="sheet">
  <section class="welcome dock-only"><div class="kicker">SIGNAL INSPECTOR</div>
    <h2>Select a scope</h2><p>Pick a card on the map to explore its events and metric sets here.</p>
    <button id="start-inspecting" type="button">Inspect engine &#8594;</button>
    <button id="start-search" type="button">Search all entities</button>
  </section>
  <header class="sheet-header">
    <div><div class="kicker">SIGNAL INSPECTOR</div><h1 id="scope-title" tabindex="-1"></h1></div>
    <button id="back" type="button">Back to map &#8593;</button>
  </header>
  <p id="scope-context"></p>
  <details id="shared-context"><summary>Shared context</summary><div id="context-body"></div></details>
  <div class="search-tools"><label for="filter">Find a signal</label>
    <select id="search-scope" aria-label="Search scope">
      <option value="entity">Selected entity</option>
      <option value="registry">All entities</option>
    </select>
  </div>
  <input id="filter" type="search" placeholder="Filter by signal, metric set, or attribute key" autocomplete="off"/>
  <p id="matches" role="status"></p>
  <section id="registry-results" aria-label="Registry search results" tabindex="0" hidden="hidden"></section>
  <div class="switcher" role="group" aria-label="Signals to display">
    <button type="button" id="show-events" aria-keyshortcuts="E" aria-pressed="true">Events</button>
    <button type="button" id="show-metrics" aria-keyshortcuts="M" aria-pressed="false">Metric sets</button>
  </div>
"#);
    for (name, content) in signals {
        let scope = &registry.entities[name].annotations.otap_dataflow;
        let context = if let Some(base) = &scope.scope_variant_of {
            format!("Variant of {base}")
        } else if !scope.parent_entities.is_empty() {
            format!("Parent scope: {}", scope.parent_entities.join(", "))
        } else {
            "Engine resource scope".to_owned()
        };
        let id = svg_id(name);
        writeln!(
            svg,
            r#"<section class="detail-panel" id="detail-{id}" data-context="{}" hidden="hidden">"#,
            xml_escape(&context)
        )?;
        writeln!(
            svg,
            r#"<div class="columns"><section><h2>Events <small>{}</small></h2><ul class="events">"#,
            content.events.len()
        )?;
        for event in &content.events {
            writeln!(svg, "<li><code>{}</code></li>", xml_escape(event))?;
        }
        writeln!(
            svg,
            r#"</ul><p class="empty">No matching events.</p></section>
<section><h2 class="sets-heading" tabindex="-1">Metric sets <small>{}</small></h2><div class="sets">"#,
            content.metric_sets.len()
        )?;
        for (set, metrics) in &content.metric_sets {
            writeln!(
                svg,
                r#"<details><summary><code>{}</code> <small>{}</small></summary><ul>"#,
                xml_escape(set),
                metrics.len()
            )?;
            for metric in metrics {
                writeln!(svg, "<li><code>{}</code></li>", xml_escape(metric))?;
            }
            svg.push_str("</ul></details>\n");
        }
        svg.push_str(
            r#"</div><p class="empty">No matching metric sets.</p></section></div>
</section>
"#,
        );
    }
    svg.push_str(r#"</div></foreignObject>
<g id="rail-divider" tabindex="0" role="separator" aria-orientation="vertical" aria-controls="overview inspector" aria-label="Resize map and signal inspector">
  <title>Drag to resize. Left or Right moves the divider; Enter or double-click resets it.</title>
  <rect class="hit" x="-9" y="0" width="18" height="1"/>
  <path class="track" d="M0 0v1"/>
  <g class="handle"><rect class="grip" x="-6" y="-22" width="12" height="44" rx="6"/><path class="grip-line" d="M-1.7 -7v14 M1.7 -7v14"/></g>
</g>
"#);
    Ok(())
}

fn xml_escape(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn svg_id(value: &str) -> String {
    value
        .chars()
        .map(|character| {
            if character.is_ascii_alphanumeric() {
                character
            } else {
                '-'
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unsupported_named_entities(value: &str) -> Vec<String> {
        let mut result = Vec::new();
        let mut rest = value;
        while let Some(start) = rest.find('&') {
            rest = &rest[start + 1..];
            let Some(end) = rest.find(';') else {
                break;
            };
            let entity = &rest[..end];
            if entity
                .chars()
                .all(|character| character.is_ascii_alphanumeric())
                && !matches!(entity, "amp" | "lt" | "gt" | "quot" | "apos")
            {
                result.push(entity.to_owned());
            }
            rest = &rest[end + 1..];
        }
        result
    }

    fn checked_in_registry() -> Registry {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
        Registry::load(&root.join("semconv")).unwrap()
    }

    /// Scenario: the inspector describes a node, its engine resource, and two signals on that node.
    /// Guarantees: entity roles, resource identity, per-signal keys, and enum values stay distinct.
    #[test]
    fn inspector_separates_shared_context_from_signal_attributes() {
        use serde_json::json;
        let schema = inspector_schema(&checked_in_registry()).unwrap();
        assert_eq!(schema["resources"], json!(["otap.engine"]));
        assert_eq!(
            schema["entities"]["otap.engine"]["identity"],
            json!([["service.instance.id", null]])
        );
        let node = &schema["entities"]["otap.node"];
        assert!(
            node["identity"]
                .as_array()
                .unwrap()
                .contains(&json!(["node.id", null]))
        );
        assert_eq!(
            node["description"],
            json!([["node.type", "required"], ["node.urn", "required"]])
        );
        assert_eq!(schema["entities"]["otap.node.custom"]["dynamic"], true);
        assert_eq!(
            schema["metrics"]["receiver.otlp.requests.rejected"],
            json!([["error.type", "recommended"], ["protocol", "recommended"]])
        );
        assert_eq!(
            schema["events"]["admission.metrics.reporting.fail"],
            json!([["error", "required"]])
        );
        assert!(
            schema["attributes"]["protocol"]["values"]
                .as_array()
                .unwrap()
                .contains(&json!("grpc"))
        );
    }

    /// Scenario: a signal starts using a different resource from the others.
    /// Guarantees: the inspector refuses to label that resource as common to all signals.
    #[test]
    fn inconsistent_shared_resource_is_rejected() {
        let mut registry = checked_in_registry();
        registry
            .metrics
            .values_mut()
            .next()
            .unwrap()
            .entity_associations = vec![serde_yaml::Value::from("otap.node")];
        assert!(
            inspector_schema(&registry)
                .unwrap_err()
                .to_string()
                .contains("common resource")
        );
    }

    /// Scenario: the complete checked-in registry is rendered as an interactive entity SVG.
    /// Guarantees: every signal is embedded, one detail panel exists per entity, XML entities are valid, and the checked-in output is deterministic.
    #[test]
    fn checked_in_entity_signal_graph_matches_the_registry() {
        let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .parent()
            .expect("xtask manifest must live in the repository");
        let registry = Registry::load(&repo_root.join("semconv")).unwrap();
        let svg = render_svg(&registry).unwrap();
        assert_eq!(svg, render_svg(&registry).unwrap());
        assert_eq!(
            svg.matches("class=\"entity-node ").count(),
            registry.entities.len()
        );
        assert_eq!(
            svg.matches("class=\"detail-panel\"").count(),
            registry.entities.len()
        );
        let mut edges = 0;
        for entity in registry.entities.values() {
            let scope = &entity.annotations.otap_dataflow;
            for (sources, relation) in [
                (scope.parent_entities.as_slice(), "parent-scope"),
                (scope.scope_variant_of.as_slice(), "scope-variant"),
            ] {
                for source in sources {
                    let edge = format!(
                        r#"class="entity-edge {relation}" data-from="{source}" data-to="{}""#,
                        entity.r#type
                    );
                    assert_eq!(svg.matches(&edge).count(), 1, "{edge}");
                    edges += 1;
                }
            }
        }
        assert_eq!(svg.matches(" data-from=").count(), edges);
        // An event must be in its own scope, and a metric in its own set.
        for (name, content) in collect_entity_signals(&registry).unwrap() {
            let (_, section) = svg
                .split_once(&format!(r#"id="detail-{}" "#, svg_id(&name)))
                .unwrap();
            let section = section
                .split(r#"<section class="detail-panel""#)
                .next()
                .unwrap();
            let (events, sets) = section.split_once(r#"<div class="sets">"#).unwrap();
            assert_eq!(events.matches("<li>").count(), content.events.len());
            for event in &content.events {
                assert!(events.contains(&format!("<code>{}</code>", xml_escape(event))));
            }
            for (set, metrics) in &content.metric_sets {
                let (_, entries) = sets
                    .split_once(&format!("<summary><code>{}</code>", xml_escape(set)))
                    .unwrap();
                let entries = entries.split_once("</details>").unwrap().0;
                assert_eq!(entries.matches("<li>").count(), metrics.len());
                for metric in metrics {
                    assert!(entries.contains(&format!("<code>{}</code>", xml_escape(metric))));
                }
            }
            assert_eq!(sets.matches("<details>").count(), content.metric_sets.len());
        }
        assert!(unsupported_named_entities(&svg).is_empty());
        for event in registry.events.keys() {
            assert!(svg.contains(&xml_escape(event)), "missing event {event}");
        }
        for metric in registry.metrics.keys() {
            assert!(svg.contains(&xml_escape(metric)), "missing metric {metric}");
        }
        let checked_in = fs::read_to_string(repo_root.join(DEFAULT_OUTPUT)).unwrap();
        assert!(
            checked_in == svg,
            "{DEFAULT_OUTPUT} is stale; run `cargo xtask semconv-graph`"
        );
    }
}
