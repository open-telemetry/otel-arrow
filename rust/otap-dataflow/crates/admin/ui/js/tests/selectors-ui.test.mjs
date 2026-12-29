import test from "node:test";
import assert from "node:assert/strict";

import {
  formatCoreRanges,
  renderGenerationSelector,
  setOpenDropdown,
} from "../selectors-ui.js";

function element() {
  const classes = new Set();
  const attributes = {};
  return {
    attributes,
    setAttribute: (name, value) => {
      attributes[name] = value;
    },
    textContent: "",
    innerHTML: "",
    classList: {
      add: (name) => classes.add(name),
      toggle: (name, on) => (on ? classes.add(name) : classes.delete(name)),
      contains: (name) => classes.has(name),
    },
  };
}

function render(elements, generations, selectedGenerationKey = null) {
  renderGenerationSelector({ ...elements, generations, selectedGenerationKey });
}

const elements = () => ({
  generationSelector: element(),
  generationSelectBtn: element(),
  generationSelectValue: element(),
  generationOverlay: element(),
});
const GENERATIONS = [
  { key: 'uid"1/0', label: "Generation 0", coreIds: ["2", "3"] },
  { key: "uid-1/1", label: "Generation <1>", coreIds: ["2"] },
];

// Scenario: A pipeline gets a second generation, which is selected, and then has one again.
// Guarantees: The selector is visible only while there are several, and its open list is
// closed and emptied when it goes away.
test("the generation selector is visible only with several generations", () => {
  const ui = elements();

  render(ui, GENERATIONS.slice(0, 1));
  assert.equal(ui.generationSelector.classList.contains("hidden"), true);
  render(ui, GENERATIONS, "uid-1/1");
  assert.equal(ui.generationSelector.classList.contains("hidden"), false);
  assert.equal(ui.generationSelectValue.textContent, "Generation <1>");
  ui.generationSelectBtn.setAttribute("aria-expanded", "true");
  render(ui, GENERATIONS.slice(1));
  assert.equal(ui.generationSelectBtn.attributes["aria-expanded"], "false");
  assert.equal(ui.generationSelector.classList.contains("hidden"), true);
  assert.equal(ui.generationOverlay.classList.contains("hidden"), true);
  assert.equal(ui.generationOverlay.innerHTML, "");
});

// Scenario: Two generations are listed and none is selected.
// Guarantees: "All generations" comes first and is marked as selected, each generation names
// its cores, and keys, labels and titles are escaped.
test("the generation selector lists each generation with its cores", () => {
  const ui = elements();
  render(ui, GENERATIONS);

  assert.equal(ui.generationSelectValue.textContent, "All generations (2)");
  const options = ui.generationOverlay.innerHTML.split("<button").slice(1);
  assert.equal(options.length, 3);
  assert.match(options[0], /option-selected.*data-generation-key=""/);
  assert.match(options[0], /All generations \(2\)/);
  assert.match(options[1], /data-generation-key="uid&quot;1\/0"/);
  assert.match(options[1], /Generation 0 - cores 2, 3/);
  assert.match(options[2], /Generation &lt;1&gt; - core 2</);
  assert.match(options[2], /title="Generation &lt;1&gt; - core 2"/);
  assert.equal(options.slice(1).some((option) => option.includes("option-selected")), false);
});

// Scenario: Core lists have no, short and long runs, and ids with several digits.
// Guarantees: Only runs of three or more are shortened, and no core is lost or added.
test("formatCoreRanges shortens runs of cores", () => {
  assert.equal(formatCoreRanges([]), "");
  assert.equal(formatCoreRanges(["5"]), "5");
  assert.equal(formatCoreRanges(["2", "3"]), "2, 3");
  assert.equal(formatCoreRanges(["0", "1", "2", "3", "8"]), "0-3, 8");
  assert.equal(formatCoreRanges(["1", "3", "9", "10", "11"]), "1, 3, 9-11");
});

// Scenario: One of two dropdowns is opened, then the other, and then all are closed.
// Guarantees: At most one is open, and `aria-expanded` of each button always matches.
test("setOpenDropdown opens one dropdown at a time", () => {
  const dropdowns = [0, 1].map(() => ({ button: element(), overlay: element() }));
  const state = () =>
    dropdowns.map(({ button, overlay }) => [
      !overlay.classList.contains("hidden"),
      button.attributes["aria-expanded"],
    ]);

  setOpenDropdown(dropdowns, dropdowns[0].overlay);
  assert.deepEqual(state(), [[true, "true"], [false, "false"]]);
  setOpenDropdown(dropdowns, dropdowns[1].overlay);
  assert.deepEqual(state(), [[false, "false"], [true, "true"]]);
  setOpenDropdown(dropdowns);
  assert.deepEqual(state(), [[false, "false"], [false, "false"]]);
});
