# mix run bench/compaction.exs: mean µs per compaction of test/fixtures/compaction.json, by
# kind of case. Compare with `npm run bench` in harness/ (tiptap-content's own code in Node).
cases = Path.join([__DIR__, "..", "test", "fixtures", "compaction.json"]) |> File.read!() |> Jason.decode!()

kind = fn input ->
  ups = input["collabUpdates"]
  small? = length(input["proseMirror"]["json"]["content"] || []) < 6

  cond do
    ups == [] ->
      nil

    Enum.all?(ups, & &1["schema"]["isUntitled"]) and input["title"] == nil ->
      if(small?, do: "untitled, small", else: "untitled, 14 cards")

    Enum.all?(ups, &(!&1["schema"]["isUntitled"])) ->
      if(small?, do: "titled, small", else: "titled, 14 cards")

    true ->
      nil
  end
end

cases
|> Enum.map(& &1["input"])
|> Enum.group_by(kind)
|> Map.delete(nil)
|> Enum.sort()
|> Enum.each(fn {k, inputs} ->
  # A process of its own, so the whole decoded fixture is not on the measured heap.
  task =
    Task.async(fn ->
      run = fn -> Enum.each(inputs, &ProseMirror.CardStack.compact/1) end
      for _ <- 1..20, do: run.()
      {us, _} = :timer.tc(fn -> for _ <- 1..50, do: run.() end)
      us / 50 / length(inputs)
    end)

  IO.puts("#{k}: #{length(inputs)} cases, #{Float.round(Task.await(task, :infinity), 1)} µs")
end)
