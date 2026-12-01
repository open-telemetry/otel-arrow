// Copyright The OpenTelemetry Authors
// SPDX-License-Identifier: Apache-2.0

(() => {
  "use strict";
  const byId = id => document.getElementById(id);
  const root = byId("entity-signal-graph"), map = byId("overview");
  const nodes = [...map.querySelectorAll(".entity-node")];
  // Keep the compact display labels separate from the canonical data-entity IDs.
  const cardNames = new Map(nodes.map(n => [n, n.querySelector(".entity-name").textContent]));
  const edges = [...map.querySelectorAll("[data-from]")];

  const inspector = byId("inspector"), sheet = inspector.firstElementChild;
  const filter = byId("filter"), title = byId("scope-title");
  const wide = map.viewBox.baseVal;
  const wideWidth = wide.width, wideHeight = wide.height;
  const card = nodes[0].querySelector(".card");
  const cardWidth = card.width.baseVal.value, cardHeight = card.height.baseVal.value;
  root.classList.add("enhanced");
  let selected, panel, mapHeight, layoutWidth, narrow;
  let disclosures = new Map();
  let docked = false, viewportHeight = 0;
  const svgNS = root.namespaceURI;
  const banner = document.createElementNS(svgNS, "g");
  const mast = map.querySelector(".masthead"), key = byId("map-key");
  const hint = mast.querySelector(".interactive-hint"), originalHint = hint.textContent;
  root.insertBefore(banner, map);
  const coords = new Map(nodes.map(n => {
    const {e: x, f: y} = n.transform.baseVal.getItem(0).matrix;
    return [n, {x, y}];
  }));
  const levels = [...new Set(nodes.map(n => coords.get(n).y))].sort((a,b) => a-b);

  function highlight(node) {
    const type = node?.dataset.entity;
    const related = new Set();
    for (const edge of edges) {
      const {from, to} = edge.dataset;
      const near = type === from || type === to;
      edge.classList.toggle("related", near);
      if (near) { related.add(from); related.add(to); }
    }
    for (const n of nodes) n.classList.toggle("related", related.has(n.dataset.entity));
  }

  // One depth-first reading/tab order for both layouts. Do not move a focused
  // card while resizing. The static (script-free) image keeps the wide layout.
  const tree = [];
  const seen = new Set();
  function visit(node, depth) {
    if (seen.has(node)) return;
    seen.add(node);
    tree.push({node, depth});
    for (const child of nodes) {
      if (edges.some(e => e.dataset.from === node.dataset.entity && e.dataset.to === child.dataset.entity)) {
        visit(child, depth + 1);
      }
    }
  }
  nodes.filter(n => !edges.some(e => e.dataset.to === n.dataset.entity)).forEach(n => visit(n, 0));
  for (const {node} of tree) map.append(node);

  const byType = new Map(nodes.map(n => [n.dataset.entity, n]));
  const children = new Map(nodes.map(n => [n, []])), parent = new Map();
  for (const edge of edges) {
    const from = byType.get(edge.dataset.from), to = byType.get(edge.dataset.to);
    children.get(from).push(to);
    parent.set(to, from);
  }
  for (const group of children.values()) group.sort((a,b) => coords.get(a).x - coords.get(b).x);
  const rows = levels.map(y => nodes.filter(n => coords.get(n).y === y).sort((a,b) => coords.get(a).x - coords.get(b).x));
  function neighbor(n, direction) {
    const group = children.get(n), dx = c => Math.abs(coords.get(c).x - coords.get(n).x);
    if (!docked && narrow) {
      if (direction === "ArrowLeft") return parent.get(n);
      if (direction === "ArrowRight") return group[0];
      return tree[tree.findIndex(t => t.node === n) + (direction === "ArrowUp" ? -1 : 1)]?.node;
    }
    if (direction === "ArrowUp") return parent.get(n);
    if (direction === "ArrowDown") return group.reduce((best,c) => !best || dx(c) < dx(best) ? c : best, null);
    const row = rows[levels.indexOf(coords.get(n).y)];
    return row[row.indexOf(n) + (direction === "ArrowLeft" ? -1 : 1)];
  }

  const countLabels = new Map(nodes.map(n => [n, n.querySelector(".counts").textContent.trim()]));
  const columns = Math.max(...levels.map(y => nodes.filter(n => coords.get(n).y === y).length));
  const xs = [...coords.values()].map(c => c.x), minX = Math.min(...xs), maxX = Math.max(...xs);
  const pad = 12, gap = 9;
  let measured, manualFraction = null, bounds, drag = null, frame = 0;
  const divider = byId("rail-divider");

  function measureCards() {
    const probe = document.createElementNS(svgNS, "text");
    probe.setAttribute("visibility","hidden"); map.append(probe);
    const length = value => { probe.textContent = value; return probe.getComputedTextLength(); };
    const modes = ["one","wrap","dense"].map(mode => {
      const rows = new Map(); let widest = 0;
      for (const n of nodes) {
        const name = cardNames.get(n), counts = countLabels.get(n);
        probe.setAttribute("class","entity-name");
        let lines = [name], best = length(name);
        if (mode !== "one") {
          for (let i=1; i<name.length; i++) if (name[i] === ".") {
            const pair = [name.slice(0,i), name.slice(i)];
            const w = Math.max(...pair.map(length));
            if (w < best) { best = w; lines = pair; }
          }
        }
        probe.setAttribute("class","counts");
        const values = mode === "dense" ? counts.split(/\s*·\s*/) : [counts];
        widest = Math.max(widest,best,...values.map(length));
        rows.set(n,{lines,values});
      }
      const w = Math.ceil(widest) + 22;
      // If the shared width already fits a title, keep it on one line.
      probe.setAttribute("class","entity-name");
      for (const [n,row] of rows) if (length(cardNames.get(n)) <= w-22) row.lines=[cardNames.get(n)];
      return {w,rows,span:w*columns+gap*(columns-1)+2*pad};
    });
    probe.remove();
    return modes;
  }

  function writeLines(el, lines, y, spacing) {
    el.setAttribute("x",11); el.setAttribute("y",y);
    el.replaceChildren(...lines.map((s,i) => {
      const t=document.createElementNS(svgNS,"tspan");
      t.setAttribute("x",11); if(i) t.setAttribute("dy",spacing); t.textContent=s; return t;
    }));
  }

  function outline(width) {
    const positions = new Map();
    const margin = Math.max(16, (width - 660) / 2);
    for (const {node, depth} of tree) {
      const x = margin + depth * 12, y = 195 + positions.size * 74;
      positions.set(node.dataset.entity, {x, y});
      node.setAttribute("transform", "translate(" + x + " " + y + ")");
      const w = Math.min(width - x - margin, measured[0].w + 22);
      node.querySelector(".card").setAttribute("width", w);
      node.querySelector(".chevron").setAttribute("transform", "translate(" + (w - cardWidth) + " 0)");
    }
    for (const edge of edges) {
      const p = positions.get(edge.dataset.from), c = positions.get(edge.dataset.to);
      const x = p.x + 3, y = c.y + cardHeight / 2;
      edge.setAttribute("d", `M${x} ${p.y+cardHeight} V${y-4} q0 4 4 4 H${c.x-2}`);
    }
    // Leave a small margin after the final card.
    return 195 + positions.size * 74;
  }

  // Route each branch from its own port. Longer branches turn sooner so they
  // pass above the shorter ones, with enough straight line before each arrow.
  function routeBranches(pos, w) {
    for (const edge of edges) {
      const {from,to} = edge.dataset, a = pos.get(from), b = pos.get(to);
      const side = Math.sign(b.x - a.x);
      const branch = children.get(byType.get(from)).filter(n => Math.sign(pos.get(n.dataset.entity).x-a.x) === side);
      if (side < 0) branch.reverse(); // Count ports outwards from the center.
      const spacing = Math.min(18, w * .35 / branch.length);
      const offset = Math.min(Math.abs(b.x-a.x), (branch.indexOf(byType.get(to))+1)*spacing);
      const x = a.x + side*offset, y = a.y + cardHeight;
      const end = b.y - 2, dx = b.x - x, sign = Math.sign(dx);
      if (Math.abs(dx) < 1) { edge.setAttribute("d", `M${x} ${y} V${end}`); continue; }
      const lane = y + (end-y) * (.64 - .32 * Math.min(1, Math.abs(dx)/(2*w)));
      const radius = Math.max(0, Math.min(9, Math.abs(dx)/2, lane-y, end-lane-2));
      edge.setAttribute("d", `M${x} ${y} V${lane-radius} Q${x} ${lane} ${x+sign*radius} ${lane} H${b.x-sign*radius} Q${b.x} ${lane} ${b.x} ${lane+radius} V${end}`);
    }
  }

  function dockLayout(width, height) {
    const modes = measured, min = modes.at(-1).span, max = width - 320;
    const clamp = v => Math.max(min, Math.min(max, Math.round(v)));
    // Reserve one third for signals until the user moves the divider.
    const left = clamp(manualFraction === null ? width - Math.round(width / 3) : width * manualFraction);
    const layout = modes.find(m => m.span <= left) || modes.at(-1);
    const w = layout.w, railWidth = width-left;
    const header = height < 650 ? 108 : 126, graphHeight = height-header;
    bounds = {min,max,left};
    divider.setAttribute("transform","translate("+left+" "+header+")");
    divider.querySelector(".hit").setAttribute("height",graphHeight);
    divider.querySelector(".track").setAttribute("d","M0 0v"+graphHeight);
    divider.querySelector(".handle").setAttribute("transform","translate(0 "+Math.round(graphHeight/2)+")");
    for (const [attr,value] of [["min",min],["max",max],["now",left]]) divider.setAttribute("aria-value"+attr,value);
    divider.setAttribute("aria-valuetext",left+" pixel map, "+railWidth+" pixel inspector");
    const top = height < 650 ? 8 : 16;
    const step = Math.min(108, (graphHeight - cardHeight - 2 * top) / (levels.length - 1));
    const pos = new Map();
    banner.append(mast, key);
    key.classList.toggle("compact-key", railWidth < 390);
    mast.removeAttribute("transform");
    key.setAttribute("transform", "translate(" + (width - railWidth + 18) + " 42)");
    hint.textContent = "↑ ↓ follow branches · ← → move across a row · / finds a signal";
    byId("map-field").setAttribute("transform", "translate(0 0)");
    map.setAttribute("y", header);
    map.setAttribute("width", left);
    map.setAttribute("height", graphHeight);
    map.setAttribute("viewBox", "0 0 " + left + " " + graphHeight);
    for (const n of nodes) {
      const start=coords.get(n), col=(start.x-minX)/(maxX-minX)*(columns-1);
      // Grow the workspace rather than the cards when the divider moves.
      const x=Math.round((left-layout.span)/2+pad+col*(w+gap)), y=top+levels.indexOf(start.y)*step;
      const {lines,values}=layout.rows.get(n);
      n.setAttribute("transform","translate("+x+" "+y+")");
      n.querySelector(".card").setAttribute("width",w);
      writeLines(n.querySelector(".entity-name"),lines,lines.length===2?16:23,14);
      writeLines(n.querySelector(".counts"),values,values.length===2?43:51,13);
      pos.set(n.dataset.entity,{x:x+w/2,y});
    }
    routeBranches(pos, w);
    root.setAttribute("width", width);
    root.setAttribute("height", height);
    root.setAttribute("viewBox", "0 0 "+width+" "+height);
    inspector.setAttribute("x", left);
    inspector.setAttribute("y", header);
    inspector.setAttribute("width", railWidth);
    inspector.setAttribute("height", graphHeight);
    inspector.removeAttribute("hidden");
    byId("back").textContent = "Close";
  }

  function fitSheet() {
    if (docked) return;
    const h = selected ? sheet.offsetHeight + 4 : 0;
    inspector.setAttribute("y", mapHeight);
    inspector.setAttribute("height", Math.max(1, h));
    // Keep the intrinsic aspect ratio in sync as well as the coordinate system.
    root.setAttribute("width", layoutWidth);
    root.setAttribute("viewBox", "0 0 " + layoutWidth + " " + (mapHeight + h));
    root.setAttribute("height", mapHeight + h);
  }
  function layout() {
    const height = window.innerHeight;
    const canDock = window.innerWidth >= 1100 && height >= 560;
    // In split view only the inspector scrolls; ignore any outgoing page scrollbar.
    const width = canDock ? window.innerWidth : Math.max(1, Math.round(root.getBoundingClientRect().width));
    if (width === layoutWidth && height === viewportHeight) return;
    const wasDocked = docked;
    layoutWidth = width; viewportHeight = height;
    docked = canDock;
    root.classList.toggle("docked", docked);
    if (!measured || wasDocked !== docked) measured = measureCards();
    if (docked) {
      root.classList.remove("narrow");
      dockLayout(width, height);
      if (selected && !wasDocked) refresh();
      return;
    }
    if (wasDocked) {
      map.prepend(mast, key);
      hint.textContent = originalHint;
      map.removeAttribute("y"); map.setAttribute("width", "100%");
      inspector.setAttribute("x", 0); inspector.setAttribute("width", "100%");
      if (!selected) inspector.setAttribute("hidden", "hidden");
      byId("back").textContent = "Back to map ↑";
      for (const n of nodes) {
        const name = n.querySelector(".entity-name"), count = n.querySelector(".counts");
        name.textContent = cardNames.get(n); name.setAttribute("x",15); name.setAttribute("y",26);
        count.textContent=countLabels.get(n); count.setAttribute("x",15); count.setAttribute("y",48);
      }
    }
    const compact = width < 950;
    root.classList.toggle("narrow", compact);
    if (compact) {
      mapHeight = outline(width);
      map.setAttribute("viewBox", "0 0 " + width + " " + mapHeight);
    } else {
      const w = measured[0].w + 22;
      routeBranches(new Map(nodes.map(n => [n.dataset.entity, {x:coords.get(n).x+cardWidth/2, y:coords.get(n).y}])), w);
      for (const node of nodes) {
        const pos=coords.get(node);
        node.setAttribute("transform","translate("+(pos.x+(cardWidth-w)/2)+" "+pos.y+")");
        node.querySelector(".card").setAttribute("width",w);
        node.querySelector(".chevron").setAttribute("transform","translate("+(w-cardWidth)+" 0)");
      }
      map.setAttribute("viewBox", "0 0 " + wideWidth + " " + wideHeight);
      mapHeight = Math.ceil(width * wideHeight / wideWidth);
    }
    narrow = compact;
    map.querySelector(".masthead").setAttribute("transform", compact ? "translate(-20 0)" : "translate(0 0)");
    byId("map-key").setAttribute("transform", compact ? "translate(16 132)" : "translate(842 42)");
    byId("map-field").setAttribute("transform", compact ? "translate(0 180)" : "translate(0 126)");
    map.setAttribute("height", mapHeight);
    fitSheet();
  }

  function showList(metrics) {
    root.classList.toggle("show-metrics", metrics);
    byId("show-events").setAttribute("aria-pressed", !metrics);
    byId("show-metrics").setAttribute("aria-pressed", metrics);
    if (panel) panel.scrollTop = 0;
  }
  const schema = JSON.parse(byId("signal-schema").textContent);
  const html = (tag, text) => {
    const e=document.createElementNS("http://www.w3.org/1999/xhtml",tag);
    if (text !== undefined) e.textContent=text;
    return e;
  };
  const searchFields = new WeakMap();
  function showContext(type) {
    const disclosure = byId("shared-context"), body = byId("context-body");
    disclosure.open = false;
    body.replaceChildren();
    function group(host, label, refs, dynamic, badgeFor = () => "") {
      if (label) host.append(html("h3", label));
      if (!refs.length) { host.append(html("p", "None declared.")); return; }
      const keys = html("div"); keys.className = "keys";
      for (const [key, requirement] of refs) {
        const chip = html("span"); chip.append(html("code", key));
        if (badgeFor(key)) chip.append(" ", html("small", badgeFor(key)));
        if (dynamic && key === "custom") chip.append(" ", html("small", "dynamic keys"));
        if (requirement) chip.append(" ", html("small", requirement));
        keys.append(chip);
      }
      host.append(keys);
    }
    const scope = schema.entities[type];
    if (!schema.resources.includes(type)) {
      const onResource = new Set(schema.resources.flatMap(r => schema.entities[r].identity.map(([k]) => k)));
      group(body, "Identifying attributes", scope.identity, scope.dynamic, key => onResource.has(key) ? "also on resource" : "");
      group(body, "Descriptive attributes", scope.description, false);
    }
    for (const resource of schema.resources) {
      const section = html("section"), heading = html("h3", "Resource · ");
      section.className = "resource"; heading.append(html("code", resource)); section.append(heading);
      const spec = schema.entities[resource];
      group(section, null, spec.identity, spec.dynamic, () => "identifying");
      if (spec.description.length) group(section, "Descriptive attributes", spec.description, false);
      if (resource === type) section.append(html("p", "The selected entity is the resource."));
      body.append(section);
    }
    body.scrollTop = 0;
  }
  function addSignalDetails(row,kind) {
    const code=row.querySelector("code"), name=code.textContent;
    const uses=schema[kind][name];
    searchFields.set(row,[name,...uses.map(([key])=>key)].map(s=>s.toLowerCase()));
    const details=html("details"), summary=html("summary"), badge=html("small",uses.length+" "+(uses.length===1?"attribute":"attributes"));
    details.className="signal-attrs"; row.classList.add("signal-row");
    summary.append(code,badge); details.append(summary); row.replaceChildren(details);
    const role = kind==="events" ? "Event payload" : "Metric datapoint";
    details.addEventListener("toggle", function fill() {
      if (!details.open) return;
      details.removeEventListener("toggle",fill);
      const body=html("div"), label=html("p",role+" attributes");
      body.className="schema-body"; label.className="schema-role"; body.append(label);
      if (!uses.length) body.append(html("p","None declared on this signal. See Shared context for entity and resource attributes."));
      else {
        const dl=html("dl");
        for (const [key,requirement] of uses) {
          const spec=schema.attributes[key], dt=html("dt"), dd=html("dd",spec.brief);
          dt.append(html("code",key)," ",html("small",[spec.type,requirement].filter(Boolean).join(" · ")));
          if (spec.values) {
            const enumeration=html("details"); enumeration.className="enum-values";
            enumeration.append(html("summary","Registry enum values ("+spec.values.length+")"),html("p",spec.values.join(", ")));
            dd.append(enumeration);
          }
          dl.append(dt,dd);
        }
        body.append(dl);
      }
      details.append(body);
    });
  }
  function refresh() {
    const q = filter.value.trim().toLowerCase();
    const matchesSignal = row => searchFields.get(row).some(s=>s.includes(q));
    let events = 0, sets = 0, metrics = 0;
    for (const row of panel.querySelector(".events").children) {
      row.hidden = !matchesSignal(row);
      if (!row.hidden) events++;
    }
    for (const group of panel.querySelector(".sets").children) {
      const matchesSet = group.querySelector("summary code").textContent.toLowerCase().includes(q);
      let hits = 0;
      for (const row of group.querySelectorAll("li")) {
        row.hidden = !(matchesSet || matchesSignal(row));
        if (!row.hidden) hits++;
      }
      metrics += hits;
      group.hidden = hits === 0;
      if (!group.hidden) sets++;
      if (q) {
        if (!disclosures.has(group)) disclosures.set(group, group.open);
        group.open = hits > 0;
      } else if (disclosures.has(group)) {
        group.open = disclosures.get(group);
      }
    }
    if (!q) disclosures.clear();
    for (const [list, count] of [["events", events], ["sets", sets]]) {
      const empty = panel.querySelector("." + list + " + .empty");
      empty.hidden = count !== 0;
      empty.textContent = q
        ? "No matching " + (list === "events" ? "events." : "metric sets.")
        : "No " + (list === "events" ? "events" : "metric sets") + " associated with this type.";
    }
    const count = (n, unit) => n + " " + unit + (n === 1 ? "" : "s");
    byId("matches").textContent = (q ? "Matches: " : "") + [count(events, "event"), count(sets, "metric set"), count(metrics, "metric")].join(" · ");
    byId("show-events").textContent = "Events ("+events+")";
    byId("show-metrics").textContent = "Metric sets ("+sets+")";
    if (docked && (!events || !metrics) && (events || metrics)) showList(!events);
    fitSheet();
  }

  function closeDetails(returnFocus) {
    if (!selected) return;
    const previous = selected;
    previous.setAttribute("aria-expanded", "false");
    panel.hidden = true;
    if (!docked) inspector.setAttribute("hidden", "hidden");
    root.classList.remove("inspecting");
    selected = null;
    highlight(null);
    fitSheet();
    if (returnFocus) {
      previous.focus({preventScroll: true});
      if (!docked) previous.scrollIntoView({block: "center"});
    }
  }
  function openDetails(node) {
    if (node === selected) { closeDetails(true); return; }
    const keepQuery = docked && !!selected;
    closeDetails(false);
    selected = node;
    root.classList.add("inspecting");
    node.setAttribute("aria-expanded", "true");
    highlight(node);
    panel = byId(node.id.replace(/^entity-/, "detail-"));
    panel.tabIndex = 0;
    panel.setAttribute("aria-labelledby", "scope-title");
    // Break long identifiers at semantic separators, without changing search or copy text.
    if (!panel.dataset.wrapped) {
      for (const badge of panel.querySelectorAll(".sets > details > summary small")) {
        badge.textContent += badge.textContent === "1" ? " metric" : " metrics";
      }
      for (const row of panel.querySelectorAll(".events > li")) addSignalDetails(row,"events");
      for (const row of panel.querySelectorAll(".sets li")) addSignalDetails(row,"metrics");
      for (const code of panel.querySelectorAll("code")) {
        const parts = code.textContent.split(/(?<=[._])/);
        code.textContent = "";
        for (const [i, part] of parts.entries()) {
          if (i) code.append(document.createElementNS("http://www.w3.org/1999/xhtml", "wbr"));
          code.append(part);
        }
      }
      panel.dataset.wrapped = "true";
    }
    title.textContent = node.dataset.entity;
    showContext(node.dataset.entity);
    byId("scope-context").textContent = panel.dataset.context;
    if (!keepQuery) { filter.value = ""; showList(false); }
    disclosures = new Map();
    panel.querySelectorAll("details[open]").forEach(group => { group.open = false; });
    panel.hidden = false;
    inspector.removeAttribute("hidden");
    refresh();
    panel.scrollTop = 0;
    if (docked) node.focus({preventScroll:true});
    else {
      title.focus({preventScroll: true});
      inspector.scrollIntoView({block: "start"});
    }
  }
  for (const node of nodes) {
    // One Tab stop for the map; Tab then reaches the inspector without
    // traversing every card. Arrow keys belong only to the focused card.
    node.setAttribute("tabindex", node === tree[0].node ? "0" : "-1");
    node.addEventListener("focus", () => {
      for (const n of nodes) n.setAttribute("tabindex", n === node ? "0" : "-1");
    });
    node.addEventListener("click", () => openDetails(node));
    node.addEventListener("keydown", e => {
      if (e.key === "Enter" || e.key === " ") { e.preventDefault(); openDetails(node); }
      if (!e.altKey && !e.ctrlKey && !e.metaKey && ["ArrowUp","ArrowDown","ArrowLeft","ArrowRight"].includes(e.key)) {
        e.preventDefault();
        const next = neighbor(node, e.key);
        if (next && docked && next !== selected) openDetails(next);
        else if (next) next.focus({preventScroll:docked});
      }
      if (docked && selected && e.key === "/") { e.preventDefault(); filter.focus(); }
    });
    for (const name of ["pointerenter", "focus"]) node.addEventListener(name, () => highlight(node));
    for (const name of ["pointerleave", "blur"]) node.addEventListener(name, () => highlight(selected));
  }
  filter.addEventListener("input", () => { panel.scrollTop = 0; refresh(); });
  sheet.addEventListener("click", e => {
    if (e.target.closest(".jump-sets")) {
      const heading = panel.querySelector(".sets-heading");
      heading.focus({preventScroll: true});
      heading.scrollIntoView({block: "start"});
    }
  });
  byId("back").addEventListener("click", () => closeDetails(true));
  byId("start-inspecting").addEventListener("click", () => openDetails(byId("entity-otap-engine")));
  byId("show-events").addEventListener("click", () => showList(false));
  byId("show-metrics").addEventListener("click", () => showList(true));
  root.addEventListener("keydown", e => {
    if (selected && e.key === "Escape") { e.preventDefault(); closeDetails(true); }
  });
  function setBoundary(x) {
    if (!docked) return;
    manualFraction = Math.max(bounds.min,Math.min(bounds.max,x)) / layoutWidth;
    if (!frame) frame=requestAnimationFrame(() => {
      frame=0;
      if (docked) dockLayout(layoutWidth, viewportHeight);
    });
  }
  function resetBoundary() {
    manualFraction=null;
    if (docked) dockLayout(layoutWidth,viewportHeight);
  }
  divider.addEventListener("pointerdown", e => {
    if (e.button !== 0 || drag !== null) return;
    drag=e.pointerId; divider.setPointerCapture(drag);
    divider.focus({preventScroll:true}); root.classList.add("drag-sizing"); divider.classList.add("dragging");
    e.preventDefault();
  });
  divider.addEventListener("pointermove", e => {
    if (drag===e.pointerId) {
      const rect=root.getBoundingClientRect();
      setBoundary((e.clientX-rect.left)*layoutWidth/rect.width);
    }
  });
  divider.addEventListener("lostpointercapture", () => {
    drag=null; root.classList.remove("drag-sizing"); divider.classList.remove("dragging");
  });
  divider.addEventListener("dblclick",resetBoundary);
  divider.addEventListener("keydown",e => {
    const step=e.shiftKey?64:16;
    if (e.key==="ArrowLeft") setBoundary(bounds.left-step);
    else if (e.key==="ArrowRight") setBoundary(bounds.left+step);
    else if (e.key==="Home") setBoundary(bounds.min);
    else if (e.key==="End") setBoundary(bounds.max);
    else if (e.key==="Enter") resetBoundary();
    else return;
    e.preventDefault();
  });
  layout();
  window.addEventListener("resize", layout);
  new ResizeObserver(() => { if (selected) fitSheet(); }).observe(sheet);
})();
