defmodule ProseMirror.MixProject do
  use Mix.Project

  def project do
    [
      app: :prosemirror,
      version: "0.1.0",
      elixir: "~> 1.17",
      start_permanent: Mix.env() == :prod,
      deps: deps(),
      description: "ProseMirror steps and v4's collab updates applied to ProseMirror JSON, in pure Elixir"
    ]
  end

  def application, do: [extra_applications: [:logger]]

  defp deps, do: [{:jason, "~> 1.4"}]
end
