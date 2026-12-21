// Boot-time ProseMirror schema & toDOM/parseDOM introspector.
// Probed once at startup inside JSC so tarnish can compile native Rust
// DynamicHtml (DomParser + DOM-less HtmlWriter) with zero app-side Rust code.
(function () {
  function extractAttrsSpec(attrsSpec) {
    if (!attrsSpec) return undefined;
    const out = {};
    for (const key of Object.keys(attrsSpec)) {
      const def = attrsSpec[key];
      if (def && Object.prototype.hasOwnProperty.call(def, "default")) {
        out[key] = { default: def.default };
      } else {
        out[key] = {};
      }
    }
    return out;
  }

  function extractNodeSpec(spec) {
    const out = {};
    const fields = [
      "content", "marks", "group", "inline", "atom", "selectable",
      "draggable", "code", "whitespace", "defining", "definingAsContext",
      "definingForContent", "isolating"
    ];
    for (const f of fields) {
      if (spec[f] !== undefined) out[f] = spec[f];
    }
    const attrs = extractAttrsSpec(spec.attrs);
    if (attrs) out.attrs = attrs;
    return out;
  }

  function extractMarkSpec(spec) {
    const out = {};
    const fields = ["inclusive", "excludes", "group", "spanning", "code"];
    for (const f of fields) {
      if (spec[f] !== undefined) out[f] = spec[f];
    }
    const attrs = extractAttrsSpec(spec.attrs);
    if (attrs) out.attrs = attrs;
    return out;
  }

  function lowerString(str, sentinels) {
    for (const [attr, token] of sentinels) {
      if (str === token) return { exactAttr: attr };
      const idx = str.indexOf(token);
      if (idx !== -1) {
        return {
          interpolated: str.slice(0, idx) + "${" + attr + "}" + str.slice(idx + token.length)
        };
      }
    }
    return { literal: str };
  }

  function lowerStyle(styleStr, sentinels) {
    const parts = styleStr.split(";").map((s) => s.trim()).filter(Boolean);
    const map = {};
    let hasDynamic = false;
    for (const part of parts) {
      const colon = part.indexOf(":");
      if (colon === -1) return null;
      const prop = part.slice(0, colon).trim();
      const val = part.slice(colon + 1).trim();
      const lowered = lowerString(val, sentinels);
      if (lowered.exactAttr) {
        map[prop] = lowered.exactAttr;
        hasDynamic = true;
      } else {
        return null;
      }
    }
    return hasDynamic ? { $style: map } : null;
  }

  function lowerSpecNode(val, sentinels) {
    if (val === 0) return 0;
    if (typeof val === "string") {
      const l = lowerString(val, sentinels);
      if (l.exactAttr) return { $text: l.exactAttr };
      if (l.literal !== undefined) return l.literal;
      return null;
    }
    if (!Array.isArray(val) || val.length === 0 || typeof val[0] !== "string") {
      return null;
    }
    const tagLowered = lowerString(val[0], sentinels);
    const tag = tagLowered.interpolated
      ? tagLowered.interpolated
      : tagLowered.exactAttr
        ? "${" + tagLowered.exactAttr + "}"
        : tagLowered.literal;

    const out = [tag];
    let childStart = 1;
    if (
      val.length > 1 &&
      val[1] !== null &&
      typeof val[1] === "object" &&
      !Array.isArray(val[1])
    ) {
      const attrObj = {};
      for (const [k, v] of Object.entries(val[1])) {
        if (v === null || v === undefined) continue;
        if (typeof v === "string") {
          if (k === "style") {
            const st = lowerStyle(v, sentinels);
            if (st) {
              attrObj[k] = st;
              continue;
            }
          }
          const l = lowerString(v, sentinels);
          if (l.exactAttr) {
            attrObj[k] = { $attr: l.exactAttr };
          } else if (l.literal !== undefined) {
            attrObj[k] = l.literal;
          } else {
            return null;
          }
        } else if (typeof v === "number" || typeof v === "boolean") {
          attrObj[k] = v;
        } else {
          return null;
        }
      }
      if (Object.keys(attrObj).length > 0) out.push(attrObj);
      childStart = 2;
    }

    for (let i = childStart; i < val.length; i++) {
      const child = lowerSpecNode(val[i], sentinels);
      if (child === null) return null;
      out.push(child);
    }
    return out;
  }

  function probeToDOM(toDOM, attrsSpec, isMark, typeObj) {
    const keys = attrsSpec ? Object.keys(attrsSpec) : [];
    const sentinels1 = [];
    const sentinels2 = [];
    const attrs1 = {};
    const attrs2 = {};
    for (let i = 0; i < keys.length; i++) {
      const k = keys[i];
      const def = attrsSpec[k];
      const defVal = def && Object.prototype.hasOwnProperty.call(def, "default") ? def.default : undefined;
      if (typeof defVal === "number") {
        const n1 = 100001 + i;
        const n2 = 200001 + i;
        attrs1[k] = n1;
        attrs2[k] = n2;
        sentinels1.push([k, String(n1)]);
        sentinels2.push([k, String(n2)]);
      } else if (typeof defVal === "boolean" || (defVal !== null && typeof defVal === "object")) {
        attrs1[k] = defVal;
        attrs2[k] = defVal;
      } else {
        const t1 = "__TARNISH_A_" + i + "__";
        const t2 = "__TARNISH_B_" + i + "__";
        attrs1[k] = t1;
        attrs2[k] = t2;
        sentinels1.push([k, t1]);
        sentinels2.push([k, t2]);
      }
    }

    try {
      const p1 = { type: typeObj, attrs: attrs1 };
      const p2 = { type: typeObj, attrs: attrs2 };
      const r1 = isMark ? toDOM(p1, true) : toDOM(p1);
      const r2 = isMark ? toDOM(p2, true) : toDOM(p2);
      const l1 = lowerSpecNode(r1, sentinels1);
      const l2 = lowerSpecNode(r2, sentinels2);
      if (!l1 || !l2) return null;
      if (JSON.stringify(l1) !== JSON.stringify(l2)) return null;
      return l1;
    } catch (_) {
      return null;
    }
  }

  function extractParseRules(rules) {
    if (!Array.isArray(rules)) return { rules: [], complete: true };
    const out = [];
    let complete = true;
    for (const r of rules) {
      if (!r || typeof r !== "object") continue;
      if (typeof r.getAttrs === "function" || typeof r.getContent === "function" || typeof r.contentElement === "function") {
        complete = false;
        continue;
      }
      const copy = {};
      const fields = [
        "tag", "style", "priority", "consuming", "context", "ignore",
        "skip", "closeParent", "preserveWhitespace", "contentElement", "attrs"
      ];
      for (const f of fields) {
        if (r[f] !== undefined) copy[f] = r[f];
      }
      if (copy.tag || copy.style) out.push(copy);
    }
    return { rules: out, complete };
  }

  globalThis.__tarnishIntrospect = function (schema) {
    if (!schema || !schema.nodes || !schema.marks) return null;

    const nodes = {};
    const marks = {};
    const toDomNodes = {};
    const toDomMarks = {};
    const parseDomNodes = {};
    const parseDomMarks = {};
    const unsupportedToDom = [];
    const unsupportedParseDom = [];

    for (const name of Object.keys(schema.nodes)) {
      const nt = schema.nodes[name];
      const spec = nt.spec || {};
      nodes[name] = extractNodeSpec(spec);

      if (typeof spec.toDOM === "function") {
        const lowered = probeToDOM(spec.toDOM, spec.attrs, false, nt);
        if (lowered) {
          toDomNodes[name] = lowered;
        } else {
          unsupportedToDom.push("node:" + name);
        }
      }

      if (spec.parseDOM) {
        const { rules, complete } = extractParseRules(spec.parseDOM);
        if (rules.length > 0) parseDomNodes[name] = rules;
        if (!complete) unsupportedParseDom.push("node:" + name);
      }
    }

    for (const name of Object.keys(schema.marks)) {
      const mt = schema.marks[name];
      const spec = mt.spec || {};
      marks[name] = extractMarkSpec(spec);

      if (typeof spec.toDOM === "function") {
        const lowered = probeToDOM(spec.toDOM, spec.attrs, true, mt);
        if (lowered) {
          toDomMarks[name] = lowered;
        } else {
          unsupportedToDom.push("mark:" + name);
        }
      }

      if (spec.parseDOM) {
        const { rules, complete } = extractParseRules(spec.parseDOM);
        if (rules.length > 0) parseDomMarks[name] = rules;
        if (!complete) unsupportedParseDom.push("mark:" + name);
      }
    }

    return {
      spec: {
        schema: {
          topNode: schema.topNodeType ? schema.topNodeType.name : "doc",
          nodes,
          marks
        },
        toDOM: { nodes: toDomNodes, marks: toDomMarks },
        parseDOM: { nodes: parseDomNodes, marks: parseDomMarks }
      },
      unsupportedToDom,
      unsupportedParseDom
    };
  };
})();
