// Records what v4's own tiptap-content code does, for the Elixir tests: random concurrent edits
// by several clients become CollabUpdates, which tiptap-content's compaction applies. Writes
// ../priv/card_stack_schemas.json (v4's two CardStack schemas) and
// ../test/fixtures/compaction.json ([{input attrs, expected compacted attrs}]).
// Run with `V4=<path to a v4 checkout> npm run record`.
import { writeFileSync } from "node:fs"
import { parseHTML } from "linkedom"
import { Transform, canSplit, canJoin, findWrapping, liftTarget } from "@tiptap/pm/transform"
import { ElementIdGenerator } from "articulated"
import { cardStackCombinedSchema, cardStackProseMirrorSchema } from "./v4-src/content-extensions"
import { getCompactedEditorInput, getCompactedProseMirrorEtc } from "./v4-src/card-stack/compaction"
import { generateCollabUpdates, type CollabUpdate } from "./v4-src/collab/updates"
import { initialIdList, saveArticulatedState, nextBunchId } from "./v4-src/collab/id-list-utils"
import { initialTitleMeta } from "./v4-src/collab/title-meta"

const { document } = parseHTML("<!doctype html><html><body></body></html>")
let seed = 11
const rnd = () => ((seed = (seed * 1103515245 + 12345) % 2147483648) / 2147483648)
const pick = <T>(a: T[]): T => a[Math.floor(rnd() * a.length)]

// The schema spec fields ProseMirror's model reads, as JSON. A default of undefined is
// {hasDefault: true}; a required attr is {}.
const KEEP = ["content", "group", "inline", "atom", "marks", "excludes"]
const specOf = (schema: any) => {
  const attrs = (a: any) =>
    a && Object.fromEntries(Object.entries(a).map(([k, v]: [string, any]) =>
      [k, "default" in v ? (v.default === undefined ? { hasDefault: true } : { default: v.default }) : {}]))
  const pick = (spec: any) => ({ ...Object.fromEntries(KEEP.filter((k) => spec[k] !== undefined).map((k) => [k, spec[k]])), attrs: attrs(spec.attrs) })
  const nodes: any[] = [], marks: any[] = []
  schema.spec.nodes.forEach((name: string, spec: any) => nodes.push([name, pick(spec)]))
  schema.spec.marks.forEach((name: string, spec: any) => marks.push([name, pick(spec)]))
  return JSON.parse(JSON.stringify({ nodes, marks }))
}

const C = cardStackProseMirrorSchema()
const text = (t: string) => ({ type: "text", text: t })
let big = 0 // extra 8-block cards, for lesson-sized stories
const startJSON = () => ({
  type: "doc",
  content: [...Array.from({ length: big }, (_, i) => ({ type: "titledCard", attrs: { id: `b${i}` }, content: [
    { type: "cardTitle", content: [text(`Part ${i}`)] },
    ...Array.from({ length: 6 }, (_, j) => ({ type: "paragraph", content: [text(`Paragraph ${j} of part ${i}: students discuss the reading with a partner and write down two questions.`)] })),
    { type: "flatListItemUnordered", content: [text("Check for understanding")] },
  ] })),
    { type: "titledCard", attrs: { id: "c1" }, content: [
      { type: "cardTitle", content: [text("Warm up")] },
      { type: "paragraph", content: [text("Students work in pairs to solve "), { ...text("three problems"), marks: [{ type: "bold" }] }, text(".")] },
      { type: "flatListItemUnordered", content: [text("Problem one")] },
      { type: "flatListItemUnordered", content: [text("Problem two é中")] },
    ] },
    { type: "untitledCard", attrs: { id: "c2" }, content: [
      { type: "paragraph", content: [text("Exit ticket: write one sentence.")] },
      { type: "heading", attrs: { level: 3 }, content: [text("Notes")] },
      { type: "paragraph" },
    ] },
  ],
})

function freshAttrs(titled: boolean) {
  const doc = C.nodeFromJSON(startJSON())
  const title = titled ? pick(["Lesson 4", "Fractions", ""]) : null
  return {
    title,
    titleMeta: initialTitleMeta(title),
    proseMirror: { json: doc.toJSON(), articulatedState: saveArticulatedState(initialIdList(doc)) },
    collabUpdates: [] as CollabUpdate[],
  }
}

