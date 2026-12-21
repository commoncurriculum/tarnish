[nif, library] = System.argv()
Code.require_file(nif)

defmodule Tarnish.TestNative do
  require Tarnish.NIF
  Tarnish.NIF.declare_functions()

  def load(library), do: :erlang.load_nif(String.to_charlist(library), Tarnish.NIF.load_data())
end

false = Code.ensure_loaded?(Rustler)
:ok = Tarnish.TestNative.load(library)
nodes = [["doc", %{"content" => "text*"}], ["text", %{}]]
{:ok, _} = Tarnish.TestNative.schema(%{"nodes" => nodes})
IO.write("loaded")
