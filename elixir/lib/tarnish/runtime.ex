defmodule Tarnish.Runtime do
  @moduledoc """
  Compile-once in-process JS + Rust runtime for `Tarnish`.

  On boot, loads an application's JS bundle into a pool of in-process JavaScriptCore contexts
  stored in `:persistent_term` (zero GenServer hops on calls). If the bundle exports a live
  ProseMirror `schema` on `TarnishApp.schema` or `BridgeJsc.schema`, `Tarnish.Runtime`
  automatically introspects its `toDOM` rules at boot and compiles a native Rust
  `tarnish_html::DynamicHtml` serializer (DOM-less `HtmlWriter`), while running custom JS
  conversions in-process with zero OS pipes or JSON wire overhead.
  """

  use GenServer

  @native Application.compile_env(:tarnish, :native, Tarnish.Native)
  @compile {:no_warn_undefined, @native}

  @spec available?() :: boolean()
  def available?, do: @native.runtime_available()

  def start_link(opts \\ []) do
    name = Keyword.get(opts, :name, __MODULE__)
    GenServer.start_link(__MODULE__, Keyword.put(opts, :name, name), name: name)
  end

  @doc "Returns the boot-time introspection report for the runtime pool."
  @spec report(atom()) :: map()
  def report(pool \\ __MODULE__) do
    workers = :persistent_term.get({__MODULE__, pool})
    @native.runtime_report(elem(workers, 0))
  end

  @doc "Calls `dispatch(operation, input, options?)` on the runtime pool."
  @spec call(String.t(), term(), keyword()) :: {:ok, term()} | {:error, String.t()}
  def call(operation, input, opts \\ []) do
    pool = Keyword.get(opts, :pool, __MODULE__)
    options = Keyword.get(opts, :options, :undefined)
    workers = :persistent_term.get({__MODULE__, pool})
    slot = rem(:erlang.phash2(Keyword.get(opts, :affinity, self())), tuple_size(workers))
    handle = elem(workers, slot)

    case @native.runtime_call_light(handle, operation, input, options) do
      :dirty -> @native.runtime_call_dirty(handle, operation, input, options)
      result -> result
    end
  end

  @doc "Runs a batch of `{operation, input}` or `{operation, input, options}` requests."
  @spec each([Tarnish.Bridge.request()], keyword()) :: [Tarnish.Bridge.result()]
  def each([], _opts), do: []

  def each([request], opts), do: [run_request(request, opts)]

  def each(requests, opts) do
    pool = Keyword.get(opts, :pool, __MODULE__)
    workers = :persistent_term.get({__MODULE__, pool})
    worker_count = tuple_size(workers)

    if worker_count == 1 or length(requests) < 4 do
      Enum.map(requests, &run_request(&1, opts))
    else
      chunk_size = div(length(requests) + worker_count - 1, worker_count)

      requests
      |> Enum.chunk_every(chunk_size)
      |> Task.async_stream(
        fn chunk -> Enum.map(chunk, &run_request(&1, opts)) end,
        max_concurrency: worker_count,
        ordered: true,
        timeout: Keyword.get(opts, :timeout, 30_000)
      )
      |> Enum.flat_map(fn
        {:ok, results} -> results
        {:exit, reason} -> [{:error, "Tarnish.Runtime worker exited: #{inspect(reason)}"}]
      end)
    end
  end

  @impl true
  def init(opts) do
    name = Keyword.fetch!(opts, :name)
    size = max(1, Keyword.get(opts, :size, 2))

    bundle =
      cond do
        is_binary(opts[:code]) -> opts[:code]
        is_binary(opts[:bundle]) -> File.read!(opts[:bundle])
        true -> raise ArgumentError, "Tarnish.Runtime requires :bundle (path) or :code (binary)"
      end

    workers =
      for _ <- 1..size do
        case @native.runtime_start(bundle) do
          {:ok, handle} -> handle
          {:error, reason} -> raise "Tarnish.Runtime failed to boot JS bundle: #{reason}"
        end
      end
      |> List.to_tuple()

    :persistent_term.put({__MODULE__, name}, workers)
    {:ok, %{name: name, workers: workers}}
  end

  @impl true
  def terminate(_reason, %{name: name}) do
    :persistent_term.erase({__MODULE__, name})
    :ok
  end

  defp run_request({operation, input}, opts), do: call(operation, input, opts)

  defp run_request({operation, input, options}, opts) when options in [nil, %{}],
    do: call(operation, input, opts)

  defp run_request({operation, input, options}, opts),
    do: call(operation, input, Keyword.put(opts, :options, options))
end
