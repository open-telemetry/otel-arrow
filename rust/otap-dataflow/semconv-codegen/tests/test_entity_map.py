# Copyright The OpenTelemetry Authors
# SPDX-License-Identifier: Apache-2.0
"""Regression tests for the actual Weaver target, using an offline registry."""

import json
from pathlib import Path
import subprocess
import tempfile
import unittest
import xml.etree.ElementTree as ET

TEMPLATES = Path(__file__).resolve().parents[1] / "templates"
LAYOUT = [
    {"type": "otap.engine", "x": 10, "y": 10, "accent": "core"},
    {"type": "otap.node", "x": 20, "y": 100, "accent": "node"},
]


class EntityMapTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.registry = self.root / "registry"
        self.registry.mkdir()
        (self.registry / "manifest.yaml").write_text(json.dumps({
            "file_format": "definition_manifest/2.0", "name": "test.map",
            "description": "Local test registry.", "schema_url": "https://example.org/schemas/1.0.0",
        }), encoding="utf-8")
        common = {"stability": "development", "requirement_level": "recommended", "brief": "Fixture."}
        self.model = {
            "file_format": "definition/2",
            "attributes": [
                {"key": "node.id", "type": "int", "brief": "Node ID.", "stability": "development"},
                {"key": "protocol", "type": {"members": [
                    {"id": "tcp", "value": "tcp", "brief": "TCP.", "stability": "development"},
                ]}, "brief": "Text with ]]> & <.", "stability": "development"},
            ],
            "entities": [
                {**common, "type": n["type"], "identity": [{"ref": "node.id"}]} for n in LAYOUT
            ],
            "events": [{**common, "name": "engine.started", "entity_associations": ["otap.engine"]}],
            "metrics": [{**common, "name": "node.requests", "unit": "{request}",
                         "instrument": "counter", "entity_associations": ["otap.engine"],
                         "attributes": [{"ref": "protocol", "requirement_level": "recommended"}],
                         "annotations": {"otap_dataflow": {"metric_set": "requests",
                                                          "scope_entities": ["otap.node"]}}}],
        }
        self.model["entities"][1].update({
            "description": [{"ref": "protocol", "requirement_level": "required"}],
            "annotations": {"otap_dataflow": {"parent_entities": ["otap.engine"]}},
        })

    def generate(self, layout=LAYOUT):
        # JSON is also valid YAML; no third-party parser or upstream dependency needed.
        (self.registry / "model.yaml").write_text(json.dumps(self.model), encoding="utf-8")
        return subprocess.run([
            "weaver", "registry", "generate", "entity-map", str(self.root), "--v2",
            "--registry", str(self.registry), "--templates", str(TEMPLATES),
            "--param", "nodes=" + json.dumps(layout), "--param", "logo_base64=PHN2Zy8+",
        ], capture_output=True, text=True, check=False)

    # Scenario: a default-scope event and a node-scoped metric share an engine resource.
    # Guarantees: scopes, sets, attribute roles, enums and XML-sensitive text survive rendering.
    def test_inspector_contract(self):
        result = self.generate()
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        svg = ET.parse(self.root / "entity-signal-graph.svg")
        schema = json.loads(svg.find(".//*[@id='signal-schema']").text)
        self.assertEqual(schema["resources"], ["otap.engine"])
        self.assertEqual(schema["entities"]["otap.node"], {
            "identity": [["node.id", None]], "description": [["protocol", "required"]], "dynamic": False,
        })
        self.assertEqual(schema["metrics"]["node.requests"], [["protocol", "recommended"]])
        self.assertEqual(schema["attributes"]["protocol"], {
            "brief": "Text with ]]> & <.", "type": "enum", "values": ["tcp"],
        })
        for owner, events, metrics in [("engine", ["engine.started"], []), ("node", [], ["node.requests"])]:
            panel = svg.find(f".//*[@id='detail-otap-{owner}']")
            self.assertEqual([e.text for e in panel.findall(".//*[@class='events']/{*}li/{*}code")], events)
            self.assertEqual([e.text for e in panel.findall(".//*[@class='sets']//{*}li/{*}code")], metrics)
        group = svg.find(".//*[@id='detail-otap-node']//*[@class='sets']/{*}details/{*}summary/{*}code")
        self.assertEqual(group.text, "requests")
        edge = svg.find(".//*[@data-from='otap.engine']")
        self.assertEqual((edge.get("data-to"), edge.get("class")), ("otap.node", "entity-edge parent-scope"))

    # Scenario: two signals refine the same native any key without renaming it.
    # Guarantees: the inspector gets the event integer and the metric enum, not a global union.
    def test_signal_specific_types(self):
        self.model["attributes"].append({"key": "attempt", "type": "any",
                                         "brief": "Attempt.", "stability": "development"})
        enum = {"members": [{"id": k, "value": k, "brief": k, "stability": "development"}
                            for k in ["initial", "retry"]]}
        for signal, typ in [("events", "int"), ("metrics", enum)]:
            self.model[signal][0]["attributes"] = [{
                "ref": "attempt", "requirement_level": "required",
                "annotations": {"otap_dataflow": {"value_type": typ}},
            }]
        result = self.generate()
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        svg = ET.parse(self.root / "entity-signal-graph.svg")
        schema = json.loads(svg.find(".//*[@id='signal-schema']").text)
        self.assertEqual(schema["attributes"]["attempt"]["type"], "any")
        self.assertEqual(schema["events"]["engine.started"][0], ["attempt", "required", {"type": "int"}])
        self.assertEqual(schema["metrics"]["node.requests"][0],
                         ["attempt", "required", {"type": "enum", "values": ["initial", "retry"]}])

    # Scenario: a metric attribute uses an object-valued conditional requirement level.
    # Guarantees: the inspector receives a readable level and condition, never a raw object.
    def test_conditional_requirement_level(self):
        self.model["metrics"][0]["attributes"] = [{
            "ref": "protocol",
            "requirement_level": {"conditionally_required": "If the request failed."},
        }]
        result = self.generate()
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        svg = ET.parse(self.root / "entity-signal-graph.svg")
        schema = json.loads(svg.find(".//*[@id='signal-schema']").text)
        self.assertEqual(schema["metrics"]["node.requests"],
                         [["protocol", "conditionally_required: If the request failed."]])

    # Scenario: an event references a string defined only by a local dependency registry.
    # Guarantees: the inspector shows its upstream metadata without listing unused imported keys.
    def test_imported_event_attribute(self):
        dep = self.root / "dep"
        dep.mkdir()
        dep_url = "https://example.org/base/1.0.0"
        (dep / "manifest.yaml").write_text(json.dumps({
            "file_format": "definition_manifest/2.0", "name": "test.base",
            "description": "Test dependency.", "schema_url": dep_url,
        }), encoding="utf-8")
        (dep / "model.yaml").write_text(json.dumps({
            "file_format": "definition/2",
            "attributes": [{"key": key, "type": "string", "brief": "Imported string.", "stability": "stable"}
                           for key in ["exception.message", "unused.key"]],
        }), encoding="utf-8")
        path = self.registry / "manifest.yaml"
        manifest = json.loads(path.read_text(encoding="utf-8"))
        manifest["dependencies"] = [{"schema_url": dep_url, "registry_path": str(dep)}]
        path.write_text(json.dumps(manifest), encoding="utf-8")
        self.model["events"][0]["attributes"] = [{"ref": "exception.message", "requirement_level": "required"}]
        result = self.generate()
        self.assertEqual(result.returncode, 0, result.stderr + result.stdout)
        schema = json.loads(ET.parse(self.root / "entity-signal-graph.svg").find(".//*[@id='signal-schema']").text)
        self.assertEqual(schema["events"]["engine.started"], [["exception.message", "required"]])
        self.assertEqual(schema["attributes"]["exception.message"], {"brief": "Imported string.", "type": "string"})
        self.assertNotIn("unused.key", schema["attributes"])

    # Scenario: the registry adds a type without adding its presentation coordinates.
    # Guarantees: generation fails rather than silently dropping that type from the map.
    def test_missing_position_rejected(self):
        result = self.generate(LAYOUT[:1])
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("position every entity exactly once", result.stderr + result.stdout)

    # Scenario: one signal no longer uses the common engine resource.
    # Guarantees: the inspector does not present an incorrect shared resource.
    def test_inconsistent_resource_rejected(self):
        self.model["metrics"][0]["entity_associations"] = ["otap.node"]
        result = self.generate()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("common resource context", result.stderr + result.stdout)


if __name__ == "__main__":
    unittest.main()
