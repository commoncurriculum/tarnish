defmodule ProseMirror.CardStack do
  @moduledoc """
  v4's CardStack compaction (tiptap-content's `card-stack/compaction.ts`, `compactAttributes`):
  applies a unified CardStack's `collabUpdates` to its `title`, `titleMeta` and `proseMirror`.

  The two schemas are v4's, recorded from tiptap-content into `priv/card_stack_schemas.json`
  by `harness/record.ts`: `combined` (a `lessonTitle` then the cards) for updates made in a
  titled lesson's editor, `untitled` (the cards alone) for the others. Updates apply in runs
  of the same schema, as compaction.ts does.
  """

  alias ProseMirror.{Collab, Doc, IdList, Schema, Transform}

  @schemas_path Path.join([__DIR__, "..", "..", "priv", "card_stack_schemas.json"])
  @external_resource @schemas_path
  @schemas @schemas_path
           |> File.read!()
           |> Jason.decode!()
           |> then(&%{combined: Schema.new(&1["combined"]), untitled: Schema.new(&1["untitled"])})

  @doc "v4's CardStack schemas, `%{combined: schema, untitled: schema}`."
  def schemas, do: @schemas

  @doc """
  Compacts `attrs` (the CardStack's attributes, string keys as stored). Returns
  `%{"title", "titleMeta", "proseMirror"}` with the collabUpdates applied, exactly as
  compaction.ts writes them. `on_error` gets the message of each CharacterIdsError.
  """
  @spec compact(map, (String.t() -> any)) :: map
  def compact(attrs, on_error \\ fn _ -> :ok end) do
    state = %{
      "title" => attrs["title"],
      "titleMeta" => attrs["titleMeta"],
      "proseMirror" => prose_mirror(attrs, on_error)
    }

    (attrs["collabUpdates"] || [])
    |> Enum.chunk_by(& &1["schema"]["isUntitled"])
    |> Enum.reduce(state, fn [first | _] = group, state ->
      untitled = first["schema"]["isUntitled"]
      schema = if untitled, do: @schemas.untitled, else: @schemas.combined
      {content, ids} = editor_input(state, untitled, on_error)
      {doc, ids} = Collab.apply_updates(group, Doc.from_json(content, schema), ids, schema, on_error)
      from_editor_input(state, Doc.to_json(doc), ids, untitled)
    end)
  end

  defp prose_mirror(attrs, on_error) do
    pm = attrs["proseMirror"] || %{"json" => %{"type" => "doc"}, "articulatedState" => save(IdList.new())}

    if pm["articulatedState"] do
      pm
    else
      on_error.("proseMirror.articulatedState is missing")
      size = pm["json"] |> Transform.norm_node(@schemas.untitled) |> Transform.node_size(@schemas.untitled)
      Map.put(pm, "articulatedState", save(IdList.insert_after(IdList.new(), nil, {new_bunch_id(), 0}, size - 2)))
    end
  end

  defp load(state), do: state |> Jason.decode!() |> IdList.load_compact()
  defp save(ids), do: Jason.encode!(IdList.save_compact(ids))

  defp editor_input(%{"proseMirror" => pm}, true, _on_error), do: {pm["json"], load(pm["articulatedState"])}

  defp editor_input(%{"title" => title, "titleMeta" => meta, "proseMirror" => pm}, false, on_error) do
    if meta == nil and title != nil, do: on_error.("titleMeta is null for titled lesson")
    meta = meta || initial_title_meta(title || "")

    title_node =
      %{"type" => "lessonTitle", "attrs" => %{"blindSetVersion" => meta["blindSetVersion"]}}
      |> then(&if title in [nil, ""], do: &1, else: Map.put(&1, "content", [%{"type" => "text", "text" => title}]))

    content = %{"type" => "doc", "content" => [title_node | pm["json"]["content"] || []]}
    {content, IdList.concat(load(meta["articulatedState"]), load(pm["articulatedState"]))}
  end

  # initialTitleMeta: fresh ids, so different on every call, as in tiptap-content.
  defp initial_title_meta(title) do
    ids = IdList.insert_after(IdList.new(), nil, {new_bunch_id(), 0}, Transform.utf16_len(title) + 2)
    %{"articulatedState" => save(ids), "blindSetVersion" => nil}
  end

  # nextBunchId's form: a random client id, a dot, a counter in base 36.
  defp new_bunch_id do
    alphabet = ~c"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz"
    for(_ <- 1..10, into: "", do: <<Enum.random(alphabet)>>) <> ".0"
  end

  defp from_editor_input(prev, json, ids, true),
    do: Map.put(prev, "proseMirror", %{"json" => json, "articulatedState" => save(ids)})

  defp from_editor_input(prev, json, ids, false) do
    # lessonTitle holds unmarked text, so at most one text node.
    [title_node | cards] = json["content"]
    title = get_in(title_node, ["content", Access.at(0), "text"]) || ""
    last = IdList.at(ids, Transform.utf16_len(title) + 2 - 1)
    {title_ids, card_ids} = IdList.split_save_compact(ids, last)

    %{
      prev
      | "title" => title,
        "titleMeta" => %{
          "articulatedState" => Jason.encode!(title_ids),
          "blindSetVersion" => title_node["attrs"]["blindSetVersion"]
        },
        "proseMirror" => %{
          "json" => %{"type" => "doc", "content" => cards},
          "articulatedState" => Jason.encode!(card_ids)
        }
    }
  end
end
