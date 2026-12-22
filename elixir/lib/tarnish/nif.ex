defmodule Tarnish.NIF do
  @moduledoc """
  Loads a NIF on tarnish, built with Rustler, and declares tarnish's functions in the module that
  loads it. It takes Rustler's options.

  `Tarnish.Native` loads tarnish's own NIF. An application with a NIF of its own can hold
  tarnish's functions in that one library instead: its crate builds on the `tarnish-nif` crate,
  its `rustler::init!` registers tarnish's functions with its own, and its load hook calls
  `tarnish_nif::load` with the load info and its conversions. `Tarnish` calls the module that
  loads it when it is configured:

      defmodule MyApp.Native do
        use Tarnish.NIF, otp_app: :my_app, crate: "my_app_nif"
      end

      config :tarnish, native: MyApp.Native

  Then `Tarnish.Native` isn't built or loaded.

  The load info is the count of the VM's dirty CPU schedulers, as `tarnish-nif` runs a batch of
  conversions on that many threads of its own, and a map of 33 keys with the key of the first
  entry `Map.to_list` gives of it, from which the NIF learns the order this VM lists a large
  map's entries in, as Jason writes them.

  The library also holds `Tarnish.Bridge`'s `:nif` backend: `convert/1`, which takes a list of
  requests on a dirty scheduler, and `convert_light/1`, which takes one on the caller's and gives
  `:dirty` when it is too heavy for that. They answer with the conversions the crate's load hook
  serves; a library that serves none raises when they are called. A request is `{operation,
  input}`, or `{operation, input, options}` when the options aren't empty. Each answer is `{:ok,
  value}`, `{:error, message}`, or `:not_json` for a request holding a term the NIF doesn't read.
  """

  @doc "The load info a library on `tarnish-nif` takes."
  def load_data do
    probe = Map.new(1..33, &{&1, &1})
    [{first, _} | _] = Map.to_list(probe)
    {:erlang.system_info(:dirty_cpu_schedulers_online), probe, first}
  end

  defmacro __using__(opts) do
    quote do
      use Rustler, unquote(Keyword.put(opts, :load_data_fun, {__MODULE__, :load_data}))
      Tarnish.NIF.declare_functions()
    end
  end

  @doc """
  Declares the functions a library on `tarnish-nif` registers, each raising until it loads.
  `use Tarnish.NIF` declares them. A module that loads the library with `:erlang.load_nif/2`
  itself, where Rustler isn't installed, requires `Tarnish.NIF`, declares them with this, and
  passes `Tarnish.NIF.load_data/0` as the load info.
  """
  defmacro declare_functions do
    quote do
      @doc false
      def schema(_spec), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def node_from_json(_schema, _json), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def node_from_json_dirty(_schema, _json), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def to_json(_doc, _json), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def to_json_dirty(_doc, _json), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def to_json_from(_doc, _json, _of), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def to_json_from_dirty(_doc, _json, _of), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def check(_doc), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def check_dirty(_doc), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def apply_steps(_doc, _steps), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def apply_steps_dirty(_doc, _steps), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def apply_write(_doc, _steps, _json, _of), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def apply_write_dirty(_doc, _steps, _json, _of), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def invert_steps(_doc, _steps), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def invert_steps_dirty(_doc, _steps), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def map_position(_schema, _steps, _pos, _assoc), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def map_position_dirty(_schema, _steps, _pos, _assoc),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def transform(_doc, _ops), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def transform_dirty(_doc, _ops), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def text_between(_doc, _from, _to, _separator, _leaf),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def text_between_dirty(_doc, _from, _to, _separator, _leaf),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def text_content(_doc), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def text_content_dirty(_doc), do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def convert(_requests), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def convert_light(_request), do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def html_compile(_spec), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def html_schema(_html), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def html_parse(_html, _input), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def html_parse_dirty(_html, _input), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def html_serialize(_html, _doc), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def html_serialize_dirty(_html, _doc), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def html_serialize_batch(_html, _docs), do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_to_xml(_schema, _doc, _state, _managed_attrs),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_to_xml_dirty(_schema, _doc, _state, _managed_attrs),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_to_xml_batch(_schema, _items, _managed_attrs),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_updates_from_edit(_schema, _doc, _state, _edit, _prefix),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_updates_from_edit_dirty(_schema, _doc, _state, _edit, _prefix),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_updates_from_edit_batch(_schema, _items),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_updates_from_edit_open(_schema, _doc, _state, _edit, _prefix),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_updates_from_edit_open_dirty(_schema, _doc, _state, _edit, _prefix),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_apply_updates(_schema, _doc, _state, _updates, _require_anchor, _raw_json),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_apply_updates_dirty(
            _schema,
            _doc,
            _state,
            _updates,
            _require_anchor,
            _raw_json
          ),
          do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_apply_updates_batch(_schema, _items, _require_anchor, _raw_json),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_apply_updates_with_html(
            _html,
            _doc,
            _state,
            _updates,
            _require_anchor,
            _raw_json
          ),
          do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_apply_updates_with_html_dirty(
            _html,
            _doc,
            _state,
            _updates,
            _require_anchor,
            _raw_json
          ),
          do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_apply_updates_with_html_batch(_html, _items, _require_anchor, _raw_json),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_apply_updates_with_children_html(
            _html,
            _doc,
            _state,
            _updates,
            _skip_first,
            _require_anchor,
            _raw_json
          ),
          do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_apply_updates_with_children_html_dirty(
            _html,
            _doc,
            _state,
            _updates,
            _skip_first,
            _require_anchor,
            _raw_json
          ),
          do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_apply_updates_with_children_html_batch(
            _html,
            _items,
            _skip_first,
            _require_anchor,
            _raw_json
          ),
          do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_apply_updates_with_children_html_open(
            _html,
            _doc,
            _state,
            _updates,
            _skip_first,
            _require_anchor,
            _raw_json
          ),
          do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_apply_updates_with_children_html_open_dirty(
            _html,
            _doc,
            _state,
            _updates,
            _skip_first,
            _require_anchor,
            _raw_json
          ),
          do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_doc_apply_updates_with_children_html(
            _html,
            _handle,
            _updates,
            _before_doc,
            _skip_first,
            _require_anchor,
            _raw_json
          ),
          do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_doc_apply_updates_with_children_html_dirty(
            _html,
            _handle,
            _updates,
            _before_doc,
            _skip_first,
            _require_anchor,
            _raw_json
          ),
          do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_open(_schema, _doc, _state), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def articulated_open_dirty(_schema, _doc, _state), do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_doc_to_xml(_handle, _managed_attrs),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_doc_to_xml_dirty(_handle, _managed_attrs),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_doc_updates_from_edit(_handle, _edit, _prefix),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_doc_updates_from_edit_dirty(_handle, _edit, _prefix),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_doc_apply_updates(_handle, _updates, _require_anchor),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_doc_apply_updates_dirty(_handle, _updates, _require_anchor),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_doc_to_html(_html, _handle), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def articulated_doc_to_html_dirty(_html, _handle), do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_doc_children_to_html(_html, _handle, _skip_first),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_doc_children_to_html_dirty(_html, _handle, _skip_first),
        do: :erlang.nif_error(:nif_not_loaded)

      @doc false
      def articulated_doc_dump(_handle, _raw_json), do: :erlang.nif_error(:nif_not_loaded)
      @doc false
      def articulated_doc_dump_dirty(_handle, _raw_json), do: :erlang.nif_error(:nif_not_loaded)
    end
  end
end