// One random local edit by a client on `attrs` (compacted with its pending updates).
function clientEdit(attrs: any, isUntitled: boolean, idGen: ElementIdGenerator): { updates: CollabUpdate[]; undo: CollabUpdate[] } {
  const schema = isUntitled ? C : cardStackCombinedSchema()
  const { content, idList } = getCompactedEditorInput(attrs, isUntitled, () => {})
  const doc = schema.nodeFromJSON(content)
  const tr = new Transform(doc)
  for (let k = 0; k < 1 + Math.floor(rnd() * 3); k++) {
    const d = tr.doc, sz = d.content.size
    const a = Math.floor(rnd() * sz), b = Math.min(sz, a + Math.floor(rnd() * 12))
    const op = pick(["type", "type", "type", "type", "delete", "delete", "split", "join", "mark", "unmark", "attr", "wrap", "lift", "paste", "nodeTitle"])
    try {
      const $a = d.resolve(a)
      if (op === "type") { if ($a.parent.inlineContent) tr.insertText(pick(["x", "ab", " the ", "é", "中文"]), a) }
      else if (op === "delete") tr.delete(a, b)
      else if (op === "split") { if (canSplit(d, a)) tr.split(a) }
      else if (op === "join") { if (canJoin(d, a)) tr.join(a) }
      else if (op === "mark") tr.addMark(a, b, schema.marks[pick(["bold", "italic", "underline", "highlight"])].create())
      else if (op === "unmark") tr.removeMark(a, b, schema.marks[pick(["bold", "italic"])])
      else if (op === "attr") {
        const n = d.nodeAt(a)
        if (n && n.type.name === "titledCard") tr.setNodeAttribute(a, "isPublic", rnd() < 0.5)
        else if (n && n.type.name === "cardTitle") tr.setNodeAttribute(a, "color", pick(["red", "blue"]))
        else if (n && n.type.name === "heading") tr.setNodeAttribute(a, "level", pick([3, 4]))
      } else if (op === "wrap" || op === "lift") {
        const range = d.resolve(a).blockRange(d.resolve(b))
        if (range && op === "lift") { const t = liftTarget(range); if (t != null) tr.lift(range, t) }
        if (range && op === "wrap") tr.setBlockType(range.start, range.end, schema.nodes[pick(["flatListItemUnordered", "paragraph", "heading"])], { level: 3 })
      } else if (op === "paste") tr.replaceRange(a, b, d.slice(Math.max(0, a - 30), a))
      else if (op === "nodeTitle" && !isUntitled) tr.insertText("T", 1)
    } catch { /* skip */ }
  }
  if (tr.steps.length === 0) return { updates: [], undo: [] }
  const [, updates, undo] = generateCollabUpdates(tr, idList, idGen, { isUntitled })
  return { updates, undo }
}

const cases: any[] = []
const errors: string[] = []
for (let story = 0; story < 32; story++) {
  big = story < 30 ? 0 : 12
  const titled = rnd() < 0.7
  let attrs: any = freshAttrs(titled)
  for (let round = 0; round < 6; round++) {
    // 2-3 clients edit the same base concurrently; their updates land in order on the server.
    const log: CollabUpdate[] = []
    for (let c = 0; c < 1 + Math.floor(rnd() * 3); c++) {
      const isUntitled = titled ? rnd() < 0.1 : true
      const idGen = new ElementIdGenerator(nextBunchId)
      let local = { ...attrs, collabUpdates: [...attrs.collabUpdates] }
      const mine: CollabUpdate[] = []
      for (let e = 0; e < 1 + Math.floor(rnd() * 4); e++) {
        const { updates, undo } = clientEdit(local, isUntitled, idGen)
        mine.push(...updates)
        local = { ...local, collabUpdates: [...local.collabUpdates, ...updates] }
        if (undo.length && rnd() < 0.2) { mine.push(...undo); local = { ...local, collabUpdates: [...local.collabUpdates, ...undo] } }
      }
      log.push(...mine)
    }
    const input = { ...attrs, collabUpdates: [...attrs.collabUpdates, ...log] }
    const out = getCompactedProseMirrorEtc(input, (e) => errors.push(e.message), document as any)
    cases.push({ input, expected: { title: out.title, titleMeta: out.titleMeta, proseMirror: out.proseMirror } })
    attrs = { title: out.title, titleMeta: out.titleMeta, proseMirror: out.proseMirror, collabUpdates: [] }
  }
}
writeFileSync("../priv/card_stack_schemas.json", JSON.stringify({ combined: specOf(cardStackCombinedSchema()), untitled: specOf(C) }, null, 1) + "\n")
writeFileSync("../test/fixtures/compaction.json", JSON.stringify(cases))
const nUpd = cases.reduce((n, c) => n + c.input.collabUpdates.length, 0)
console.log(`${cases.length} compactions, ${nUpd} collab updates, ${errors.length} CharacterIdsErrors`)
