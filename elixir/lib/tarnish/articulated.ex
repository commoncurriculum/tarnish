defmodule Tarnish.Articulated do
  @moduledoc """
  Schema-agnostic articulated `IdList`, XML serialization, edit-to-updates generation,
  and atomic update replay in pure Rust.

  Compiled once per ProseMirror version inside `Tarnish.Native`: knows only ProseMirror
  schemas and articulated `IdList`s, never application-specific node types or conventions.
  """

  @native Application.compile_env(:tarnish, :native, Tarnish.Native)
  @compile {:no_warn_undefined, @native}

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

  @spec to_xml_batch(Tarnish.Schema.t(), [{map(), String.t()}], map()) ::
          [{:ok, String.t()} | {:error, String.t()}]
  def to_xml_batch(schema, items, managed_attrs \\ %{})
      when is_reference(schema) and is_list(items) and is_map(managed_attrs) do
    @native.articulated_to_xml_batch(schema, items, managed_attrs)
  end

  @spec updates_from_edit(Tarnish.Schema.t(), map(), String.t(), map(), String.t()) ::
          {:ok, map()} | {:error, String.t()}
  def updates_from_edit(schema, doc_json, articulated_state, edit, bunch_prefix \\ "tarnish")
      when is_reference(schema) and is_map(doc_json) and is_binary(articulated_state) and
             is_map(edit) and is_binary(bunch_prefix) do
    case @native.articulated_updates_from_edit(
           schema,
           doc_json,
           articulated_state,
           edit,
           bunch_prefix
         ) do
      :dirty ->
        @native.articulated_updates_from_edit_dirty(
          schema,
          doc_json,
          articulated_state,
          edit,
          bunch_prefix
        )

      result ->
        result
    end
  end

  @spec updates_from_edit_batch(Tarnish.Schema.t(), [{map(), String.t(), map(), String.t()}]) ::
          [{:ok, map()} | {:error, String.t()}]
  def updates_from_edit_batch(schema, items) when is_reference(schema) and is_list(items) do
    @native.articulated_updates_from_edit_batch(schema, items)
  end

  @spec apply_updates(Tarnish.Schema.t(), map(), String.t(), [map()], keyword()) ::
          {:ok, map()} | {:error, String.t()}
  def apply_updates(schema, doc_json, articulated_state, updates, opts \\ [])
      when is_reference(schema) and is_map(doc_json) and is_binary(articulated_state) and
             is_list(updates) do
    require_anchor = Keyword.get(opts, :require_anchor, true)

    case @native.articulated_apply_updates(
           schema,
           doc_json,
           articulated_state,
           updates,
           require_anchor
         ) do
      :dirty ->
        @native.articulated_apply_updates_dirty(
          schema,
          doc_json,
          articulated_state,
          updates,
          require_anchor
        )

      result ->
        result
    end
  end

  @spec apply_updates_batch(Tarnish.Schema.t(), [{map(), String.t(), [map()]}], keyword()) ::
          [{:ok, map()} | {:error, String.t()}]
  def apply_updates_batch(schema, items, opts \\ [])
      when is_reference(schema) and is_list(items) do
    require_anchor = Keyword.get(opts, :require_anchor, true)
    @native.articulated_apply_updates_batch(schema, items, require_anchor)
  end

  @spec apply_updates_with_html(Tarnish.Html.t(), map(), String.t(), [map()], keyword()) ::
          {:ok, map()} | {:error, String.t()}
  def apply_updates_with_html(
        %Tarnish.Html{ref: html_ref},
        doc_json,
        articulated_state,
        updates,
        opts \\ []
      )
      when is_map(doc_json) and is_binary(articulated_state) and is_list(updates) do
    require_anchor = Keyword.get(opts, :require_anchor, true)

    @native.articulated_apply_updates_with_html(
      html_ref,
      doc_json,
      articulated_state,
      updates,
      require_anchor
    )
  end

  @spec apply_updates_with_html_batch(Tarnish.Html.t(), [{map(), String.t(), [map()]}], keyword()) ::
          [{:ok, map()} | {:error, String.t()}]
  def apply_updates_with_html_batch(%Tarnish.Html{ref: html_ref}, items, opts \\ [])
      when is_list(items) do
    require_anchor = Keyword.get(opts, :require_anchor, true)
    @native.articulated_apply_updates_with_html_batch(html_ref, items, require_anchor)
  end
end
