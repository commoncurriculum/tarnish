# prosemirror

ProseMirror steps, and v4's collab updates, applied to ProseMirror JSON in pure Elixir. No NIF and
no Node: documents stay the string-keyed maps the app already holds.

```elixir
# Steps, as ProseMirror's Step.toJSON writes them
schema = ProseMirror.Schema.new(spec)
doc = ProseMirror.Doc.from_json(json, schema)
{:ok, doc} = ProseMirror.Doc.apply(doc, step, schema)   # {:error, message} where ProseMirror fails
ProseMirror.Doc.to_json(doc)                             # what ProseMirror's toJSON writes

# v4's CardStack compaction: the collabUpdates applied to title, titleMeta and proseMirror
%{"title" => _, "titleMeta" => _, "proseMirror" => _} =
  ProseMirror.CardStack.compact(card_stack_attributes, fn message -> Logger.warning(message) end)
```

`ProseMirror.Collab.apply_updates/5` applies CollabUpdates to any document and its character ids
(`ProseMirror.IdList`, a port of [articulated](https://github.com/mweidner037/articulated)'s
IdList). `ProseMirror.CardStack` is v4's use of it, with v4's two schemas in
`priv/card_stack_schemas.json`.

The library does not convert Markdown or HTML, so it does not write the legacy `cards` HTML
or `extracted` that v4's bridge returns with a compaction.

## How we know it matches

- `test/transform_test.exs` replays prosemirror-transform's own tests, recorded from the real
  packages in `../fixtures/transform.json`.
- `test/card_stack_test.exs` replays `test/fixtures/compaction.json`: several clients edit one
  CardStack at once (typing, deleting, splitting, joining, marks, attrs, block types, pastes,
  undo), and v4's tiptap-content compacts their collabUpdates. Every result, ids included, must
  be the same. `harness/record.ts` records it from a v4 checkout:
  `cd harness && npm ci && V4=<path to v4> npm run record`.

## Speed

`mix run bench/compaction.exs` against `npm run bench` in `harness/` (tiptap-content's own
compaction in Node, same machine, same cases), mean µs per compaction:

| case | Elixir | Node |
| --- | --- | --- |
| titled lesson, 2 cards | 102–107 | 103–147 |
| untitled lesson, 2 cards | 104–156 | 126–152 |
| titled lesson, 14 cards | 200–255 | 220–270 |

Ranges are three runs each; the two are about even. Called from the app, the Elixir version
also skips the bridge's round trip to Node.
