defmodule ProseMirror.Collab do
  @moduledoc """
  Applies v4's CollabUpdates (tiptap-content's `collab/updates.ts` and `collab/replace-range.ts`)
  to a document and its character ids, with the same results as `applyCollabUpdates`.

  A CollabUpdate names its positions by character id (see `ProseMirror.IdList`), so it applies
  to whatever the document has become since it was made. An update whose ids are unknown, or
  whose slice does not read, is skipped whole, ids and all, and reported to `on_error`; one
  whose step fails still records its new ids, as deleted.
  """

  alias ProseMirror.{Doc, IdList, Transform}

  @doc """
  Applies `updates` (CollabUpdates as JSON maps) in order. Returns `{doc, ids}`.

  `on_error` gets a message for each skipped update, and for each update after which the ids
  no longer match the document's size, as the editor's `onCharacterIdsError` does.
  """
  @spec apply_updates([map], Doc.t(), IdList.t(), ProseMirror.Schema.t(), (String.t() -> any)) :: {Doc.t(), IdList.t()}
  def apply_updates(updates, %Doc{} = doc, ids, schema, on_error \\ fn _ -> :ok end) do
    Enum.reduce(updates, {doc, ids}, fn update, {doc, ids} ->
      try do
        {doc2, ids2} = apply_one(update, doc, ids, schema)
        if IdList.length(ids2) != doc2.size, do: on_error.("IdList does not match the doc's length after CollabUpdate")
        {doc2, ids2}
      rescue
        e ->
          on_error.(Exception.message(e))
          {doc, ids}
      end
    end)
  end

  # tr.maybeStep: {applied?, doc}.
  defp maybe_step(doc, step, sc) do
    case Doc.apply(doc, step, sc) do
      {:ok, d} -> {true, d}
      {:error, _} -> {false, doc}
    end
  end

  defp slice_size(slice_json, sc) do
    {content, os, oe} = Transform.read_slice(slice_json, sc)
    Transform.content_size(content, sc) - os - oe
  end

  defp apply_one(%{"type" => "replace", "range" => range} = u, doc, ids, sc) do
    {from, to} = find_range(range, :forwards, ids)
    size = slice_size(u["slice"], sc)

    {ok, doc} =
      if not stale_title?(u, doc) and can_replace_range?(range, from, to, size, ids),
        do:
          maybe_step(
            doc,
            %{
              "stepType" => "replace",
              "from" => from,
              "to" => to,
              "slice" => u["slice"],
              "structure" => u["structure"]
            },
            sc
          ),
        else: {false, doc}

    {doc, apply_replace_range(range, from, to, size, :forwards, ok, ids)}
  end

  defp apply_one(
         %{"type" => "replaceAround", "leftRange" => left, "rightRange" => right, "insert" => ins} = u,
         doc,
         ids,
         sc
       ) do
    {gap_to, to} = find_range(right, :backwards, ids)
    {from, gap_from} = find_range(left, :forwards, ids)
    size = slice_size(u["slice"], sc)

    {ok, doc} =
      if not stale_title?(u, doc) and can_replace_range?(right, gap_to, to, size - ins, ids) and
           can_replace_range?(left, from, gap_from, ins, ids),
         do:
           maybe_step(
             doc,
             %{
               "stepType" => "replaceAround",
               "from" => from,
               "to" => to,
               "gapFrom" => gap_from,
               "gapTo" => gap_to,
               "slice" => u["slice"],
               "insert" => ins,
               "structure" => u["structure"]
             },
             sc
           ),
         else: {false, doc}

    ids = apply_replace_range(right, gap_to, to, size - ins, :backwards, ok, ids)
    {doc, apply_replace_range(left, from, gap_from, ins, :forwards, ok, ids)}
  end

  defp apply_one(%{"type" => "changeMark"} = u, doc, ids, sc) do
    Transform.norm_mark(u["mark"], sc)
    from = IdList.index_of(ids, id(u["fromId"]), :right)
    to = if u["toId"] == nil, do: IdList.length(ids), else: IdList.index_of(ids, id(u["toId"]), :right)

    if from < to do
      t = if u["isAdd"], do: "addMark", else: "removeMark"
      {_, doc} = maybe_step(doc, %{"stepType" => t, "from" => from, "to" => to, "mark" => u["mark"]}, sc)
      {doc, ids}
    else
      {doc, ids}
    end
  end

  defp apply_one(%{"type" => "changeNodeMark"} = u, doc, ids, sc) do
    case IdList.index_of(ids, id(u["elementId"])) do
      -1 ->
        {doc, ids}

      pos ->
        Transform.norm_mark(u["mark"], sc)
        t = if u["isAdd"], do: "addNodeMark", else: "removeNodeMark"
        {_, doc} = maybe_step(doc, %{"stepType" => t, "pos" => pos, "mark" => u["mark"]}, sc)
        {doc, ids}
    end
  end

  defp apply_one(%{"type" => "nodeAttr"} = u, doc, ids, sc) do
    case IdList.index_of(ids, id(u["elementId"])) do
      -1 ->
        {doc, ids}

      pos ->
        {_, doc} =
          maybe_step(doc, %{"stepType" => "attr", "pos" => pos, "attr" => u["attr"], "value" => u["value"]}, sc)

        {doc, ids}
    end
  end

  defp apply_one(%{"type" => "docAttr", "step" => step}, doc, ids, sc) do
    {_, doc} = maybe_step(doc, step, sc)
    {doc, ids}
  end

  defp apply_one(_unknown, doc, ids, _sc), do: {doc, ids}

  defp id(nil), do: nil
  defp id(%{"bunchId" => b, "counter" => c}), do: {b, c}

  # isStaleTitleEdit. A JSON null is not JS undefined, so it is compared too.
  defp stale_title?(%{"titleBlindSetVersion" => v}, doc), do: v != title_version(doc.root)
  defp stale_title?(_, _), do: false

  defp title_version(%{"content" => [%{"type" => "lessonTitle"} = t | _]}), do: t["attrs"]["blindSetVersion"] || 0
  defp title_version(_), do: :undefined

  # ---------------------------------------------------------------- replace-range.ts

  defp find_range(%{"type" => "insert", "anchorId" => a}, :forwards, ids) do
    pos = if a == nil, do: 0, else: IdList.index_of(ids, id(a), :left) + 1
    {pos, pos}
  end

  defp find_range(%{"type" => "insert", "anchorId" => a}, :backwards, ids) do
    pos = if a == nil, do: IdList.length(ids), else: IdList.index_of(ids, id(a), :right)
    {pos, pos}
  end

  defp find_range(%{"type" => "undelete", "ids" => saved}, _mode, ids) do
    pos = IdList.index_of(ids, saved |> IdList.load() |> IdList.at(0), :right)
    {pos, pos}
  end

  defp find_range(%{"anchorId" => a} = r, mode, ids) do
    head = r["headInclId"] || a
    {first, last} = if mode == :forwards, do: {a, head}, else: {head, a}
    {IdList.index_of(ids, id(first), :right), IdList.index_of(ids, id(last), :left) + 1}
  end

  defp can_replace_range?(%{"type" => t, "ids" => saved}, from, to, size, ids) when t in ["undelete", "unreplace"] do
    vals = saved |> IdList.load() |> IdList.values()

    length(vals) == size and
      Enum.all?(vals, fn v ->
        not IdList.has?(ids, v) and (fn gap -> gap >= from and gap <= to end).(IdList.index_of(ids, v, :right))
      end)
  end

  defp can_replace_range?(_range, _from, _to, _size, _ids), do: true

  defp apply_replace_range(range, from, to, size, mode, ok, ids) do
    ids = if ok, do: IdList.delete_range(ids, from, to), else: ids

    case range["type"] do
      t when t in ["insert", "replace"] ->
        rel = id(if t == "insert", do: range["anchorId"], else: range["headInclId"])
        new = id(range["newId"])

        ids =
          if mode == :forwards,
            do: IdList.insert_after(ids, rel, new, size),
            else: IdList.insert_before(ids, rel, new, size)

        if ok, do: ids, else: IdList.delete(ids, new, size)

      t when t in ["undelete", "unreplace"] ->
        if ok,
          do: range["ids"] |> IdList.load() |> IdList.values() |> Enum.reduce(ids, &IdList.undelete(&2, &1)),
          else: ids

      _ ->
        ids
    end
  end
end
