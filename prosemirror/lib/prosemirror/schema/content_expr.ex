defmodule ProseMirror.Schema.ContentExpr do
  @moduledoc false
  # ProseMirror content expressions (content.ts): parsed, built into an NFA as PM does, then
  # turned into a DFA by subset construction.

  # `nodes`: [{name, groups}] in schema order. Returns the DFA
  # %{trans: %{{state, type} => state}, ends: MapSet, first: MapSet of the start state's types},
  # or nil for an empty expression (a leaf).
  def compile(expr, nodes) do
    toks = Regex.split(~r/\s*(?=\b|\W|$)/, expr) |> Enum.reject(&(&1 == ""))

    if toks == [] do
      nil
    else
      {ast, []} = parse_expr(toks, nodes)
      st = %{n: 1, edges: %{}, out: %{0 => []}, next_id: 0}
      {dangling, st} = comp(ast, 0, st)
      {acc, st} = new_state(st)
      st = connect(st, dangling, acc)
      dfa(%{out: st.out, edges: st.edges, accept: acc})
    end
  end

  defp dfa(m) do
    s0 = closure(m, [0])
    {ids, trans} = explore(m, [s0], %{s0 => 0}, %{})
    ends = for {set, id} <- ids, valid_end?(m, set), into: MapSet.new(), do: id
    %{trans: trans, ends: ends, first: first_types(m, s0)}
  end

  defp explore(_m, [], ids, trans), do: {ids, trans}

  defp explore(m, [set | rest], ids, trans) do
    from = ids[set]
    types = first_types(m, set)

    {ids, trans, todo} =
      Enum.reduce(types, {ids, trans, rest}, fn t, {ids, trans, todo} ->
        nxt = step(m, set, t)
        {ids, todo} = if Map.has_key?(ids, nxt), do: {ids, todo}, else: {Map.put(ids, nxt, map_size(ids)), [nxt | todo]}
        {ids, Map.put(trans, {from, t}, ids[nxt]), todo}
      end)

    explore(m, todo, ids, trans)
  end

  # ---- parser
  defp parse_expr(toks, nodes) do
    {seq, rest} = parse_seq(toks, nodes, [])

    case rest do
      ["|" | r] ->
        {more, r2} = parse_expr(r, nodes)

        alts =
          case more do
            {:choice, l} -> l
            x -> [x]
          end

        {{:choice, [seq | alts]}, r2}

      _ ->
        {seq, rest}
    end
  end

  defp parse_seq(toks, nodes, acc) do
    {sub, rest} = parse_sub(toks, nodes)
    acc = [sub | acc]

    case rest do
      [t | _] when t not in [")", "|"] ->
        parse_seq(rest, nodes, acc)

      _ ->
        {case acc do
           [one] -> one
           l -> {:seq, Enum.reverse(l)}
         end, rest}
    end
  end

  defp parse_sub(toks, nodes) do
    {atom, rest} = parse_atom(toks, nodes)
    subs(atom, rest)
  end

  defp subs(e, ["+" | r]), do: subs({:plus, e}, r)
  defp subs(e, ["*" | r]), do: subs({:star, e}, r)
  defp subs(e, ["?" | r]), do: subs({:opt, e}, r)

  defp subs(e, ["{", min | r]) do
    {max, r} =
      case r do
        [",", "}" | r2] -> {-1, ["}" | r2]}
        [",", m | r2] -> {String.to_integer(m), r2}
        r2 -> {String.to_integer(min), r2}
      end

    ["}" | r] = r
    subs({:range, String.to_integer(min), max, e}, r)
  end

  defp subs(e, r), do: {e, r}

  defp parse_atom(["(" | r], nodes) do
    {e, [")" | r]} = parse_expr(r, nodes)
    {e, r}
  end

  defp parse_atom([name | r], nodes) do
    types =
      case Enum.find(nodes, fn {n, _} -> n == name end) do
        {n, _} -> [n]
        nil -> for {n, gs} <- nodes, name in gs, do: n
      end

    if types == [], do: raise("No node type or group '#{name}' found")

    {case types do
       [t] -> {:name, t}
       l -> {:choice, Enum.map(l, &{:name, &1})}
     end, r}
  end

  # ---- NFA construction (port of content.ts nfa())
  defp new_state(st), do: {st.n, %{st | n: st.n + 1, out: Map.put(st.out, st.n, [])}}

  defp edge(st, from, to, term) do
    id = st.next_id

    st = %{
      st
      | next_id: id + 1,
        edges: Map.put(st.edges, id, {term, to}),
        out: Map.update!(st.out, from, &(&1 ++ [id]))
    }

    {id, st}
  end

  defp connect(st, ids, to),
    do: Enum.reduce(ids, st, fn id, st -> %{st | edges: Map.update!(st.edges, id, fn {t, _} -> {t, to} end)} end)

  defp comp({:choice, es}, from, st) do
    Enum.reduce(es, {[], st}, fn e, {acc, st} ->
      {d, st} = comp(e, from, st)
      {acc ++ d, st}
    end)
  end

  defp comp({:seq, es}, from, st) do
    {last, init} = List.pop_at(es, -1)

    {from, st} =
      Enum.reduce(init, {from, st}, fn e, {f, st} ->
        {d, st} = comp(e, f, st)
        {n, st} = new_state(st)
        {n, connect(st, d, n)}
      end)

    comp(last, from, st)
  end

  defp comp({:star, e}, from, st) do
    {loop, st} = new_state(st)
    {_, st} = edge(st, from, loop, nil)
    {d, st} = comp(e, loop, st)
    st = connect(st, d, loop)
    {id, st} = edge(st, loop, nil, nil)
    {[id], st}
  end

  defp comp({:plus, e}, from, st) do
    {loop, st} = new_state(st)
    {d, st} = comp(e, from, st)
    st = connect(st, d, loop)
    {d, st} = comp(e, loop, st)
    st = connect(st, d, loop)
    {id, st} = edge(st, loop, nil, nil)
    {[id], st}
  end

  defp comp({:opt, e}, from, st) do
    {id, st} = edge(st, from, nil, nil)
    {d, st} = comp(e, from, st)
    {[id | d], st}
  end

  defp comp({:range, min, max, e}, from, st) do
    {cur, st} =
      Enum.reduce(List.duplicate(nil, min), {from, st}, fn _, {cur, st} ->
        {n, st} = new_state(st)
        {d, st} = comp(e, cur, st)
        {n, connect(st, d, n)}
      end)

    st =
      if max == -1 do
        {d, st} = comp(e, cur, st)
        connect(st, d, cur)
      else
        st
      end

    {cur, st} =
      if max == -1,
        do: {cur, st},
        else:
          Enum.reduce(List.duplicate(nil, max - min), {cur, st}, fn _, {cur, st} ->
            {n, st} = new_state(st)
            {_, st} = edge(st, cur, n, nil)
            {d, st} = comp(e, cur, st)
            {n, connect(st, d, n)}
          end)

    {id, st} = edge(st, cur, nil, nil)
    {[id], st}
  end

  defp comp({:name, t}, from, st) do
    {id, st} = edge(st, from, nil, t)
    {[id], st}
  end

  # ---- subset construction
  defp closure(m, states), do: closure(m, states, MapSet.new())

  defp closure(_m, [], seen), do: seen

  defp closure(m, [s | rest], seen) do
    if MapSet.member?(seen, s) do
      closure(m, rest, seen)
    else
      nxt = for id <- m.out[s], {nil, to} <- [m.edges[id]], do: to
      closure(m, nxt ++ rest, MapSet.put(seen, s))
    end
  end

  defp step(m, set, type) do
    nxt = for s <- set, id <- m.out[s], {^type, to} <- [m.edges[id]], do: to
    if nxt == [], do: nil, else: closure(m, nxt)
  end

  defp valid_end?(m, set), do: MapSet.member?(set, m.accept)

  defp first_types(m, set),
    do: for(s <- set, id <- m.out[s], {t, _} <- [m.edges[id]], t != nil, into: MapSet.new(), do: t)

  # Does a list of child type names fit the expression exactly? (nil: a leaf, only [].)
  def valid?(nil, types), do: types == []

  def valid?(d, types), do: run(d, types, 0)
  defp run(d, [], s), do: MapSet.member?(d.ends, s)

  defp run(d, [t | rest], s) do
    case d.trans do
      %{{^s, ^t} => n} -> run(d, rest, n)
      _ -> false
    end
  end
end
