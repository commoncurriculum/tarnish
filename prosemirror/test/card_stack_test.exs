defmodule ProseMirror.CardStackTest do
  # test/fixtures/compaction.json, from harness/record.ts: several clients edit the same
  # CardStack at once, and v4's tiptap-content compacts their collabUpdates.
  use ExUnit.Case, async: true

  @fixture Path.join([__DIR__, "fixtures", "compaction.json"])

  test "compaction writes what tiptap-content's compaction writes" do
    cases = @fixture |> File.read!() |> Jason.decode!()
    assert length(cases) > 100

    for {%{"input" => input, "expected" => expected}, i} <- Enum.with_index(cases) do
      assert ProseMirror.CardStack.compact(input) == expected, "case #{i}"
    end
  end
end
