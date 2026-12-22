defmodule Tarnish.Articulated do
  @moduledoc """
  Schema-agnostic articulated `IdList`, XML serialization, edit-to-updates generation,
  atomic update replay, and opaque document handles in pure Rust.

  Compiled once per ProseMirror version inside `Tarnish.Native`: knows only ProseMirror
  schemas and articulated `IdList`s, never application-specific node types or conventions.
  Every document input accepts either a decoded Elixir map or a raw JSON binary string.
  """

  @native Application.compile_env(:tarnish, :native, Tarnish.Native)
  @compile {:no_warn_undefined, @native}

  @type doc_input :: map() | String.t()
  @type handle :: reference()

  # -- Opaque handle pipeline (light-first; falls back to DirtyCpu for large docs) --

  @spec open(Tarnish.Schema.t(), doc_input(), String.t()) ::
          {:ok, handle()} | {:error, String.t()}
  def open(schema, doc_json, articulated_state)
      when is_reference(schema) and (is_map(doc_json) or is_binary(doc_json)) and
             is_binary(articulated_state) do
    case @native.articulated_open(schema, doc_json, articulated_state) do
      :dirty -> @native.articulated_open_dirty(schema, doc_json, articulated_state)
      result -> result
    end
  end

  @spec doc_to_xml(handle(), map()) :: {:ok, String.t()} | {:error, String.t()}
  def doc_to_xml(handle, managed_attrs \\ %{})
      when is_reference(handle) and is_map(managed_attrs) do
    case @native.articulated_doc_to_xml(handle, managed_attrs) do
      :dirty -> @native.articulated_doc_to_xml_dirty(handle, managed_attrs)
      result -> result
    end
  end

  @spec doc_updates_from_edit(handle(), map() | String.t(), String.t()) ::
          {:ok, map()} | {:error, String.t()}
  def doc_updates_from_edit(handle, edit, bunch_prefix \\ "tarnish")
      when is_reference(handle) and (is_map(edit) or is_binary(edit)) and is_binary(bunch_prefix) do
    case @native.articulated_doc_updates_from_edit(handle, edit, bunch_prefix) do
      :dirty -> @native.articulated_doc_updates_from_edit_dirty(handle, edit, bunch_prefix)
      result -> result
    end
  end

  @spec doc_apply_updates(handle(), [map()] | String.t(), keyword()) ::
          {:ok, handle()} | {:conflict, String.t()} | {:error, String.t()}
  def doc_apply_updates(handle, updates, opts \\ [])
      when is_reference(handle) and (is_list(updates) or is_binary(updates)) do
    require_anchor = Keyword.get(opts, :require_anchor, true)

    case @native.articulated_doc_apply_updates(handle, updates, require_anchor) do
      :dirty -> @native.articulated_doc_apply_updates_dirty(handle, updates, require_anchor)
      result -> result
    end
  end

  @spec doc_to_html(Tarnish.Html.t(), handle()) :: {:ok, String.t()} | {:error, String.t()}
  def doc_to_html(%Tarnish.Html{ref: html_ref}, handle) when is_reference(handle) do
    case @native.articulated_doc_to_html(html_ref, handle) do
      :dirty -> @native.articulated_doc_to_html_dirty(html_ref, handle)
      result -> result
    end
  end

  @spec doc_children_to_html(Tarnish.Html.t(), handle(), %{optional(String.t()) => non_neg_integer()}) ::
          {:ok, [String.t() | nil]} | {:error, String.t()}
  def doc_children_to_html(%Tarnish.Html{ref: html_ref}, handle, skip_first \\ %{})
      when is_reference(handle) and is_map(skip_first) do
    case @native.articulated_doc_children_to_html(html_ref, handle, skip_first) do
      :dirty -> @native.articulated_doc_children_to_html_dirty(html_ref, handle, skip_first)
      result -> result
    end
  end

  @spec doc_dump(handle(), keyword()) :: {map() | String.t(), String.t()}
  def doc_dump(handle, opts \\ []) when is_reference(handle) do
    raw_json = Keyword.get(opts, :raw_json, false)

    case @native.articulated_doc_dump(handle, raw_json) do
      :dirty -> @native.articulated_doc_dump_dirty(handle, raw_json)
      result -> result
    end
  end

  # -- Stateless API (accepts decoded Elixir maps or raw JSON binary strings) --

  @spec to_xml(Tarnish.Schema.t(), doc_input(), String.t(), map()) ::
          {:ok, String.t()} | {:error, String.t()}
  def to_xml(schema, doc_json, articulated_state, managed_attrs \\ %{})
      when is_reference(schema) and (is_map(doc_json) or is_binary(doc_json)) and
             is_binary(articulated_state) and is_map(managed_attrs) do
    case @native.articulated_to_xml(schema, doc_json, articulated_state, managed_attrs) do
      :dirty ->
        @native.articulated_to_xml_dirty(schema, doc_json, articulated_state, managed_attrs)

      result ->
        result
    end
  end

  @spec to_xml_batch(Tarnish.Schema.t(), [{doc_input(), String.t()}], map()) ::
          [{:ok, String.t()} | {:error, String.t()}]
  def to_xml_batch(schema, items, managed_attrs \\ %{})
      when is_reference(schema) and is_list(items) and is_map(managed_attrs) do
    @native.articulated_to_xml_batch(schema, items, managed_attrs)
  end

  @spec updates_from_edit(
          Tarnish.Schema.t(),
          doc_input(),
          String.t(),
          map() | String.t(),
          String.t()
        ) :: {:ok, map()} | {:error, String.t()}
  def updates_from_edit(schema, doc_json, articulated_state, edit, bunch_prefix \\ "tarnish")
      when is_reference(schema) and (is_map(doc_json) or is_binary(doc_json)) and
             is_binary(articulated_state) and (is_map(edit) or is_binary(edit)) and
             is_binary(bunch_prefix) do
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

  @spec updates_from_edit_batch(
          Tarnish.Schema.t(),
          [{doc_input(), String.t(), map() | String.t(), String.t()}]
        ) :: [{:ok, map()} | {:error, String.t()}]
  def updates_from_edit_batch(schema, items) when is_reference(schema) and is_list(items) do
    @native.articulated_updates_from_edit_batch(schema, items)
  end

  @spec apply_updates(
          Tarnish.Schema.t(),
          doc_input(),
          String.t(),
          [map()] | String.t(),
          keyword()
        ) :: {:ok, map()} | {:error, String.t()}
  def apply_updates(schema, doc_json, articulated_state, updates, opts \\ [])
      when is_reference(schema) and (is_map(doc_json) or is_binary(doc_json)) and
             is_binary(articulated_state) and (is_list(updates) or is_binary(updates)) do
    require_anchor = Keyword.get(opts, :require_anchor, true)
    raw_json = Keyword.get(opts, :raw_json, false)

    case @native.articulated_apply_updates(
           schema,
           doc_json,
           articulated_state,
           updates,
           require_anchor,
           raw_json
         ) do
      :dirty ->
        @native.articulated_apply_updates_dirty(
          schema,
          doc_json,
          articulated_state,
          updates,
          require_anchor,
          raw_json
        )

      result ->
        result
    end
  end

  @spec apply_updates_batch(
          Tarnish.Schema.t(),
          [{doc_input(), String.t(), [map()] | String.t()}],
          keyword()
        ) :: [{:ok, map()} | {:error, String.t()}]
  def apply_updates_batch(schema, items, opts \\ [])
      when is_reference(schema) and is_list(items) do
    require_anchor = Keyword.get(opts, :require_anchor, true)
    raw_json = Keyword.get(opts, :raw_json, false)
    @native.articulated_apply_updates_batch(schema, items, require_anchor, raw_json)
  end

  @spec apply_updates_with_html(
          Tarnish.Html.t(),
          doc_input(),
          String.t(),
          [map()] | String.t(),
          keyword()
        ) :: {:ok, map()} | {:error, String.t()}
  def apply_updates_with_html(
        %Tarnish.Html{ref: html_ref},
        doc_json,
        articulated_state,
        updates,
        opts \\ []
      )
      when (is_map(doc_json) or is_binary(doc_json)) and is_binary(articulated_state) and
             (is_list(updates) or is_binary(updates)) do
    require_anchor = Keyword.get(opts, :require_anchor, true)
    raw_json = Keyword.get(opts, :raw_json, false)

    case @native.articulated_apply_updates_with_html(
           html_ref,
           doc_json,
           articulated_state,
           updates,
           require_anchor,
           raw_json
         ) do
      :dirty ->
        @native.articulated_apply_updates_with_html_dirty(
          html_ref,
          doc_json,
          articulated_state,
          updates,
          require_anchor,
          raw_json
        )

      result ->
        result
    end
  end

  @spec apply_updates_with_html_batch(
          Tarnish.Html.t(),
          [{doc_input(), String.t(), [map()] | String.t()}],
          keyword()
        ) :: [{:ok, map()} | {:error, String.t()}]
  def apply_updates_with_html_batch(%Tarnish.Html{ref: html_ref}, items, opts \\ [])
      when is_list(items) do
    require_anchor = Keyword.get(opts, :require_anchor, true)
    raw_json = Keyword.get(opts, :raw_json, false)
    @native.articulated_apply_updates_with_html_batch(html_ref, items, require_anchor, raw_json)
  end

  @spec apply_updates_with_children_html(
          Tarnish.Html.t(),
          doc_input(),
          String.t(),
          [map()] | String.t(),
          %{optional(String.t()) => non_neg_integer()},
          keyword()
        ) :: {:ok, map()} | {:error, String.t()}
  def apply_updates_with_children_html(
        %Tarnish.Html{ref: html_ref},
        doc_json,
        articulated_state,
        updates,
        skip_first \\ %{},
        opts \\ []
      )
      when (is_map(doc_json) or is_binary(doc_json)) and is_binary(articulated_state) and
             (is_list(updates) or is_binary(updates)) and is_map(skip_first) do
    require_anchor = Keyword.get(opts, :require_anchor, true)
    raw_json = Keyword.get(opts, :raw_json, false)

    case @native.articulated_apply_updates_with_children_html(
           html_ref,
           doc_json,
           articulated_state,
           updates,
           skip_first,
           require_anchor,
           raw_json
         ) do
      :dirty ->
        @native.articulated_apply_updates_with_children_html_dirty(
          html_ref,
          doc_json,
          articulated_state,
          updates,
          skip_first,
          require_anchor,
          raw_json
        )

      result ->
        result
    end
  end

  @spec apply_updates_with_children_html_batch(
          Tarnish.Html.t(),
          [{doc_input(), String.t(), [map()] | String.t()}],
          %{optional(String.t()) => non_neg_integer()},
          keyword()
        ) :: [{:ok, map()} | {:error, String.t()}]
  def apply_updates_with_children_html_batch(
        %Tarnish.Html{ref: html_ref},
        items,
        skip_first \\ %{},
        opts \\ []
      )
      when is_list(items) and is_map(skip_first) do
    require_anchor = Keyword.get(opts, :require_anchor, true)
    raw_json = Keyword.get(opts, :raw_json, false)

    @native.articulated_apply_updates_with_children_html_batch(
      html_ref,
      items,
      skip_first,
      require_anchor,
      raw_json
    )
  end

  @spec updates_from_edit_open(
          Tarnish.Schema.t(),
          doc_input(),
          String.t(),
          map() | String.t(),
          String.t()
        ) :: {:ok, map(), handle()} | {:error, String.t()}
  def updates_from_edit_open(schema, doc_json, articulated_state, edit, bunch_prefix \\ "tarnish")
      when is_reference(schema) and (is_map(doc_json) or is_binary(doc_json)) and
             is_binary(articulated_state) and (is_map(edit) or is_binary(edit)) and
             is_binary(bunch_prefix) do
    case @native.articulated_updates_from_edit_open(
           schema,
           doc_json,
           articulated_state,
           edit,
           bunch_prefix
         ) do
      :dirty ->
        @native.articulated_updates_from_edit_open_dirty(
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

  @spec apply_updates_with_children_html_open(
          Tarnish.Html.t(),
          doc_input(),
          String.t(),
          [map()] | String.t(),
          %{optional(String.t()) => non_neg_integer()},
          keyword()
        ) :: {:ok, map(), handle()} | {:ok, map()} | {:error, String.t()}
  def apply_updates_with_children_html_open(
        %Tarnish.Html{ref: html_ref},
        doc_json,
        articulated_state,
        updates,
        skip_first \\ %{},
        opts \\ []
      )
      when (is_map(doc_json) or is_binary(doc_json)) and is_binary(articulated_state) and
             (is_list(updates) or is_binary(updates)) and is_map(skip_first) do
    require_anchor = Keyword.get(opts, :require_anchor, true)
    raw_json = Keyword.get(opts, :raw_json, false)

    case @native.articulated_apply_updates_with_children_html_open(
           html_ref,
           doc_json,
           articulated_state,
           updates,
           skip_first,
           require_anchor,
           raw_json
         ) do
      :dirty ->
        @native.articulated_apply_updates_with_children_html_open_dirty(
          html_ref,
          doc_json,
          articulated_state,
          updates,
          skip_first,
          require_anchor,
          raw_json
        )

      result ->
        result
    end
  end

  @spec doc_apply_updates_with_children_html(
          Tarnish.Html.t(),
          handle(),
          [map()] | String.t(),
          doc_input(),
          %{optional(String.t()) => non_neg_integer()},
          keyword()
        ) :: {:ok, map(), handle()} | {:ok, map()} | {:error, String.t()}
  def doc_apply_updates_with_children_html(
        %Tarnish.Html{ref: html_ref},
        handle,
        updates,
        before_doc,
        skip_first \\ %{},
        opts \\ []
      )
      when is_reference(handle) and (is_list(updates) or is_binary(updates)) and
             (is_map(before_doc) or is_binary(before_doc)) and is_map(skip_first) do
    require_anchor = Keyword.get(opts, :require_anchor, true)
    raw_json = Keyword.get(opts, :raw_json, false)

    case @native.articulated_doc_apply_updates_with_children_html(
           html_ref,
           handle,
           updates,
           before_doc,
           skip_first,
           require_anchor,
           raw_json
         ) do
      :dirty ->
        @native.articulated_doc_apply_updates_with_children_html_dirty(
          html_ref,
          handle,
          updates,
          before_doc,
          skip_first,
          require_anchor,
          raw_json
        )

      result ->
        result
    end
  end
end
