defmodule ProseMirror.Transform do
  @moduledoc false
  # Ports of prosemirror-model's Node.replace/slice, ResolvedPos and Mark sets, and
  # prosemirror-transform's Step.apply, on nodes as string-keyed maps (ProseMirror JSON).
  # Positions count UTF-16 code units, as in ProseMirror.

  alias ProseMirror.Doc
  alias ProseMirror.Schema.ContentExpr

  # PM's computeAttrs keeps only declared attrs; toJSON writes `attrs` whenever the type declares any.
  defp compute_attrs(%{attr_names: []}, _given), do: nil

  defp compute_attrs(t, given) when is_map(given) and map_size(given) == length(t.attr_names) do
    if Enum.all?(t.attr_names, &is_map_key(given, &1)),
      do: given,
      else: Map.merge(t.defaults, Map.take(given, t.attr_names))
  end

  defp compute_attrs(t, given), do: Map.merge(t.defaults, Map.take(given || %{}, t.attr_names))

  # Node.fromJSON: fills default attrs and drops undeclared ones; raises on unknown types, empty
  # text and missing required attrs.
  def norm_node(%{"type" => t} = n, sc) do
    nt = Map.get(sc.nodes, t) || raise(ArgumentError, "Unknown node type: #{t}")
    if t == "text" and (n["text"] || "") == "", do: raise(ArgumentError, "Empty text nodes are not allowed")
    attrs = compute_attrs(nt, n["attrs"]) || %{}

    if missing = Enum.find(nt.required, &(not Map.has_key?(attrs, &1))),
      do: raise(ArgumentError, "No value supplied for attribute #{missing}")

    n = if nt.attr_names == [], do: Map.delete(n, "attrs"), else: Map.put(n, "attrs", attrs)
    n = if m = n["marks"], do: put_marks(n, Enum.map(m, &norm_mark(&1, sc))), else: n

    cond do
      t == "text" -> n
      c = n["content"] -> put_content(n, Enum.map(c, &norm_node(&1, sc)))
      true -> emptied(n, sc)
    end
  end

  def norm_mark(%{"type" => t} = m, sc) do
    mt = Map.get(sc.marks, t) || raise(ArgumentError, "There is no mark type #{t} in this schema")

    case compute_attrs(mt, m["attrs"]) do
      nil -> Map.delete(m, "attrs")
      a -> Map.put(m, "attrs", a)
    end
  end

  defp put_marks(n, []), do: Map.delete(n, "marks")
  defp put_marks(n, m), do: Map.put(n, "marks", m)
  # Every non-text node made by norm_node, put_content or emptied/2 carries its size under the
  # atom key :s (never a JSON key); strip/1 removes it before the node leaves the library.
  defp put_content(n, []), do: n |> Map.delete("content") |> Map.put(:s, 2)
  defp put_content(n, c), do: n |> Map.put("content", c) |> Map.put(:s, content_size_raw(c) + 2)

  # The node without its content (AttrStep and node-mark steps build that).
  defp emptied(n, sc), do: n |> Map.delete("content") |> Map.put(:s, if(leaf?(n, sc), do: 1, else: 2))

  defp content_size_raw(kids), do: Enum.reduce(kids, 0, &(node_size_raw(&1) + &2))
  defp node_size_raw(%{s: s}), do: s
  defp node_size_raw(%{"text" => t}), do: utf16_len(t)

  def strip(%{s: _} = n), do: n |> Map.delete(:s) |> strip()
  def strip(%{"content" => c} = n), do: Map.put(n, "content", Enum.map(c, &strip/1))
  def strip(n), do: n

  # ---------------------------------------------------------------- sizes

  defp text?(%{"type" => "text"}), do: true
  defp text?(_), do: false
  defp leaf?(n, sc), do: sc.nodes[n["type"]].leaf

  def node_size(%{s: s}, _sc), do: s
  def node_size(%{"type" => "text", "text" => t}, _sc), do: utf16_len(t)

  def node_size(n, sc) do
    if leaf?(n, sc), do: 1, else: content_size(n["content"] || [], sc) + 2
  end

  def content_size(kids, sc), do: Enum.reduce(kids, 0, &(node_size(&1, sc) + &2))

  # UTF-16 length of a UTF-8 binary: one unit per codepoint, two above U+FFFF.
  def utf16_len(bin), do: u16(bin, 0)
  # Seven ASCII bytes at a time (56 bits keeps the mask a small integer).
  defp u16(<<x::56, rest::binary>>, acc) when Bitwise.band(x, 0x80808080808080) == 0, do: u16(rest, acc + 7)
  defp u16(<<c, rest::binary>>, acc) when c < 0x80, do: u16(rest, acc + 1)
  defp u16(<<c, _, rest::binary>>, acc) when c < 0xE0, do: u16(rest, acc + 1)
  defp u16(<<c, _, _, rest::binary>>, acc) when c < 0xF0, do: u16(rest, acc + 1)
  defp u16(<<_, _, _, _, rest::binary>>, acc), do: u16(rest, acc + 2)
  defp u16(<<>>, acc), do: acc

  # Byte offset of UTF-16 offset `n` in a UTF-8 binary.
  defp byte_at(bin, n), do: byte_at(bin, n, 0)
  defp byte_at(_bin, 0, b), do: b

  defp byte_at(bin, n, b) when n >= 7 do
    case bin do
      <<_::binary-size(b), x::56, _::binary>> when Bitwise.band(x, 0x80808080808080) == 0 -> byte_at(bin, n - 7, b + 7)
      _ -> byte_at1(bin, n, b)
    end
  end

  defp byte_at(bin, n, b), do: byte_at1(bin, n, b)

  defp byte_at1(bin, n, b) do
    <<_::binary-size(b), c, _::binary>> = bin

    cond do
      c < 0x80 -> byte_at(bin, n - 1, b + 1)
      c < 0xE0 -> byte_at(bin, n - 1, b + 2)
      c < 0xF0 -> byte_at(bin, n - 1, b + 3)
      true -> byte_at(bin, n - 2, b + 4)
    end
  end

  defp text_cut(%{"text" => t} = n, from, to) do
    a = byte_at(t, from)
    b = byte_at(t, to)
    Map.put(n, "text", binary_part(t, a, b - a))
  end

  # ---------------------------------------------------------------- resolve
  # A resolved position: frames = [{node, index, start_offset_of_child}] from depth 0,
  # plus parent_offset at the deepest level. Mirrors ResolvedPos.

  defmodule RPos do
    defstruct [:pos, :path, :depth, :parent_offset]
    # path: tuple of {node, index, offset_of_index_child} per depth 0..depth
  end

  def resolve(doc, pos, sc) do
    top = sc_top(sc, doc)
    total = if top, do: top.size, else: content_size(doc["content"] || [], sc)
    if pos < 0 or pos > total, do: throw({:fail, "Position out of range"})
    do_resolve(doc, pos, 0, [], sc)
  end

  # The Doc whose top-level sizes apply_doc/3 put in the schema, for resolving in its root only.
  defp sc_top(%{top: %Doc{} = t}, _root), do: t
  defp sc_top(_, _), do: nil

  defp do_resolve(node, pos, start, acc, sc) do
    kids = node["content"] || []

    {index, offset} =
      case acc == [] && sc_top(sc, node) do
        %{sizes: sz} -> find_index_sizes(sz, pos, 0, 0)
        _ -> find_index(kids, pos - start, 0, 0, sc)
      end

    rem = pos - start - offset
    acc = [{node, index, start + offset} | acc]

    case Enum.at(kids, index) do
      nil ->
        finish(acc, pos)

      child ->
        if rem == 0 or text?(child) or leaf?(child, sc),
          do: finish(acc, pos),
          else: do_resolve(child, pos, start + offset + 1, acc, sc)
    end
  end

  defp finish(acc, pos) do
    path = acc |> Enum.reverse() |> List.to_tuple()
    r = %RPos{pos: pos, path: path, depth: tuple_size(path) - 1}
    %{r | parent_offset: pos - start(r, r.depth)}
  end

  defp find_index_sizes(sz, pos, i, off) do
    cond do
      pos == off or i >= tuple_size(sz) -> {i, off}
      off + elem(sz, i) > pos -> {i, off}
      true -> find_index_sizes(sz, pos, i + 1, off + elem(sz, i))
    end
  end

  # ---- a Doc: the root plus the sizes of its top-level children (flat docs: most of the work)
  def keep(root, sc) do
    sizes = Enum.map(root["content"] || [], &node_size(&1, sc))
    %Doc{root: root, sizes: List.to_tuple(sizes), size: Enum.sum(sizes)}
  end

  def apply_doc(%Doc{root: root} = doc, step, sc) do
    case apply_step(root, step, %{sc | top: doc}) do
      {:ok, new} -> {:ok, rekeep(doc, new, sc)}
      e -> e
    end
  end

  # Recompute sizes only for top-level children that changed (unchanged ones are the same term).
  defp rekeep(%Doc{root: old, sizes: sz}, new, sc) do
    ok = old["content"] || []
    nk = new["content"] || []
    pre = common(ok, nk, 0)
    suf = common(Enum.reverse(Enum.drop(ok, pre)), Enum.reverse(Enum.drop(nk, pre)), 0)
    old_n = length(ok)
    mid = nk |> Enum.drop(pre) |> Enum.take(length(nk) - pre - suf) |> Enum.map(&node_size(&1, sc))
    list = Tuple.to_list(sz)
    sizes = Enum.take(list, pre) ++ mid ++ Enum.drop(list, old_n - suf)
    %Doc{root: new, sizes: List.to_tuple(sizes), size: Enum.sum(sizes)}
  end

  defp common([a | x], [b | y], n) when a === b, do: common(x, y, n + 1)
  defp common(_, _, n), do: n

  # Fragment.findIndex: index of child containing pos (or after), offset of that child.
  defp find_index([], _pos, i, off, _sc), do: {i, off}

  defp find_index([c | rest], pos, i, off, sc) do
    if pos == off do
      {i, off}
    else
      e = off + node_size(c, sc)
      if e > pos, do: {i, off}, else: find_index(rest, pos, i + 1, e, sc)
    end
  end

  def node(r, d), do: elem(elem(r.path, d), 0)
  def parent(r), do: node(r, r.depth)
  def index(r, d), do: elem(elem(r.path, d), 1)

  # start(d): position where node(d)'s content starts
  def start(_r, 0), do: 0
  def start(r, d), do: elem(elem(r.path, d - 1), 2) + 1

  def text_offset(r) do
    {_, _, off} = elem(r.path, r.depth)
    r.pos - off
  end

  def index_after(r, d) do
    i = index(r, d)
    if d == r.depth and text_offset(r) == 0, do: i, else: i + 1
  end

  def node_after(r) do
    p = parent(r)
    kids = p["content"] || []
    i = index(r, r.depth)

    case Enum.at(kids, i) do
      nil -> nil
      c -> if (dOff = text_offset(r)) > 0, do: text_cut(c, dOff, utf16_len(c["text"])), else: c
    end
  end

  def node_before(r) do
    p = parent(r)
    kids = p["content"] || []
    i = index(r, r.depth)
    dOff = text_offset(r)

    cond do
      dOff > 0 -> text_cut(Enum.at(kids, i), 0, dOff)
      i == 0 -> nil
      true -> Enum.at(kids, i - 1)
    end
  end

  def end_(r, d, sc), do: start(r, d) + content_size(node(r, d)["content"] || [], sc)

  def shared_depth(r, pos, sc) do
    Enum.find(r.depth..0//-1, 0, fn d -> start(r, d) <= pos and end_(r, d, sc) >= pos end)
  end

  # ---------------------------------------------------------------- fragments

  defp add_node(child, acc) do
    case acc do
      [last | rest] ->
        if text?(child) and text?(last) and same_markup(child, last),
          do: [Map.put(last, "text", last["text"] <> child["text"]) | rest],
          else: [child | acc]

      [] ->
        [child]
    end
  end

  defp same_markup(a, b), do: a["type"] == b["type"] and a["attrs"] == b["attrs"] and same_marks(a["marks"], b["marks"])
  defp same_marks(a, b), do: (a || []) == (b || [])

  # Fragment.fromArray / append: joins adjacent same-markup text.
  defp from_array(list), do: list |> Enum.reduce([], &add_node/2) |> Enum.reverse()

  def cut(kids, from, to, sc) do
    {out, _} =
      Enum.reduce(kids, {[], 0}, fn c, {acc, pos} ->
        sz = node_size(c, sc)
        e = pos + sz

        acc =
          if e > from and pos < to do
            c =
              cond do
                text?(c) ->
                  if pos < from or e > to,
                    do: text_cut(c, max(0, from - pos), min(utf16_len(c["text"]), to - pos)),
                    else: c

                pos < from or e > to ->
                  put_content(c, cut(c["content"] || [], max(0, from - pos - 1), min(sz - 2, to - pos - 1), sc))

                true ->
                  c
              end

            [c | acc]
          else
            acc
          end

        {acc, e}
      end)

    Enum.reverse(out)
  end

  # ---------------------------------------------------------------- Node.replace

  defp rfail(msg), do: throw({:fail, msg})

  # NodeType.checkContent + allowsMarks on each child (PM close()).
  defp close(n, content, sc) do
    nt = sc.nodes[n["type"]]

    unless ContentExpr.valid?(nt.match, Enum.map(content, & &1["type"])) and
             Enum.all?(content, fn c -> marks_allowed(nt, c["marks"] || []) end),
           do: rfail("Invalid content for node #{n["type"]}")

    put_content(n, content)
  end

  defp marks_allowed(_nt, []), do: true
  defp marks_allowed(%{mark_set: :all}, _), do: true
  defp marks_allowed(%{mark_set: l}, marks), do: Enum.all?(marks, &(&1["type"] in l))

  # NodeType.compatibleContent: same type, or the start states share a first type.
  defp check_join(main, sub, sc) do
    a = sc.nodes[main["type"]].match
    b = sc.nodes[sub["type"]].match

    ok =
      main["type"] == sub["type"] or
        (a != nil and b != nil and not MapSet.disjoint?(a.first, b.first))

    unless ok, do: rfail("Cannot join #{sub["type"]} onto #{main["type"]}")
  end

  def replace(doc, from, to, {_content, os, oe} = slice, sc) do
    rf = resolve(doc, from, sc)
    rt = resolve(doc, to, sc)
    if os > rf.depth, do: rfail("Inserted content deeper than insertion position")
    if rf.depth - os != rt.depth - oe, do: rfail("Inconsistent open depths")
    replace_outer(rf, rt, slice, 0, sc)
  end

  defp replace_outer(rf, rt, {content, os, oe} = slice, depth, sc) do
    i = index(rf, depth)
    n = node(rf, depth)

    cond do
      i == index(rt, depth) and depth < rf.depth - os ->
        inner = replace_outer(rf, rt, slice, depth + 1, sc)
        put_content(n, List.replace_at(n["content"], i, inner))

      content == [] ->
        close(n, replace_two_way(rf, rt, depth, sc), sc)

      os == 0 and oe == 0 and rf.depth == depth and rt.depth == depth ->
        p = parent(rf)
        kids = p["content"] || []
        cs = content_size(kids, sc)
        close(p, from_array(cut(kids, 0, rf.parent_offset, sc) ++ content ++ cut(kids, rt.parent_offset, cs, sc)), sc)

      true ->
        {s, e} = prepare_slice(slice, rf, sc)
        close(n, replace_three_way(rf, s, e, rt, depth, sc), sc)
    end
  end

  defp joinable(before, aft, depth, sc) do
    n = node(before, depth)
    check_join(n, node(aft, depth), sc)
    n
  end

  defp add_range(rs, re, depth, acc) do
    n = node(re || rs, depth)
    kids = n["content"] || []
    end_index = if re, do: index(re, depth), else: length(kids)

    {start_index, acc} =
      if rs do
        si = index(rs, depth)

        cond do
          rs.depth > depth -> {si + 1, acc}
          text_offset(rs) > 0 -> {si + 1, add_node(node_after(rs), acc)}
          true -> {si, acc}
        end
      else
        {0, acc}
      end

    acc =
      if end_index > start_index,
        do: kids |> Enum.slice(start_index, end_index - start_index) |> Enum.reduce(acc, &add_node/2),
        else: acc

    if re && re.depth == depth && text_offset(re) > 0, do: add_node(node_before(re), acc), else: acc
  end

  defp replace_three_way(rf, s, e, rt, depth, sc) do
    open_start = rf.depth > depth && joinable(rf, s, depth + 1, sc)
    open_end = rt.depth > depth && joinable(e, rt, depth + 1, sc)
    acc = add_range(nil, rf, depth, [])

    acc =
      if open_start && open_end && index(s, depth) == index(e, depth) do
        check_join(open_start, open_end, sc)
        add_node(close(open_start, replace_three_way(rf, s, e, rt, depth + 1, sc), sc), acc)
      else
        acc = if open_start, do: add_node(close(open_start, replace_two_way(rf, s, depth + 1, sc), sc), acc), else: acc
        acc = add_range(s, e, depth, acc)
        if open_end, do: add_node(close(open_end, replace_two_way(e, rt, depth + 1, sc), sc), acc), else: acc
      end

    acc |> then(&add_range(rt, nil, depth, &1)) |> Enum.reverse()
  end

  defp replace_two_way(rf, rt, depth, sc) do
    acc = add_range(nil, rf, depth, [])

    acc =
      if rf.depth > depth do
        t = joinable(rf, rt, depth + 1, sc)
        add_node(close(t, replace_two_way(rf, rt, depth + 1, sc), sc), acc)
      else
        acc
      end

    add_range(rt, nil, depth, acc) |> Enum.reverse()
  end

  defp prepare_slice({content, os, oe}, ra, sc) do
    extra = ra.depth - os
    p = node(ra, extra)
    n = Enum.reduce((extra - 1)..0//-1, put_content(p, content), fn i, acc -> put_content(node(ra, i), [acc]) end)
    cs = content_size(n["content"] || [], sc)
    sc = %{sc | top: nil}
    {resolve(n, os + extra, sc), resolve(n, cs - oe - extra, sc)}
  end

  # Node.slice(from, to) -> {content, openStart, openEnd}
  def slice(doc, from, to, sc) do
    if from == to do
      {[], 0, 0}
    else
      rf = resolve(doc, from, sc)
      rt = resolve(doc, to, sc)
      d = shared_depth(rf, to, sc)
      st = start(rf, d)
      content = cut(node(rf, d)["content"] || [], rf.pos - st, rt.pos - st, sc)
      {content, rf.depth - d, rt.depth - d}
    end
  end

  # ---------------------------------------------------------------- marks

  defp mark_eq(a, b), do: a["type"] == b["type"] and (a["attrs"] || %{}) == (b["attrs"] || %{})

  defp excludes(sc, t, other) do
    case sc.marks[t].excludes do
      :all -> true
      l -> other in l
    end
  end

  def add_to_set(mark, set, sc) do
    t = mark["type"]
    rank = sc.marks[t].rank

    Enum.reduce_while(Enum.with_index(set), {nil, false}, fn {other, i}, {copy, placed} ->
      ot = other["type"]

      cond do
        mark_eq(mark, other) ->
          {:halt, :same}

        excludes(sc, t, ot) ->
          {:cont, {copy || Enum.take(set, i), placed}}

        excludes(sc, ot, t) ->
          {:halt, :same}

        true ->
          {copy, placed} =
            if not placed and sc.marks[ot].rank > rank,
              do: {(copy || Enum.take(set, i)) ++ [mark], true},
              else: {copy, placed}

          {:cont, {if(copy, do: copy ++ [other], else: nil), placed}}
      end
    end)
    |> case do
      :same -> set
      {copy, placed} -> (copy || set) |> then(&if(placed, do: &1, else: &1 ++ [mark]))
    end
  end

  defp remove_from_set(mark, set), do: Enum.reject(set, &mark_eq(&1, mark))

  defp allows_mark(parent, mt, sc) do
    case sc.nodes[parent["type"]].mark_set do
      :all -> true
      l -> mt in l
    end
  end

  defp map_fragment(kids, f, parent, sc) do
    kids
    |> Enum.map(fn c ->
      cond do
        (c["content"] || []) != [] -> put_content(c, map_fragment(c["content"], f, c, sc))
        sc.nodes[c["type"]].inline -> f.(c, parent)
        true -> c
      end
    end)
    |> from_array()
  end

  # ---------------------------------------------------------------- steps

  # Step.apply on a step as JSON: {:ok, root} or {:error, message}.
  def apply_step(doc, step, sc) do
    {:ok, do_step(doc, step, sc)}
  rescue
    e -> {:error, Exception.message(e)}
  catch
    {:fail, msg} -> {:error, msg}
  end

  def read_slice(nil, _sc), do: {[], 0, 0}

  def read_slice(s, sc),
    do: {Enum.map(s["content"] || [], &norm_node(&1, sc)), s["openStart"] || 0, s["openEnd"] || 0}

  defp do_step(doc, %{"stepType" => "replace"} = s, sc) do
    from = s["from"]
    to = s["to"]
    if s["structure"] && content_between(doc, from, to, sc), do: rfail("Structure replace would overwrite content")
    replace(doc, from, to, read_slice(s["slice"], sc), sc)
  end

  defp do_step(doc, %{"stepType" => "replaceAround"} = s, sc) do
    %{"from" => from, "to" => to, "gapFrom" => gf, "gapTo" => gt, "insert" => ins} = s

    if s["structure"] && (content_between(doc, from, gf, sc) || content_between(doc, gt, to, sc)),
      do: rfail("Structure gap-replace would overwrite content")

    {gap, gos, goe} = slice(doc, gf, gt, sc)
    if gos != 0 or goe != 0, do: rfail("Gap is not a flat range")
    {c, os, oe} = read_slice(s["slice"], sc)
    replace(doc, from, to, {insert_into(c, ins + os, gap, os + 1, oe + 1, nil, sc), os, oe}, sc)
  end

  defp do_step(doc, %{"stepType" => "addMark", "from" => from, "to" => to, "mark" => m}, sc) do
    m = norm_mark(m, sc)
    {c, os, oe} = slice(doc, from, to, sc)
    rf = resolve(doc, from, sc)
    p = node(rf, shared_depth(rf, to, sc))

    c =
      map_fragment(
        c,
        fn n, par ->
          if not sc.nodes[n["type"]].atom or not allows_mark(par, m["type"], sc),
            do: n,
            else: put_marks(n, add_to_set(m, n["marks"] || [], sc))
        end,
        p,
        sc
      )

    replace(doc, from, to, {c, os, oe}, sc)
  end

  defp do_step(doc, %{"stepType" => "removeMark", "from" => from, "to" => to, "mark" => m}, sc) do
    m = norm_mark(m, sc)
    {c, os, oe} = slice(doc, from, to, sc)
    rf = resolve(doc, from, sc)
    p = node(rf, shared_depth(rf, to, sc))
    c = map_fragment(c, fn n, _ -> put_marks(n, remove_from_set(m, n["marks"] || [])) end, p, sc)
    replace(doc, from, to, {c, os, oe}, sc)
  end

  defp do_step(doc, %{"stepType" => "attr", "pos" => pos, "attr" => a, "value" => v}, sc) do
    n = node_at(doc, pos, sc) || rfail("No node at attribute step's position")
    n2 = n |> Map.put("attrs", Map.put(n["attrs"] || %{}, a, v)) |> emptied(sc)
    replace(doc, pos, pos + 1, {[n2], 0, if(leaf?(n, sc), do: 0, else: 1)}, sc)
  end

  defp do_step(doc, %{"stepType" => "docAttr", "attr" => a, "value" => v}, _sc),
    do: Map.put(doc, "attrs", Map.put(doc["attrs"] || %{}, a, v))

  defp do_step(doc, %{"stepType" => t, "pos" => pos, "mark" => m}, sc) when t in ["addNodeMark", "removeNodeMark"] do
    m = norm_mark(m, sc)
    n = node_at(doc, pos, sc) || rfail("No node at mark step's position")
    marks = if t == "addNodeMark", do: add_to_set(m, n["marks"] || [], sc), else: remove_from_set(m, n["marks"] || [])
    replace(doc, pos, pos + 1, {[n |> put_marks(marks) |> emptied(sc)], 0, if(leaf?(n, sc), do: 0, else: 1)}, sc)
  end

  defp node_at(doc, pos, sc) do
    r = resolve(doc, pos, sc)
    p = parent(r)
    if text_offset(r) == 0, do: Enum.at(p["content"] || [], index(r, r.depth)), else: nil
  end

  defp content_between(doc, from, to, sc) do
    rf = resolve(doc, from, sc)
    {depth, dist} = climb(rf, rf.depth, to - from)

    if dist > 0 do
      next = Enum.at(node(rf, depth)["content"] || [], index_after(rf, depth))
      descend(next, dist, sc)
    else
      false
    end
  end

  defp climb(rf, depth, dist) do
    if dist > 0 and depth > 0 and index_after(rf, depth) == length(node(rf, depth)["content"] || []),
      do: climb(rf, depth - 1, dist - 1),
      else: {depth, dist}
  end

  defp descend(_n, 0, _sc), do: false
  defp descend(nil, _d, _sc), do: true

  defp descend(n, d, sc) do
    if text?(n) or leaf?(n, sc), do: true, else: descend(List.first(n["content"] || []), d - 1, sc)
  end

  # Slice.insertAt -> insertInto, with its canReplace check.
  defp insert_into(content, dist, insert, os, oe, parent, sc) do
    {index, offset} = find_index(content, dist, 0, 0, sc)
    child = Enum.at(content, index)

    if offset == dist or (child && text?(child)) do
      {a, b} = Enum.split(content, index)

      if parent && os <= 0 && oe <= 0 do
        nt = sc.nodes[parent["type"]]
        types = Enum.map(a ++ insert ++ b, & &1["type"])

        unless ContentExpr.valid?(nt.match, types) and Enum.all?(insert, &marks_allowed(nt, &1["marks"] || [])),
          do: rfail("Content does not fit in gap")
      end

      cs = content_size(content, sc)
      from_array(cut(content, 0, dist, sc) ++ insert ++ cut(content, dist, cs, sc))
    else
      inner =
        insert_into(
          child["content"] || [],
          dist - offset - 1,
          insert,
          if(index == 0, do: os - 1, else: 0),
          if(index == length(content) - 1, do: oe - 1, else: 0),
          child,
          sc
        )

      List.replace_at(content, index, put_content(child, inner))
    end
  end
end
