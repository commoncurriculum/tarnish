defmodule ProseMirror.IdList do
  @moduledoc """
  Port of articulated's IdList (https://github.com/mweidner037/articulated), as a list of runs
  `{bunch_id, start_counter, count, deleted?}` in list order, kept in the merged form that
  articulated's `save()` writes. Lessons hold a few thousand ids in tens of runs, so linear
  scans are fine; articulated's B+tree is for far bigger lists.

  Ids are `{bunch_id, counter}`.
  """

  defstruct runs: []

  @type id :: {String.t(), non_neg_integer()}

  def new, do: %__MODULE__{}

  # ---- saved forms

  def load(saved) do
    runs = for %{"bunchId" => b, "startCounter" => s, "count" => c, "isDeleted" => d} <- saved, c > 0, do: {b, s, c, d}
    %__MODULE__{runs: merge(runs)}
  end

  def save(%__MODULE__{runs: runs}) do
    for {b, s, c, d} <- runs, do: %{"bunchId" => b, "startCounter" => s, "count" => c, "isDeleted" => d}
  end

  def load_compact(%{"bunchIds" => bunch_ids, "signedCounts" => counts} = compact) do
    uncompact(bunch_ids, counts, compact["startCounterDeltas"] || [], compact["startCounterValues"] || [])
    |> then(&%__MODULE__{runs: merge(Enum.reject(&1, fn {_, _, c, _} -> c == 0 end))})
  end

  def save_compact(%__MODULE__{runs: runs}), do: compact(runs)

  @doc "articulated's compactSavedIdList, on runs."
  def compact(runs) do
    {bids, counts, deltas, values, _, _} =
      runs
      |> Enum.with_index()
      |> Enum.reduce({[], [], [], [], 0, %{}}, fn {{b, s, c, d}, i}, {bids, counts, deltas, values, last, inferred} ->
        signed = if d and c != 0, do: -c, else: c

        {deltas, values, last} =
          if Map.get(inferred, b, 0) != s, do: {[i - last | deltas], [s | values], i}, else: {deltas, values, last}

        {[b | bids], [signed | counts], deltas, values, last, Map.put(inferred, b, s + c)}
      end)

    Jason.OrderedObject.new([
      {"bunchIds", Enum.reverse(bids)},
      {"signedCounts", Enum.reverse(counts)},
      {"startCounterDeltas", Enum.reverse(deltas)},
      {"startCounterValues", Enum.reverse(values)}
    ])
  end

  defp uncompact(bids, counts, deltas, values) do
    next_exc = if deltas == [], do: -1, else: hd(deltas)

    {runs, _, _, _, _} =
      Enum.zip(bids, counts)
      |> Enum.with_index()
      |> Enum.reduce({[], next_exc, deltas, values, %{}}, fn {{b, signed}, i},
                                                             {acc, next_exc, deltas, values, inferred} ->
        c = abs(signed)

        {s, next_exc, deltas, values} =
          if i == next_exc do
            [s | values] = values
            [_ | deltas] = deltas
            next = if deltas == [], do: -1, else: next_exc + hd(deltas)
            {s, next, deltas, values}
          else
            {Map.get(inferred, b, 0), next_exc, deltas, values}
          end

        {[{b, s, c, signed < 0} | acc], next_exc, deltas, values, Map.put(inferred, b, s + c)}
      end)

    Enum.reverse(runs)
  end

  def from_ids(ids) do
    %__MODULE__{runs: ids |> Enum.map(fn {b, c} -> {b, c, 1, false} end) |> merge()}
  end

  # ---- queries

  def length(%__MODULE__{runs: runs}), do: Enum.reduce(runs, 0, fn {_, _, c, d}, n -> if d, do: n, else: n + c end)

  def at(%__MODULE__{runs: runs}, index) when index >= 0, do: at_runs(runs, index)
  def at(_, index), do: raise(ArgumentError, "Index out of bounds: #{index}")

  defp at_runs([], index), do: raise(ArgumentError, "Index out of bounds: #{index}")
  defp at_runs([{_, _, _, true} | rest], index), do: at_runs(rest, index)
  defp at_runs([{b, s, c, false} | _], index) when index < c, do: {b, s + index}
  defp at_runs([{_, _, c, false} | rest], index), do: at_runs(rest, index - c)

  @doc "articulated's indexOf. Raises if the id is not known."
  def index_of(%__MODULE__{runs: runs}, {b, c}, bias \\ :none) do
    case find(runs, b, c, 0) do
      nil ->
        raise ArgumentError, "id is not known"

      {index, false} ->
        index

      {index, true} ->
        case bias do
          :none -> -1
          :left -> index - 1
          :right -> index
        end
    end
  end

  # {present ids before id (+ offset if present), deleted?}
  defp find([], _b, _c, _n), do: nil
  defp find([{b, s, cnt, d} | _], b, c, n) when c >= s and c < s + cnt, do: {if(d, do: n, else: n + c - s), d}
  defp find([{_, _, cnt, d} | rest], b, c, n), do: find(rest, b, c, if(d, do: n, else: n + cnt))

  def known?(%__MODULE__{runs: runs}, {b, c}),
    do: Enum.any?(runs, fn {rb, s, n, _} -> rb == b and c >= s and c < s + n end)

  def has?(%__MODULE__{runs: runs}, {b, c}),
    do: Enum.any?(runs, fn {rb, s, n, d} -> rb == b and c >= s and c < s + n and not d end)

  def values(%__MODULE__{runs: runs}), do: for({b, s, c, false} <- runs, i <- 0..(c - 1)//1, do: {b, s + i})

  # ---- edits

  def insert_after(list, before, {b, c} = new_id, count \\ 1) do
    check_new(list, new_id, count)

    cond do
      count == 0 -> list
      before == nil and list.runs == [] -> %__MODULE__{runs: [{b, c, count, false}]}
      before == nil -> insert_before(list, first_known(list), new_id, count)
      true -> %__MODULE__{runs: insert_at(list.runs, before, 1, {b, c, count, false}) |> merge()}
    end
  end

  def insert_before(list, after_id, {b, c} = new_id, count \\ 1) do
    check_new(list, new_id, count)

    cond do
      count == 0 -> list
      after_id == nil -> insert_after(list, last_known(list), new_id, count)
      true -> %__MODULE__{runs: insert_at(list.runs, after_id, 0, {b, c, count, false}) |> merge()}
    end
  end

  defp check_new(list, {b, c}, count) do
    if Enum.any?(list.runs, fn {rb, s, n, _} -> rb == b and c < s + n and s < c + count end),
      do: raise(ArgumentError, "An inserted id is already known")
  end

  defp first_known(%__MODULE__{runs: [{b, s, _, _} | _]}), do: {b, s}
  defp last_known(%__MODULE__{runs: []}), do: nil
  defp last_known(%__MODULE__{runs: runs}), do: (fn {b, s, c, _} -> {b, s + c - 1} end).(List.last(runs))

  # Splits the run holding `id` at id + shift (shift 1: after id, 0: before id) and puts `run` there.
  defp insert_at(runs, {b, c} = _id, shift, run) do
    {pre, [{^b, s, n, d} | post]} =
      Enum.split_while(runs, fn {rb, rs, rn, _} -> not (rb == b and c >= rs and c < rs + rn) end)
      |> case do
        {_, []} -> raise ArgumentError, "anchor id is not known"
        x -> x
      end

    cut = c + shift - s
    pre ++ Enum.reject([{b, s, cut, d}, run, {b, s + cut, n - cut, d}], fn {_, _, k, _} -> k == 0 end) ++ post
  end

  @doc "Marks count ids from id as deleted; unknown ids are skipped."
  def delete(list, id, count \\ 1), do: set_deleted(list, id, count, true, false)

  @doc "Marks count ids from id present again; raises if any is unknown."
  def undelete(list, id, count \\ 1), do: set_deleted(list, id, count, false, true)

  defp set_deleted(list, _id, 0, _flag, _strict), do: list

  defp set_deleted(%__MODULE__{runs: runs} = list, {b, c}, count, flag, strict) do
    if strict and Enum.any?(c..(c + count - 1), &(not known?(list, {b, &1}))),
      do: raise(ArgumentError, "id is not known")

    lo = c
    hi = c + count

    runs =
      Enum.flat_map(runs, fn
        {^b, s, n, d} when s < hi and lo < s + n and d != flag ->
          a = max(s, lo)
          z = min(s + n, hi)
          Enum.reject([{b, s, a - s, d}, {b, a, z - a, flag}, {b, z, s + n - z, d}], fn {_, _, k, _} -> k == 0 end)

        run ->
          [run]
      end)

    %__MODULE__{runs: merge(runs)}
  end

  @doc "Deletes the present ids at indexes [from, to)."
  def delete_range(list, from, to) do
    if from < 0 or to > __MODULE__.length(list), do: raise(ArgumentError, "Index out of bounds")

    {runs, _} =
      Enum.flat_map_reduce(list.runs, 0, fn
        {_, _, _, true} = run, i ->
          {[run], i}

        {b, s, n, false} = run, i ->
          a = max(i, from)
          z = min(i + n, to)

          if a < z do
            {Enum.reject([{b, s, a - i, false}, {b, s + a - i, z - a, true}, {b, s + z - i, i + n - z, false}], fn {_,
                                                                                                                    _,
                                                                                                                    k,
                                                                                                                    _} ->
               k == 0
             end), i + n}
          else
            {[run], i + n}
          end
      end)

    %__MODULE__{runs: merge(runs)}
  end

  # Merge neighbors that articulated's save() would combine.
  defp merge(runs) do
    runs
    |> Enum.reduce([], fn
      {b, s, n, d}, [{b, ps, pn, d} | rest] when ps + pn == s -> [{b, ps, pn + n, d} | rest]
      run, acc -> [run | acc]
    end)
    |> Enum.reverse()
  end

  @doc "Splits the saved list after `last_before` (inclusive) into two compact saves (id-list-utils splitSaveCompact)."
  def split_save_compact(%__MODULE__{runs: runs}, {b, c}) do
    i =
      Enum.find_index(runs, fn {rb, s, n, _} -> rb == b and s <= c and c < s + n end) ||
        raise "ids do not contain lastBeforeId"

    {rb, s, n, d} = Enum.at(runs, i)
    before = (Enum.take(runs, i) ++ [{rb, s, c + 1 - s, d}]) |> Enum.reject(fn {_, _, k, _} -> k == 0 end)
    aft = ([{rb, c + 1, s + n - (c + 1), d}] ++ Enum.drop(runs, i + 1)) |> Enum.reject(fn {_, _, k, _} -> k == 0 end)
    {compact(before), compact(aft)}
  end

  def concat(%__MODULE__{runs: a}, %__MODULE__{runs: b}), do: %__MODULE__{runs: merge(a ++ b)}
end
