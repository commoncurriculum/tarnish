defmodule Tarnish.RuntimeTest do
  use ExUnit.Case, async: false

  @sample_spec %{
    "schema" => %{
      "nodes" => %{
        "doc" => %{"content" => "block+"},
        "paragraph" => %{"group" => "block", "content" => "inline*"},
        "heading" => %{
          "group" => "block",
          "content" => "inline*",
          "attrs" => %{"level" => %{"default" => 1}}
        },
        "text" => %{"group" => "inline"}
      },
      "marks" => %{
        "strong" => %{},
        "link" => %{"attrs" => %{"href" => %{}}}
      }
    },
    "toDOM" => %{
      "nodes" => %{
        "paragraph" => ["p", 0],
        "heading" => ["h${level}", 0]
      },
      "marks" => %{
        "strong" => ["strong", 0],
        "link" => ["a", %{"href" => %{"$attr" => "href"}}, 0]
      }
    },
    "parseDOM" => %{
      "nodes" => %{
        "paragraph" => [%{"tag" => "p"}],
        "heading" => [
          %{"tag" => "h1", "attrs" => %{"level" => 1}},
          %{"tag" => "h2", "attrs" => %{"level" => 2}}
        ]
      },
      "marks" => %{
        "strong" => [%{"tag" => "strong"}, %{"tag" => "b"}],
        "link" => [
          %{
            "tag" => "a[href]",
            "getAttrs" => %{"extract" => %{"href" => %{"attr" => "href"}}}
          }
        ]
      }
    }
  }

  test "Tarnish.Html compiles dynamic schemas at runtime with zero app Rust" do
    engine = Tarnish.Html.compile!(@sample_spec)
    schema = Tarnish.Html.schema(engine)
    assert is_reference(schema)

    html = ~s(<h2>Intro</h2><p>Read <b>this</b> and <a href="https://example.com">docs</a>.</p>)
    assert {:ok, doc} = Tarnish.Html.parse(engine, html)

    expected =
      ~s(<h2>Intro</h2><p>Read <strong>this</strong> and <a href="https://example.com">docs</a>.</p>)

    assert {:ok, ^expected} = Tarnish.Html.to_html(engine, doc)

    # Batch parallel Rust serialization
    docs = List.duplicate(doc, 10)
    assert List.duplicate({:ok, expected}, 10) == Tarnish.Html.to_html_batch(engine, docs)

    # Compiled schema works directly with Tarnish.Node and Tarnish.Transform
    {:ok, node} = Tarnish.Node.from_json(schema, doc)
    assert Tarnish.Node.text_content(node) == "IntroRead this and docs."
  end

  test "Tarnish.Runtime boots a JS bundle, introspects schema into native Rust, and runs custom ops in-process" do
    if Tarnish.Runtime.available?() do
      bundle = """
      const schema = {
        topNodeType: { name: "doc" },
        nodes: {
          doc: { spec: { content: "block+" } },
          paragraph: {
            spec: {
              group: "block",
              content: "inline*",
              toDOM() { return ["p", 0]; },
              parseDOM: [{ tag: "p" }]
            }
          },
          heading: {
            spec: {
              group: "block",
              content: "inline*",
              attrs: { level: { default: 1 } },
              toDOM(node) { return ["h" + node.attrs.level, 0]; },
              parseDOM: [{ tag: "h2", attrs: { level: 2 } }]
            }
          },
          text: { spec: { group: "inline" } }
        },
        marks: {
          strong: {
            spec: {
              toDOM() { return ["strong", 0]; },
              parseDOM: [{ tag: "strong" }]
            }
          }
        }
      };
      globalThis.TarnishApp = {
        schema,
        dispatch(op, input, opts) {
          if (op === "custom") return { got: input, opts: opts ?? null };
          throw new Error("unexpected JS call: " + op);
        }
      };
      """

      {:ok, pid} = Tarnish.Runtime.start_link(name: :test_tarnish_rt, code: bundle, size: 2)
      on_exit(fn -> if Process.alive?(pid), do: GenServer.stop(pid) end)

      rep = Tarnish.Runtime.report(:test_tarnish_rt)
      assert rep["has_native_html"] == true
      assert rep["full_native_to_dom"] == true
      assert rep["unsupported_to_dom"] == []

      doc = %{
        "type" => "doc",
        "content" => [
          %{
            "type" => "heading",
            "attrs" => %{"level" => 2},
            "content" => [%{"type" => "text", "text" => "Hello"}]
          },
          %{
            "type" => "paragraph",
            "content" => [
              %{"type" => "text", "text" => "World", "marks" => [%{"type" => "strong"}]}
            ]
          }
        ]
      }

      # Runs 100% in native Rust HtmlWriter (JS dispatch throws if touched!)
      assert {:ok, "<h2>Hello</h2><p><strong>World</strong></p>"} =
               Tarnish.Runtime.call("serializeHTML", doc, pool: :test_tarnish_rt)

      # Custom JS ops run in-process in JSC
      assert {:ok, %{"got" => %{"a" => 1}, "opts" => %{"flag" => true}}} =
               Tarnish.Runtime.call("custom", %{"a" => 1},
                 pool: :test_tarnish_rt,
                 options: %{"flag" => true}
               )

      # Batch dispatch across worker pool
      batch =
        Tarnish.Runtime.each(List.duplicate({"serializeHTML", doc}, 8), pool: :test_tarnish_rt)

      assert batch == List.duplicate({:ok, "<h2>Hello</h2><p><strong>World</strong></p>"}, 8)
    end
  end

  test "Tarnish.Articulated runs full cold read -> edit -> apply -> HTML loop in pure Rust" do
    engine = Tarnish.Html.compile!(@sample_spec)
    schema = Tarnish.Html.schema(engine)

    doc = %{
      "type" => "doc",
      "content" => [
        %{
          "type" => "heading",
          "attrs" => %{"level" => 2},
          "content" => [%{"type" => "text", "text" => "Intro"}]
        },
        %{"type" => "paragraph", "content" => [%{"type" => "text", "text" => "Read carefully."}]}
      ]
    }

    state =
      Jason.encode!(%{
        bunchIds: ["base.0"],
        signedCounts: [24],
        startCounterDeltas: [],
        startCounterValues: []
      })

    assert {:ok, xml} = Tarnish.Articulated.to_xml(schema, doc, state)
    assert xml =~ ~s(<paragraph id="base.0:7">Read carefully.</paragraph>)

    edit = %{
      "op" => "replace",
      "in" => "base.0:7",
      "find" => "carefully",
      "content" => "thoroughly"
    }

    assert {:ok, %{"updates" => updates, "newIds" => []}} =
             Tarnish.Articulated.updates_from_edit(schema, doc, state, edit, "test0")

    assert length(updates) == 1

    assert {:ok,
            %{
              "proseMirror" => %{"json" => after_doc, "articulatedState" => after_state},
              "html" => html
            }} = Tarnish.Articulated.apply_updates_with_html(engine, doc, state, updates)

    assert html == "<h2>Intro</h2><p>Read thoroughly.</p>"

    assert {:ok, %{"conflict" => _}} =
             Tarnish.Articulated.apply_updates(schema, after_doc, after_state, updates)

    bad_edit = %{"op" => "replace", "in" => "base.0:7", "find" => "missing", "content" => "x"}

    assert {:ok, %{"refused" => _}} =
             Tarnish.Articulated.updates_from_edit(schema, doc, state, bad_edit, "test0")
  end
end
