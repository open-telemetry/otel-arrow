# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0

def by_key(f): map({key: f, value: .}) | from_entries;
def scope: .annotations.otap_dataflow;
# The OTAP registry defaults an omitted producing scope to the engine
# (not the resource association). An explicit scope list takes precedence.
def producers: scope.scope_entities // ["otap.engine"];
def type_summary:
  if type == "string" then {type: .}
  else {type: "enum", values: [.members[].value]} end;
# Most uses inherit their native type. Only contextual refinements need
# a third tuple entry; keep the standalone catalog compact.
# Conditional levels are objects such as {conditionally_required: "<condition>"};
# render them as one label so the inspector never shows a raw object.
def requirement_label:
  if type == "object" then (to_entries[0] | "\(.key): \(.value)") else . end;
def attribute_refs: map([.key, (.requirement_level | requirement_label)] +
  (if scope.value_type == null then [] else [(scope.value_type | type_summary)] end));
def signal_refs: map({key: .name, value: ((.attributes // []) | attribute_refs)}) | from_entries;

# A resource is not a producing scope. Display a shared resource only if all
# signals unconditionally declare the same, nonempty set of known entities.
def common_resources($types):
  [ .[] | .name as $name
    | [.entity_associations[]?
       | if keys == ["type"] and (.type as $t | $types | index($t) != null)
         then .type else error("unsupported resource association on \($name)") end]
    | unique ] | unique
  | if length == 1 and (.[0] | length) > 0 then .[0]
    else error("signals do not share a common resource context") end;

def inspector_schema($signals; $resources; $imports):
  ([$signals[].attributes[]?.key] | unique) as $used
  | (($imports + .attributes) | by_key(.key)) as $definitions
  | {
      attributes: ([$used[] as $key | $definitions[$key]
        | if . == null then error("missing attribute definition for \($key)") else . end
        | {key: $key, value: ({brief} + (.type | type_summary))}] | from_entries),
      entities: ([.entities[] | {key: .type, value: {
        description: ((.description // []) | attribute_refs),
        dynamic: (scope.dynamic_identity // false),
        identity: ((.identity // []) | attribute_refs)}}] | from_entries),
      events: (.events | signal_refs), metrics: (.metrics | signal_refs), resources: $resources
    };

def panel($r):
  .type as $entity
  | (scope.parent_entities // []) as $parents
  | {
      type: $entity, id: ($entity | gsub("[^A-Za-z0-9]"; "-")),
      label: ($entity | ltrimstr("otap.")),
      context: (if scope.scope_variant_of then "Variant of " + scope.scope_variant_of
                elif ($parents | length) > 0 then "Parent scope: " + ($parents | join(", "))
                else "Engine resource scope" end),
      events: ([$r.events[] | select(producers | index($entity) != null) | .name] | sort),
      sets: ([$r.metrics[] | select(producers | index($entity) != null)]
             | group_by(scope.metric_set)
             | map({name: (.[0] | scope.metric_set), metrics: (map(.name) | sort)}))
    }
  | .metric_count = ([.sets[].metrics[]] | length);

def edges($positions):
  [.[] | .type as $child
   | ((scope.parent_entities[]? | {from: ., relation: "parent-scope"}),
      (scope.scope_variant_of // empty | {from: ., relation: "scope-variant"}))
   | . + {to: $child}
   | .parent = ($positions[.from] // error("unknown parent scope \(.from)"))
   | .child = $positions[$child]
   | .delta = (.child.x - .parent.x)] as $edges
  # Number the departure ports on each side from nearest to furthest child.
  | $edges | map(. as $edge
      | .rank = ([$edges[] | select(.from == $edge.from and
          ((.delta > 0) == ($edge.delta > 0)) and ((.delta < 0) == ($edge.delta < 0)) and
          ((.delta | fabs) <= ($edge.delta | fabs)))] | length));

def entity_map($layout):
  # Consult imported definitions for labels and types, not for signal ownership.
  [.dependencies[]?.registry.attributes[]?] as $imports
  | .registry as $r | $r | (.entities | sort_by(.type)) as $entities
  | ($entities | map(.type)) as $types
  | ($layout | map(.type) | sort) as $placed
  | if $placed != $types then error("layout must position every entity exactly once; missing: \($types - $placed), extra: \($placed - $types), duplicates: \($placed | group_by(.) | map(select(length > 1) | .[0]))") else . end
  | ($r.events + $r.metrics) as $signals
  | ([$signals[] | producers[]] | unique - $types) as $unknown
  | if $unknown != [] then error("unknown producing scopes: \($unknown)") else . end
  | if any(.metrics[]; (scope.metric_set // "") == "") then error("metric is missing its metric set") else . end
  | ($signals | common_resources($types)) as $resources
  | ($entities | map(panel($r))) as $panels
  | ($panels | by_key(.type)) as $by_type
  | {
      nodes: ($layout | map(. + $by_type[.type])), panels: $panels,
      edges: ($entities | edges($layout | by_key(.type))),
      totals: {entities: ($types|length), events: (.events|length), metrics: (.metrics|length),
               metric_sets: ([.metrics[] | scope.metric_set] | unique | length)},
      schema_json: (inspector_schema($signals; $resources; $imports) | @json)
    };
