defmodule ProseMirror.TransformTest do
  # tarnish's fixtures/transform.json: prosemirror-transform's own tests, recorded from the
  # real packages (steps applied in order, and the document they make).
  use ExUnit.Case, async: true

  alias ProseMirror.{Doc, Schema}

  @fixture Path.join([__DIR__, "..", "..", "fixtures", "transform.json"])

  # Schema order matters, so read the specs' objects in order.
  defp spec(o), do: %{"nodes" => pairs(o["nodes"]), "marks" => pairs(o["marks"])}
  defp pairs(nil), do: []
  defp pairs(o), do: Enum.map(o.values, fn {k, v} -> [k, plain(v)] end)

  defp plain(%Jason.OrderedObject{values: v}), do: Map.new(v, fn {k, x} -> {k, plain(x)} end)
  defp plain(l) when is_list(l), do: Enum.map(l, &plain/1)
  defp plain(x), do: x

  test "every recorded transform gives ProseMirror's document" do
    data = @fixture |> File.read!() |> Jason.decode!(objects: :ordered_objects)
    schemas = Enum.map(data["schemas"], &Schema.new(spec(&1)))

    for t <- data["tests"] do
      t = plain(t)
      schema = Enum.at(schemas, t["schema"])

      doc =
        Enum.reduce(t["steps"], Doc.from_json(t["start"], schema), fn step, doc ->
          {:ok, doc} = Doc.apply(doc, step, schema)
          doc
        end)

      assert Doc.to_json(doc) == Doc.to_json(Doc.from_json(t["result"], schema))
    end
  end

  test "a step ProseMirror fails is an error" do
    schema =
      Schema.new(%{
        "nodes" => [["doc", %{"content" => "paragraph+"}], ["paragraph", %{"content" => "text*"}], ["text", %{}]]
      })

    doc = Doc.from_json(%{"type" => "doc", "content" => [%{"type" => "paragraph"}]}, schema)
    assert {:error, _} = Doc.apply(doc, %{"stepType" => "replace", "from" => 0, "to" => 2}, schema)

    assert {:error, "Position out of range"} =
             Doc.apply(doc, %{"stepType" => "replace", "from" => 9, "to" => 9}, schema)
  end
end
