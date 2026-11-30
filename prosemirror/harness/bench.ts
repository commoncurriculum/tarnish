// npm run bench: tiptap-content's compactAttributes (through getCompactedEditorInput) on
// ../test/fixtures/compaction.json, mean µs per compaction by kind of case, as
// ../bench/compaction.exs groups them.
import { readFileSync } from "node:fs"
import { getCompactedEditorInput } from "./v4-src/card-stack/compaction"

const cases = JSON.parse(readFileSync("../test/fixtures/compaction.json", "utf8"))
const kind = (input: any) => {
  const ups = input.collabUpdates
  const small = (input.proseMirror.json.content ?? []).length < 6
  if (!ups.length) return null
  if (ups.every((u: any) => u.schema.isUntitled) && input.title === null) return small ? "untitled, small" : "untitled, 14 cards"
  if (ups.every((u: any) => !u.schema.isUntitled)) return small ? "titled, small" : "titled, 14 cards"
  return null
}
const groups = new Map<string, any[]>()
for (const { input } of cases) {
  const k = kind(input)
  if (k) groups.set(k, [...(groups.get(k) ?? []), input])
}
for (const k of [...groups.keys()].sort()) {
  const inputs = groups.get(k)!
  const run = () => { for (const input of inputs) getCompactedEditorInput(input, true, () => {}) }
  for (let i = 0; i < 20; i++) run()
  const t = performance.now()
  for (let i = 0; i < 50; i++) run()
  console.log(`${k}: ${inputs.length} cases, ${((performance.now() - t) * 1000 / 50 / inputs.length).toFixed(1)} µs`)
}
