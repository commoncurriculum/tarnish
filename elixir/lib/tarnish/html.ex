defmodule Tarnish.Html do
  @moduledoc """
  Runtime-compiled HTML parser and DOM-less HTML serializer for any ProseMirror schema.

  Compiled once per ProseMirror version inside `Tarnish.Native`: applications pass their schema,
  `toDOM` templates, and `parseDOM` rules as JSON/maps at boot and never compile app-specific Rust.
  """

  @native Application.compile_env(:tarnish, :native, Tarnish.Native)
  @compile {:no_warn_undefined, @native}

  defstruct [:ref]

  @type t :: %__MODULE__{ref: reference()}

  @doc "Compiles a declarative `%{\"schema\" => ..., \"toDOM\" => ..., \"parseDOM\" => ...}` spec (map or JSON binary)."
  @spec compile(map() | String.t()) :: {:ok, t()} | {:error, String.t()}
  def compile(spec) when is_map(spec) or is_binary(spec) do
    case @native.html_compile(spec) do
      {:ok, ref} -> {:ok, %__MODULE__{ref: ref}}
      {:error, reason} -> {:error, reason}
    end
  end

  @doc "Compiles a spec or raises on error."
  @spec compile!(map() | String.t()) :: t()
  def compile!(spec) do
    case compile(spec) do
      {:ok, compiled} -> compiled
      {:error, reason} -> raise ArgumentError, "Failed to compile Tarnish.Html spec: #{reason}"
    end
  end

  @doc "Returns the `Tarnish.Schema.t()` reference owned by this compiled HTML engine."
  @spec schema(t()) :: Tarnish.Schema.t()
  def schema(%__MODULE__{ref: ref}), do: @native.html_schema(ref)

  @doc "Parses an HTML string into a ProseMirror JSON document map."
  @spec parse(t(), String.t()) :: {:ok, map()} | {:error, String.t()}
  def parse(%__MODULE__{ref: ref}, html) when is_binary(html) do
    case @native.html_parse(ref, html) do
      :dirty -> @native.html_parse_dirty(ref, html)
      result -> result
    end
  end

  @doc "Serializes a ProseMirror JSON document (map or raw JSON binary) to HTML using the DOM-less Rust HtmlWriter."
  @spec to_html(t(), map() | String.t()) :: {:ok, String.t()} | {:error, String.t()}
  def to_html(%__MODULE__{ref: ref}, doc_json) when is_map(doc_json) or is_binary(doc_json) do
    case @native.html_serialize(ref, doc_json) do
      :dirty -> @native.html_serialize_dirty(ref, doc_json)
      result -> result
    end
  end

  @doc "Serializes a batch of ProseMirror JSON documents (maps or raw JSON binaries) in parallel across Rust threads."
  @spec to_html_batch(t(), [map() | String.t()]) :: [{:ok, String.t()} | {:error, String.t()}]
  def to_html_batch(%__MODULE__{ref: ref}, docs) when is_list(docs) do
    @native.html_serialize_batch(ref, docs)
  end
end
