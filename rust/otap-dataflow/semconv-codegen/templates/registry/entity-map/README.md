# Entity map Weaver target

To generate the standalone SVG, run `cargo xtask semconv-graph` from
`rust/otap-dataflow` with Weaver v0.28.0 on your path. It writes
`semconv/entity-signal-graph.svg`, which is ignored by git; the
[published map][published-map] is rendered from `main` after merge. Edit the
registry to change what the map shows; edit these files to change how it is
presented.

[published-map]: https://open-telemetry.github.io/otel-arrow/semconv/entity-map.svg

## At generation time

- [weaver.yaml](weaver.yaml) configures the target: run the filter, pass its
  result to one template, and write one SVG.
- [entity-map.jq](entity-map.jq) is a jq filter that reshapes the resolved
  registry into cards, relationships, event lists, metric sets, and attribute
  metadata. The [layout file](../../../entity-map-layout.yaml) supplies card
  positions and colors, not signal ownership.
- [entity-map.svg.j2](entity-map.svg.j2) is a Jinja template: it writes the
  SVG cards and arrows, inspector lists, and embedded metadata. It uses
  [edge-path.j2](edge-path.j2) to draw the initial arrows and includes the CSS
  and JavaScript so the SVG needs no external assets.

## In the browser

[diagram.css](diagram.css) styles the map, inspector, and day/night themes.
[diagram.js](diagram.js) reads the generated cards, signal lists, and metadata.
It fits cards and reroutes arrows as the window changes, handles selection and
keyboard navigation, and powers the searchable inspector. It does not fetch
the registry or decide which signals belong to an entity. A static image
preview shows the map; open the SVG directly to use the controls.
