defmodule Tarnish.Articulated do
  @moduledoc """
  Schema-agnostic articulated `IdList`, XML serialization, edit-to-updates generation,
  atomic update replay, and opaque document handles in pure Rust.

  Every target parameter accepts either a compiled `%Tarnish.Html{}` engine (carrying its
  compiled schema, HTML templates, managed attributes, JSON Schema attribute validators, and
  new-block ID policy) or a bare `Tarnish.Schema.t()` reference.
  """

  @native Application.compile_env(:tarnish, :native, Tarnish.Native)
  @compile {:no_warn_undefined, @native}

  @type target :: Tarnish.Html.t() | Tarnish.Schema.t()
  @type doc_input :: map() | String.t()
  @type handle :: reference()

  defp unwrap_target(%Tarnish.Html{ref: ref}), do: ref
  defp unwrap_target(schema) when is_reference(schema), do: schema

  defp light_or_dirty(light_fun, dirty_fun) do
    case light_fun.() do
      :dirty -> dirty_fun.()
      result -> result
    end
  end

  defp build_apply_opts(opts, html_mode, extra \\ %{}) do
    base = %{
      html: html_mode,
      require_anchor: Keyword.get(opts, :require_anchor, true),
      require_targets: Keyword.get(opts, :require_targets, true),
      raw_json: Keyword.get(opts, :raw_json, false),
      return_handle: Keyword.get(opts, :return_handle, false)
    }

    Map.merge(base, extra)
  end

  # -- Opaque handle pipeline --

  @spec open(target(), doc_input(), String.t()) :: {:ok, handle()} | {:error, String.t()}
  def open(target, doc_json, articulated_state)
      when (is_map(doc_json) or is_binary(doc_json)) and is_binary(articulated_state) do
    ref = unwrap_target(target)

    light_or_dirty(
      fn -> @native.articulated_open(ref, doc_json, articulated_state) end,
      fn -> @native.articulated_open_dirty(ref, doc_json, articulated_state) end
    )
  end

  @spec doc_to_xml(target(), handle(), map() | :none) :: {:ok, String.t()} | {:error, String.t()}
  def doc_to_xml(target, handle, managed_attrs \\ :none) when is_reference(handle) do
    ref = unwrap_target(target)

    light_or_dirty(
      fn -> @native.articulated_to_xml(ref, handle, "", managed_attrs) end,
      fn -> @native.articulated_to_xml_dirty(ref, handle, "", managed_attrs) end
    )
  end

  @spec doc_updates_from_edit(target(), handle(), map() | String.t(), String.t()) ::
          {:ok, map()} | {:error, String.t()}
  def doc_updates_from_edit(target, handle, edit, bunch_prefix \\ "tarnish")
      when is_reference(handle) and (is_map(edit) or is_binary(edit)) and is_binary(bunch_prefix) do
    ref = unwrap_target(target)

    light_or_dirty(
      fn -> @native.articulated_updates_from_edit(ref, handle, "", edit, bunch_prefix) end,
      fn -> @native.articulated_updates_from_edit_dirty(ref, handle, "", edit, bunch_prefix) end
    )
  end

  @spec doc_apply_updates(target(), handle(), [map()] | String.t(), keyword()) ::
          {:ok, handle()} | {:conflict, String.t()} | {:error, String.t()}
  def doc_apply_updates(target, handle, updates, opts \\ [])
      when is_reference(handle) and (is_list(updates) or is_binary(updates)) do
    ref = unwrap_target(target)
    nif_opts = build_apply_opts(opts, :none, %{return_handle: true})

    light_or_dirty(
      fn -> @native.articulated_apply_updates(ref, handle, "", updates, nif_opts) end,
      fn -> @native.articulated_apply_updates_dirty(ref, handle, "", updates, nif_opts) end
    )
  end

  @spec doc_to_html(Tarnish.Html.t(), handle()) :: {:ok, String.t()} | {:error, String.t()}
  def doc_to_html(%Tarnish.Html{ref: html_ref}, handle) when is_reference(handle) do
    nif_opts = %{html: :full}

    light_or_dirty(
      fn -> @native.articulated_doc_to_html(html_ref, handle, nif_opts) end,
      fn -> @native.articulated_doc_to_html_dirty(html_ref, handle, nif_opts) end
    )
  end

  @spec doc_children_to_html(Tarnish.Html.t(), handle(), %{
          optional(String.t()) => non_neg_integer()
        }) ::
          {:ok, [String.t() | nil]} | {:error, String.t()}
  def doc_children_to_html(%Tarnish.Html{ref: html_ref}, handle, skip_first \\ %{})
      when is_reference(handle) and is_map(skip_first) do
    nif_opts = %{html: :children, skip_first: skip_first}

    light_or_dirty(
      fn -> @native.articulated_doc_to_html(html_ref, handle, nif_opts) end,
      fn -> @native.articulated_doc_to_html_dirty(html_ref, handle, nif_opts) end
    )
  end

  @spec doc_dump(handle(), keyword()) :: {map() | String.t(), String.t()}
  def doc_dump(handle, opts \\ []) when is_reference(handle) do
    raw_json = Keyword.get(opts, :raw_json, false)

    light_or_dirty(
      fn -> @native.articulated_doc_dump(handle, raw_json) end,
      fn -> @native.articulated_doc_dump_dirty(handle, raw_json) end
    )
  end

  # -- Stateless API --

  @spec to_xml(target(), doc_input(), String.t(), map() | :none) ::
          {:ok, String.t()} | {:error, String.t()}
  def to_xml(target, doc_json, articulated_state, managed_attrs \\ :none)
      when (is_map(doc_json) or is_binary(doc_json)) and is_binary(articulated_state) do
    ref = unwrap_target(target)

    light_or_dirty(
      fn -> @native.articulated_to_xml(ref, doc_json, articulated_state, managed_attrs) end,
      fn -> @native.articulated_to_xml_dirty(ref, doc_json, articulated_state, managed_attrs) end
    )
  end

  @spec to_xml_batch(target(), [{doc_input(), String.t()}], map() | :none) ::
          [{:ok, String.t()} | {:error, String.t()}]
  def to_xml_batch(target, items, managed_attrs \\ :none) when is_list(items) do
    @native.articulated_to_xml_batch(unwrap_target(target), items, managed_attrs)
  end

  @spec updates_from_edit(
          target(),
          doc_input(),
          String.t(),
          map() | String.t(),
          String.t()
        ) :: {:ok, map()} | {:error, String.t()}
  def updates_from_edit(target, doc_json, articulated_state, edit, bunch_prefix \\ "tarnish")
      when (is_map(doc_json) or is_binary(doc_json)) and is_binary(articulated_state) and
             (is_map(edit) or is_binary(edit)) and is_binary(bunch_prefix) do
    ref = unwrap_target(target)

    light_or_dirty(
      fn ->
        @native.articulated_updates_from_edit(
          ref,
          doc_json,
          articulated_state,
          edit,
          bunch_prefix
        )
      end,
      fn ->
        @native.articulated_updates_from_edit_dirty(
          ref,
          doc_json,
          articulated_state,
          edit,
          bunch_prefix
        )
      end
    )
  end

  @spec updates_from_edit_batch(
          target(),
          [{doc_input(), String.t(), map() | String.t(), String.t()}]
        ) :: [{:ok, map()} | {:error, String.t()}]
  def updates_from_edit_batch(target, items) when is_list(items) do
    @native.articulated_updates_from_edit_batch(unwrap_target(target), items)
  end

  @spec apply_updates(
          target(),
          doc_input(),
          String.t(),
          [map()] | String.t(),
          keyword()
        ) :: {:ok, map()} | {:ok, map(), handle()} | {:error, String.t()}
  def apply_updates(target, doc_json, articulated_state, updates, opts \\ [])
      when (is_map(doc_json) or is_binary(doc_json)) and is_binary(articulated_state) and
             (is_list(updates) or is_binary(updates)) do
    ref = unwrap_target(target)
    nif_opts = build_apply_opts(opts, :none)

    light_or_dirty(
      fn ->
        @native.articulated_apply_updates(ref, doc_json, articulated_state, updates, nif_opts)
      end,
      fn ->
        @native.articulated_apply_updates_dirty(
          ref,
          doc_json,
          articulated_state,
          updates,
          nif_opts
        )
      end
    )
  end

  @spec apply_updates_batch(
          target(),
          [{doc_input(), String.t(), [map()] | String.t()}],
          keyword()
        ) :: [{:ok, map()} | {:error, String.t()}]
  def apply_updates_batch(target, items, opts \\ []) when is_list(items) do
    nif_opts = build_apply_opts(opts, :none)
    @native.articulated_apply_updates_batch(unwrap_target(target), items, nif_opts)
  end

  @spec apply_updates_with_html(
          Tarnish.Html.t(),
          doc_input(),
          String.t(),
          [map()] | String.t(),
          keyword()
        ) :: {:ok, map()} | {:ok, map(), handle()} | {:error, String.t()}
  def apply_updates_with_html(
        %Tarnish.Html{ref: html_ref},
        doc_json,
        articulated_state,
        updates,
        opts \\ []
      )
      when (is_map(doc_json) or is_binary(doc_json)) and is_binary(articulated_state) and
             (is_list(updates) or is_binary(updates)) do
    nif_opts = build_apply_opts(opts, :full)

    light_or_dirty(
      fn ->
        @native.articulated_apply_updates(
          html_ref,
          doc_json,
          articulated_state,
          updates,
          nif_opts
        )
      end,
      fn ->
        @native.articulated_apply_updates_dirty(
          html_ref,
          doc_json,
          articulated_state,
          updates,
          nif_opts
        )
      end
    )
  end

  @spec apply_updates_with_html_batch(
          Tarnish.Html.t(),
          [{doc_input(), String.t(), [map()] | String.t()}],
          keyword()
        ) :: [{:ok, map()} | {:error, String.t()}]
  def apply_updates_with_html_batch(%Tarnish.Html{ref: html_ref}, items, opts \\ [])
      when is_list(items) do
    nif_opts = build_apply_opts(opts, :full)
    @native.articulated_apply_updates_batch(html_ref, items, nif_opts)
  end

  @spec apply_updates_with_children_html(
          Tarnish.Html.t(),
          doc_input(),
          String.t(),
          [map()] | String.t(),
          %{optional(String.t()) => non_neg_integer()} | nil,
          keyword()
        ) :: {:ok, map()} | {:ok, map(), handle()} | {:error, String.t()}
  def apply_updates_with_children_html(
        %Tarnish.Html{ref: html_ref},
        doc_json,
        articulated_state,
        updates,
        skip_first \\ nil,
        opts \\ []
      )
      when (is_map(doc_json) or is_binary(doc_json)) and is_binary(articulated_state) and
             (is_list(updates) or is_binary(updates)) and
             (is_nil(skip_first) or is_map(skip_first)) and is_list(opts) do
    extra = if is_map(skip_first), do: %{skip_first: skip_first}, else: %{}
    nif_opts = build_apply_opts(opts, :children, extra)

    light_or_dirty(
      fn ->
        @native.articulated_apply_updates(
          html_ref,
          doc_json,
          articulated_state,
          updates,
          nif_opts
        )
      end,
      fn ->
        @native.articulated_apply_updates_dirty(
          html_ref,
          doc_json,
          articulated_state,
          updates,
          nif_opts
        )
      end
    )
  end

  @spec apply_updates_with_children_html_batch(
          Tarnish.Html.t(),
          [{doc_input(), String.t(), [map()] | String.t()}],
          %{optional(String.t()) => non_neg_integer()} | nil,
          keyword()
        ) :: [{:ok, map()} | {:error, String.t()}]
  def apply_updates_with_children_html_batch(
        %Tarnish.Html{ref: html_ref},
        items,
        skip_first \\ nil,
        opts \\ []
      )
      when is_list(items) and (is_nil(skip_first) or is_map(skip_first)) and is_list(opts) do
    extra = if is_map(skip_first), do: %{skip_first: skip_first}, else: %{}
    nif_opts = build_apply_opts(opts, :children, extra)
    @native.articulated_apply_updates_batch(html_ref, items, nif_opts)
  end
end
