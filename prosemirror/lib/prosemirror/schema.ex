defmodule ProseMirror.Schema do
  @moduledoc """
  A ProseMirror schema, built from its spec as JSON data.

  The spec is `%{"nodes" => [[name, node_spec], ...], "marks" => [[name, mark_spec], ...]}`:
  pairs in schema order, because ProseMirror's order decides mark ranks and which type a
  content group picks first. Each spec holds the fields ProseMirror reads (`content`, `group`,
  `inline`, `atom`, `marks`, `excludes`, `attrs`). An attr spec is `%{"default" => value}`,
  `%{"hasDefault" => true}` for a default of `undefined`, or `%{}` for a required attr.
  """

  alias ProseMirror.Schema.ContentExpr

  # `top` is internal: the Doc whose cached sizes a step may use (ProseMirror.Doc.apply/3).
  defstruct nodes: %{}, marks: %{}, top: nil

  @type t :: %__MODULE__{}

  @spec new(map) :: t
  def new(%{"nodes" => nodes} = spec) do
    nodes = pairs(nodes)
    marks = pairs(spec["marks"] || [])
    groups = fn s -> String.split(s["group"] || "", " ", trim: true) end
    inline_names = for {n, s} <- nodes, n == "text" or s["inline"] == true, do: n
    inline_groups = for {n, s} <- nodes, n in inline_names, g <- groups.(s), do: g
    node_groups = Enum.map(nodes, fn {n, s} -> {n, groups.(s)} end)

    node_types =
      Map.new(nodes, fn {name, s} ->
        content = s["content"] || ""
        words = Regex.scan(~r/\w+/, content) |> List.flatten()
        inline_content = Enum.any?(words, &(&1 in inline_names or &1 in inline_groups))
        leaf = content == ""

        mark_set =
          case s["marks"] do
            nil -> if inline_content, do: :all, else: []
            "_" -> :all
            "" -> []
            m -> resolve_marks(String.split(m, " ", trim: true), marks)
          end

        {name,
         %{
           match: ContentExpr.compile(content, node_groups),
           leaf: leaf,
           atom: leaf or s["atom"] == true,
           inline: name in inline_names,
           defaults: defaults(s["attrs"]),
           required: required(s["attrs"]),
           attr_names: attr_names(s["attrs"]),
           mark_set: mark_set
         }}
      end)

    mark_types =
      marks
      |> Enum.with_index()
      |> Map.new(fn {{name, s}, rank} ->
        excludes =
          case s["excludes"] do
            nil -> [name]
            "_" -> :all
            "" -> []
            e -> resolve_marks(String.split(e, " ", trim: true), marks)
          end

        {name, %{rank: rank, excludes: excludes, defaults: defaults(s["attrs"]), attr_names: attr_names(s["attrs"])}}
      end)

    %__MODULE__{nodes: node_types, marks: mark_types}
  end

  defp pairs(list) when is_list(list), do: Enum.map(list, fn [n, s] -> {n, s} end)

  defp resolve_marks(words, marks) do
    Enum.flat_map(words, fn w ->
      for {n, s} <- marks, n == w or w in String.split(s["group"] || "", " ", trim: true), do: n
    end)
  end

  defp attr_names(nil), do: []
  defp attr_names(attrs), do: Enum.map(attrs, fn {k, _} -> k end)

  defp defaults(nil), do: %{}
  defp defaults(attrs), do: for({k, v} <- attrs, Map.has_key?(v || %{}, "default"), into: %{}, do: {k, v["default"]})

  defp required(nil), do: []

  defp required(attrs),
    do:
      for({k, v} <- attrs, not Map.has_key?(v || %{}, "default") and not Map.get(v || %{}, "hasDefault", false), do: k)
end
