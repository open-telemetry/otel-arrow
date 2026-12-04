# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0

# A wire metric can have multiple Rust declarations. Resolve each declaration
# once so the field type, descriptor and implementation all see the same metric.
def declaration_metrics($decl):
  map(.name as $name
    | select(if $decl.metrics == null then true else ($decl.metrics | index($name)) != null end)
    | ($decl.overrides // {})[$name] as $override
    | .brief = ($override.brief // .brief)
    | if $override.instrument then
        . * {annotations: {otap_dataflow: {rust: {instrument: $override.instrument}}}}
      else . end);

def metric_sets($sets):
  .registry as $r
  | $sets | map(. as $spec
    | [$r.metrics[] | select(.annotations.otap_dataflow.metric_set == $spec.id)] as $metrics
    | {spec: $spec, metrics: $metrics, entities: $r.entities,
       declarations: [($spec.rust.types // [$spec.rust])[] as $decl
         | {type: $decl.type, metrics: ($metrics | declaration_metrics($decl))}]});
