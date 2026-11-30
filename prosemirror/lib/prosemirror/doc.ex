defmodule ProseMirror.Doc do
  @moduledoc """
  A ProseMirror document for applying steps to: its JSON as string-keyed maps, kept with the
  sizes of its top-level children so a step does not re-measure the whole document.

      schema = ProseMirror.Schema.new(spec)
      doc = ProseMirror.Doc.from_json(json, schema)
      {:ok, doc} = ProseMirror.Doc.apply(doc, step_json, schema)
      ProseMirror.Doc.to_json(doc)

  `apply/3` takes a step as ProseMirror's `Step.toJSON` writes it and fails where ProseMirror's
  `Step.apply` fails. `to_json/1` returns what ProseMirror's `Node.toJSON` would.
  """

  alias ProseMirror.Transform

  defstruct [:root, :sizes, :size]

  @type t :: %__MODULE__{root: map, sizes: tuple, size: non_neg_integer}

  @doc "ProseMirror's `Node.fromJSON`. Raises ArgumentError where it throws."
  @spec from_json(map, ProseMirror.Schema.t()) :: t
  def from_json(json, schema), do: json |> Transform.norm_node(schema) |> Transform.keep(schema)

  @spec to_json(t) :: map
  def to_json(%__MODULE__{root: root}), do: Transform.strip(root)

  @doc "ProseMirror's `Step.fromJSON(...).apply(doc)`: `{:ok, doc}` or `{:error, message}`."
  @spec apply(t, map, ProseMirror.Schema.t()) :: {:ok, t} | {:error, String.t()}
  def apply(%__MODULE__{} = doc, step, schema), do: Transform.apply_doc(doc, step, schema)
end
