defmodule Tarnish.Articulated do
  @moduledoc """
  Schema-agnostic articulated `IdList` and XML serialization in pure Rust.

  Compiled once per ProseMirror version inside `Tarnish.Native`: knows only ProseMirror
  schemas and articulated `IdList`s, never application-specific node types or conventions.
  """

  @native Application.compile_env(:tarnish, :native, Tarnish.Native)
  @compile {:no_warn_undefined, @native}

  @doc """
  Serializes a ProseMirror JSON document and its compact `articulatedState` JSON string to XML.

  `managed_attrs` is an optional map of `%{"nodeTypeName" => ["attr1", ...]}` listing host-managed
  block attributes to omit from XML.
  """
  @spec to_xml(Tarnish.Schema.t(), map(), String.t(), map()) ::
          {:ok, String.t()} | {:error, String.t()}
  def to_xml(schema, doc_json, articulated_state, managed_attrs \\ %{})
      when is_reference(schema) and is_map(doc_json) and is_binary(articulated_state) and
             is_map(managed_attrs) do
    case @native.articulated_to_xml(schema, doc_json, articulated_state, managed_attrs) do
      :dirty ->
        @native.articulated_to_xml_dirty(schema, doc_json, articulated_state, managed_attrs)

      result ->
        result
    end
  end

  @doc "Serializes a batch of `{doc_json, articulated_state}` pairs in parallel across Rust threads."
  @spec to_xml_batch(Tarnish.Schema.t(), [{map(), String.t()}], map()) ::
          [{:ok, String.t()} | {:error, String.t()}]
  def to_xml_batch(schema, items, managed_attrs \\ %{})
      when is_reference(schema) and is_list(items) and is_map(managed_attrs) do
    @native.articulated_to_xml_batch(schema, items, managed_attrs)
  end
end
