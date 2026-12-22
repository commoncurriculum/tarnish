defmodule Tarnish.CompileOnceTest do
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

  test "Tarnish.Articulated supports all seven Xml.edit ops end-to-end" do
    spec = %{
      "schema" => %{
        "nodes" => %{
          "doc" => %{"content" => "section+"},
          "section" => %{
            "content" => "block+",
            "attrs" => %{"title" => %{"default" => ""}}
          },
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
          "em" => %{}
        }
      },
      "toDOM" => %{
        "nodes" => %{
          "section" => ["section", %{"data-title" => %{"$attr" => "title"}}, 0],
          "paragraph" => ["p", 0],
          "heading" => ["h${level}", 0]
        },
        "marks" => %{
          "strong" => ["strong", 0],
          "em" => ["em", 0]
        }
      },
      "parseDOM" => %{"nodes" => %{}, "marks" => %{}}
    }

    engine = Tarnish.Html.compile!(spec)
    schema = Tarnish.Html.schema(engine)

    doc = %{
      "type" => "doc",
      "content" => [
        %{
          "type" => "section",
          "attrs" => %{"title" => "A"},
          "content" => [
            %{"type" => "paragraph", "content" => [%{"type" => "text", "text" => "Hello world"}]},
            %{"type" => "paragraph", "content" => [%{"type" => "text", "text" => "Second line"}]}
          ]
        }
      ]
    }

    state =
      Jason.encode!(%{
        bunchIds: ["base.0"],
        signedCounts: [28],
        startCounterDeltas: [],
        startCounterValues: []
      })

    step = fn {d, s}, edit, prefix ->
      assert {:ok, %{"updates" => updates}} =
               Tarnish.Articulated.updates_from_edit(schema, d, s, edit, prefix)

      assert {:ok, %{"proseMirror" => %{"json" => d2, "articulatedState" => s2}, "html" => html}} =
               Tarnish.Articulated.apply_updates_with_html(engine, d, s, updates)

      assert {:ok, xml} = Tarnish.Articulated.to_xml(schema, d2, s2)
      {{d2, s2}, xml, html}
    end

    # 1. replace with inline XML mark
    {acc, xml, html} =
      step.(
        {doc, state},
        %{
          "op" => "replace",
          "in" => "base.0:1",
          "find" => "world",
          "content" => "<strong>Rust</strong>"
        },
        "e1"
      )

    assert xml =~ "Hello <strong>Rust</strong>"
    assert html =~ "<p>Hello <strong>Rust</strong></p>"

    # 2. mark add
    {acc, xml, _} =
      step.(
        acc,
        %{
          "op" => "mark",
          "in" => "base.0:1",
          "find" => "Hello",
          "action" => "add",
          "mark" => "em"
        },
        "e2"
      )

    assert xml =~ "<em>Hello</em>"

    # 3. set (retype paragraph -> heading level 2)
    {acc, xml, html} =
      step.(
        acc,
        %{
          "op" => "set",
          "ids" => ["base.0:1"],
          "type" => "heading",
          "attrs" => [%{"name" => "level", "value" => "2"}]
        },
        "e3"
      )

    assert xml =~ ~s(<heading )
    assert html =~ "<h2>"

    # 4. insert after
    {acc, xml, _} =
      step.(
        acc,
        %{
          "op" => "insert",
          "at" => "after",
          "id" => "base.0:14",
          "content" => "<paragraph>Third line</paragraph>"
        },
        "e4"
      )

    assert xml =~ "Third line"

    [_, third_id] = Regex.run(~r/<paragraph id="([^"]+)">Third line/, xml)

    # 5. join
    {acc, xml, _} =
      step.(
        acc,
        %{
          "op" => "join",
          "first" => "base.0:14",
          "second" => third_id,
          "separator" => " / "
        },
        "e5"
      )

    assert xml =~ "Second line / Third line"

    # 6. split
    {acc, xml, _} =
      step.(
        acc,
        %{
          "op" => "split",
          "before" => "base.0:14",
          "into" => ~s(<section title="B"></section>)
        },
        "e6"
      )

    assert xml =~ ~s(title="B")

    # 7. delete + rewrite (ID-preserving)
    {acc, xml, _} = step.(acc, %{"op" => "delete", "ids" => ["base.0:0"]}, "e7")
    refute xml =~ ~s(title="A")

    [_, section_b_id] = Regex.run(~r/<section id="([^"]+)" title="B"/, xml)

    {_acc, xml, html} =
      step.(
        acc,
        %{
          "op" => "rewrite",
          "content" =>
            ~s(<section id="#{section_b_id}" title="Final"><paragraph>Done</paragraph></section>)
        },
        "e8"
      )

    assert xml =~ ~s(id="#{section_b_id}")
    assert xml =~ ~s(title="Final")
    assert html == ~s(<section data-title="Final"><p>Done</p></section>)
  end

  test "Tarnish.Articulated supports raw JSON binaries and opaque handle pipelines" do
    spec_json = Jason.encode!(@sample_spec)
    engine = Tarnish.Html.compile!(spec_json)
    schema = Tarnish.Html.schema(engine)

    doc_json =
      Jason.encode!(%{
        "type" => "doc",
        "content" => [
          %{"type" => "paragraph", "content" => [%{"type" => "text", "text" => "Alpha beta"}]}
        ]
      })

    state =
      Jason.encode!(%{
        bunchIds: ["base.0"],
        signedCounts: [12],
        startCounterDeltas: [],
        startCounterValues: []
      })

    # Raw JSON binary directly to Tarnish.Html.to_html
    assert {:ok, "<p>Alpha beta</p>"} = Tarnish.Html.to_html(engine, doc_json)

    # Open once, run XML -> edit -> apply -> HTML -> raw JSON dump without re-parsing
    assert {:ok, handle} = Tarnish.Articulated.open(schema, doc_json, state)
    assert {:ok, xml} = Tarnish.Articulated.doc_to_xml(schema, handle)
    assert xml =~ ~s(<paragraph id="base.0:0">Alpha beta</paragraph>)

    edit_json =
      Jason.encode!(%{
        "op" => "replace",
        "in" => "base.0:0",
        "find" => "beta",
        "content" => "<strong>gamma</strong>"
      })

    assert {:ok, %{"updates" => updates}} =
             Tarnish.Articulated.doc_updates_from_edit(schema, handle, edit_json, "h1")

    assert {:ok, handle2} = Tarnish.Articulated.doc_apply_updates(schema, handle, updates)
    assert {:conflict, _} = Tarnish.Articulated.doc_apply_updates(schema, handle2, updates)

    assert {:ok, "<p>Alpha <strong>gamma</strong></p>"} =
             Tarnish.Articulated.doc_to_html(engine, handle2)

    {raw_doc, raw_state} = Tarnish.Articulated.doc_dump(handle2, raw_json: true)
    assert is_binary(raw_doc)
    assert is_binary(raw_state)
    assert {:ok, "<p>Alpha <strong>gamma</strong></p>"} = Tarnish.Html.to_html(engine, raw_doc)
  end

  test "Tarnish.Articulated refuses untrusted newBlockAttrs, auto-mints policy ObjectIds, and isolates batch/handle errors" do
    spec = %{
      "schema" => %{
        "nodes" => %{
          "doc" => %{"content" => "(card | leafCard)+"},
          "card" => %{
            "content" => "cardTitle paragraph+",
            "attrs" => %{"id" => %{"default" => nil}}
          },
          "cardTitle" => %{"content" => "inline*"},
          "leafCard" => %{"atom" => true, "attrs" => %{"id" => %{"default" => nil}}},
          "paragraph" => %{"content" => "inline*"},
          "text" => %{"group" => "inline"}
        },
        "marks" => %{}
      },
      "toDOM" => %{
        "nodes" => %{
          "card" => ["div", 0],
          "cardTitle" => ["h3", 0],
          "leafCard" => ["hr"],
          "paragraph" => ["p", 0]
        },
        "marks" => %{}
      },
      "parseDOM" => %{"nodes" => %{}, "marks" => %{}},
      "managedBlockAttrs" => %{"card" => ["id"]},
      "newBlockIdTypes" => ["card"],
      "uniqueObjectIdAttr" => "id"
    }

    engine = Tarnish.Html.compile!(spec)
    schema = Tarnish.Html.schema(engine)

    other_engine =
      Tarnish.Html.compile!(%{
        "schema" => %{
          "nodes" => %{
            "doc" => %{"content" => "paragraph+"},
            "paragraph" => %{"content" => "inline*"},
            "text" => %{"group" => "inline"}
          },
          "marks" => %{}
        },
        "toDOM" => %{"nodes" => %{"paragraph" => ["p", 0]}, "marks" => %{}},
        "parseDOM" => %{"nodes" => %{}, "marks" => %{}}
      })

    orig_id = "507f1f77bcf86cd799439011"

    doc = %{
      "type" => "doc",
      "content" => [
        %{
          "type" => "card",
          "attrs" => %{"id" => orig_id},
          "content" => [
            %{"type" => "cardTitle", "content" => [%{"type" => "text", "text" => "First"}]},
            %{"type" => "paragraph", "content" => [%{"type" => "text", "text" => "Body one"}]}
          ]
        },
        %{"type" => "leafCard", "attrs" => %{"id" => "leaf-1"}}
      ]
    }

    state =
      Jason.encode!(%{
        bunchIds: ["base.0"],
        signedCounts: [20],
        startCounterDeltas: [],
        startCounterValues: []
      })

    assert {:ok, handle} = Tarnish.Articulated.open(schema, doc, state)

    # Cross-schema handle use must return an error.
    assert {:error, msg} = Tarnish.Articulated.doc_to_html(other_engine, handle)
    assert msg =~ "different schema"

    # Invalid doc structure (empty doc violating `(card | leafCard)+`) must return {:error, _}.
    assert {:error, _} =
             Tarnish.Articulated.open(schema, %{"type" => "doc", "content" => []}, "{}")

    assert {:ok, ["<p>Body one</p>", nil]} =
             Tarnish.Articulated.doc_children_to_html(engine, handle, %{"card" => 1})

    # Untrusted `newBlockAttrs` in edit JSON must be refused.
    forged_edit = %{
      "op" => "insert",
      "at" => "after",
      "id" => "base.0:0",
      "content" => "<card><cardTitle>Second</cardTitle><paragraph>Body two</paragraph></card>",
      "newBlockAttrs" => %{
        "card" => [%{"id" => "507f1f77bcf86cd799439022"}]
      }
    }

    assert {:ok, %{"refused" => refused}} =
             Tarnish.Articulated.doc_updates_from_edit(engine, handle, forged_edit, "nb0")

    assert refused =~ "newBlockAttrs"

    # Policy-driven `newBlockIdTypes` automatically mints unique lowercase 24-hex ObjectIds.
    edit = %{
      "op" => "insert",
      "at" => "after",
      "id" => "base.0:0",
      "content" =>
        "<card><cardTitle>Second</cardTitle><paragraph>Body two</paragraph></card>" <>
          "<card><cardTitle>Third</cardTitle><paragraph>Body three</paragraph></card>"
    }

    assert {:ok, %{"updates" => updates}} =
             Tarnish.Articulated.doc_updates_from_edit(engine, handle, edit, "nb1")

    assert {:ok, handle2} = Tarnish.Articulated.doc_apply_updates(engine, handle, updates)

    assert {:ok, ["<p>Body one</p>", "<p>Body two</p>", "<p>Body three</p>", nil]} =
             Tarnish.Articulated.doc_children_to_html(engine, handle2, %{"card" => 1})

    {after_doc, _state} = Tarnish.Articulated.doc_dump(handle2)
    [id1, id2, id3, id4] = Enum.map(after_doc["content"], & &1["attrs"]["id"])
    assert id1 == orig_id
    assert Regex.match?(~r/^[0-9a-f]{24}$/, id2)
    assert Regex.match?(~r/^[0-9a-f]{24}$/, id3)
    assert length(Enum.uniq([id1, id2, id3])) == 3
    assert id4 == "leaf-1"

    # Batch NIFs isolate per-item decode errors without aborting valid siblings.
    batch_results =
      Tarnish.Articulated.to_xml_batch(engine, [
        {doc, state},
        {:not_a_json_doc, state}
      ])

    assert [{:ok, xml}, {:error, _}] = batch_results
    assert xml =~ "Body one"
  end

  test "Tarnish.Html compiles ArticulatedPolicy and HtmlOptions once at boot" do
    spec = %{
      "schema" => %{
        "nodes" => %{
          "doc" => %{"content" => "card+"},
          "card" => %{
            "content" => "cardTitle block+",
            "attrs" => %{"id" => %{"default" => nil}}
          },
          "cardTitle" => %{"content" => "inline*"},
          "paragraph" => %{"group" => "block", "content" => "inline*"},
          "heading" => %{
            "group" => "block",
            "content" => "inline*",
            "attrs" => %{"level" => %{"default" => 1}}
          },
          "flatListItemBullet" => %{
            "group" => "block",
            "content" => "inline*",
            "attrs" => %{"indent" => %{"hasDefault" => true}}
          },
          "text" => %{"group" => "inline"}
        },
        "marks" => %{
          "link" => %{"attrs" => %{"href" => %{}}}
        }
      },
      "toDOM" => %{
        "nodes" => %{
          "card" => ["div", 0],
          "cardTitle" => ["h3", 0],
          "paragraph" => ["p", 0],
          "heading" => ["h${level}", 0],
          "flatListItemBullet" => ["li", 0]
        },
        "marks" => %{
          "link" => ["a", %{"href" => %{"$attr" => "href"}}, 0]
        }
      },
      "parseDOM" => %{"nodes" => %{}, "marks" => %{}},
      "htmlOptions" => %{
        "flatLists" => %{
          "flatListItemBullet" => %{"tag" => "ul", "listStyleType" => "disc", "task" => false}
        },
        "trailingBreak" => %{
          "html" => ~s(<br data-external-trailing-break="">),
          "emptyFallbackHtml" => ~s(<p><br data-external-trailing-break=""></p>)
        },
        "childrenSkipFirst" => %{"card" => 1},
        "childrenWrapper" => %{"prefix" => ~s(<div class="tiptap">), "suffix" => "</div>"}
      },
      "managedBlockAttrs" => %{"card" => ["id"]},
      "newBlockIdTypes" => ["card"],
      "uniqueObjectIdAttr" => "id",
      "attrSchemas" => %{
        "nodes" => %{
          "heading" => %{
            "type" => "object",
            "properties" => %{"level" => %{"enum" => [1, 2, 3]}}
          }
        },
        "marks" => %{
          "link" => %{
            "type" => "object",
            "properties" => %{
              "href" => %{
                "type" => "string",
                "not" => %{
                  "pattern" => "^[\\u0000-\\u0020]*[jJ][aA][vV][aA][sS][cC][rR][iI][pP][tT]:"
                }
              }
            }
          }
        }
      }
    }

    engine = Tarnish.Html.compile!(spec)

    orig_id = "507f1f77bcf86cd799439011"

    doc = %{
      "type" => "doc",
      "content" => [
        %{
          "type" => "card",
          "attrs" => %{"id" => orig_id},
          "content" => [
            %{"type" => "cardTitle", "content" => [%{"type" => "text", "text" => "T"}]},
            %{"type" => "paragraph"},
            %{
              "type" => "flatListItemBullet",
              "attrs" => %{"indent" => 0},
              "content" => [%{"type" => "text", "text" => "First"}]
            }
          ]
        }
      ]
    }

    state =
      Jason.encode!(%{
        bunchIds: ["base.0"],
        signedCounts: [14],
        startCounterDeltas: [],
        startCounterValues: []
      })

    # Managed attr `id` is hidden from XML
    assert {:ok, xml} = Tarnish.Articulated.to_xml(engine, doc, state)
    refute xml =~ orig_id

    # Invalid heading level rejected at edit time by compiled attrSchemas
    assert {:ok, %{"refused" => _}} =
             Tarnish.Articulated.updates_from_edit(
               engine,
               doc,
               state,
               %{
                 "op" => "set",
                 "ids" => ["base.0:4"],
                 "type" => "heading",
                 "attrs" => [%{"name" => "level", "value" => "9"}]
               },
               "p1"
             )

    # javascript: URL rejected at edit time by compiled attrSchemas
    assert {:ok, %{"refused" => _}} =
             Tarnish.Articulated.updates_from_edit(
               engine,
               doc,
               state,
               %{
                 "op" => "mark",
                 "in" => "base.0:6",
                 "find" => "First",
                 "action" => "add",
                 "mark" => "link",
                 "attrs" => %{"href" => "javascript:alert(1)"}
               },
               "p2"
             )

    # Inserting a new card auto-generates a 24-hex ObjectId and renders wrapped childrenHtml
    assert {:ok, %{"updates" => updates}} =
             Tarnish.Articulated.updates_from_edit(
               engine,
               doc,
               state,
               %{
                 "op" => "insert",
                 "at" => "after",
                 "id" => "base.0:0",
                 "content" => "<card><cardTitle>Two</cardTitle><paragraph>Body</paragraph></card>"
               },
               "p3"
             )

    assert {:ok,
            %{
              "proseMirror" => %{"json" => after_doc},
              "childrenHtml" => [first_html, second_html]
            }} = Tarnish.Articulated.apply_updates_with_children_html(engine, doc, state, updates)

    [card1, card2] = after_doc["content"]
    assert card1["attrs"]["id"] == orig_id
    assert Regex.match?(~r/^[0-9a-f]{24}$/, card2["attrs"]["id"])
    assert card2["attrs"]["id"] != orig_id

    # Empty paragraph gets trailing <br> and flatList wraps in <ul> inside <div class="tiptap">
    assert first_html ==
             ~s(<div class="tiptap"><p><br data-external-trailing-break=""></p><ul style="margin-bottom: 0; list-style-type: disc;"><li>First</li></ul></div>)

    assert second_html == ~s(<div class="tiptap"><p>Body</p></div>)

    # Duplicate/reused ObjectId via forged update is rejected by uniqueObjectIdAttr
    forged =
      updates
      |> Jason.encode!()
      |> String.replace(card2["attrs"]["id"], orig_id)
      |> Jason.decode!()

    assert forged != updates

    assert {:ok, %{"conflict" => conflict}} =
             Tarnish.Articulated.apply_updates(engine, doc, state, forged)

    assert conflict =~ "duplicate" or conflict =~ "id"
  end

  test "returns {:error, _} for malformed or targetless updates and supports booleanPresence/cssValid/style map" do
    spec = %{
      "schema" => %{
        "nodes" => %{
          "doc" => %{"content" => "card+"},
          "card" => %{
            "content" => "cardTitle paragraph+",
            "attrs" => %{"isPublic" => %{"default" => false}}
          },
          "cardTitle" => %{
            "content" => "inline*",
            "attrs" => %{"color" => %{"default" => "red"}}
          },
          "paragraph" => %{"content" => "inline*"},
          "text" => %{"group" => "inline"}
        },
        "marks" => %{
          "highlight" => %{"attrs" => %{"color" => %{"default" => nil}}}
        }
      },
      "toDOM" => %{
        "nodes" => %{
          "card" => [
            "div",
            %{"data-is-public" => %{"$attr" => "isPublic", "booleanPresence" => true}},
            0
          ],
          "cardTitle" => [
            "h3",
            %{
              "style" => %{
                "$style" => %{
                  "color" => %{
                    "$attr" => "color",
                    "map" => %{"red" => "#ff0000"}
                  }
                }
              }
            },
            0
          ],
          "paragraph" => ["p", 0]
        },
        "marks" => %{
          "highlight" => [
            "mark",
            %{
              "data-color" => %{"$attr" => "color", "cssValid" => true},
              "style" => %{"$style" => %{"background-color" => "color"}}
            },
            0
          ]
        }
      },
      "parseDOM" => %{"nodes" => %{}, "marks" => %{}}
    }

    engine = Tarnish.Html.compile!(spec)

    doc = %{
      "type" => "doc",
      "content" => [
        %{
          "type" => "card",
          "attrs" => %{"isPublic" => true},
          "content" => [
            %{
              "type" => "cardTitle",
              "attrs" => %{"color" => "red"},
              "content" => [%{"type" => "text", "text" => "Title"}]
            },
            %{
              "type" => "paragraph",
              "content" => [
                %{
                  "type" => "text",
                  "text" => "Bad",
                  "marks" => [
                    %{"type" => "highlight", "attrs" => %{"color" => "red; background:url(x)"}}
                  ]
                }
              ]
            }
          ]
        }
      ]
    }

    assert {:ok, html} = Tarnish.Html.to_html(engine, doc)
    assert html =~ ~s(<div data-is-public="">)
    assert html =~ ~s|<h3 style="color: rgb(255, 0, 0);">Title</h3>|
    assert html =~ "<mark>Bad</mark>"

    state =
      Jason.encode!(%{
        bunchIds: ["base.0"],
        signedCounts: [14],
        startCounterDeltas: [],
        startCounterValues: []
      })

    # Malformed update returns {:error, _} (not conflict) on both single and batch
    malformed = [%{"type" => "unknownOp"}]
    assert {:error, _} = Tarnish.Articulated.apply_updates(engine, doc, state, malformed)

    assert [{:error, _}] =
             Tarnish.Articulated.apply_updates_batch(engine, [{doc, state, malformed}])

    # Missing target/expected returns {:error, "updates require original targets and values"}
    targetless = [
      %{
        "type" => "nodeAttr",
        "elementId" => %{"bunchId" => "base.0", "counter" => 0},
        "attr" => "isPublic",
        "value" => false
      }
    ]

    assert {:error, "updates require original targets and values"} =
             Tarnish.Articulated.apply_updates(engine, doc, state, targetless)

    assert [{:error, "updates require original targets and values"}] =
             Tarnish.Articulated.apply_updates_batch(engine, [{doc, state, targetless}])

    # Batch item limit enforced before decoding
    assert_raise ArgumentError, fn ->
      Tarnish.Articulated.to_xml_batch(engine, List.duplicate({doc, state}, 4_097))
    end

    # Dirty HardCap batches accept BigInts, integer map keys, and skewed large-then-small docs
    # without light-scheduler Foresight or external-ETF bounce errors.
    bigint = 10_000_000_000_000_000_000_000

    skewed_doc = %{
      "type" => "doc",
      "content" =>
        List.duplicate(
          %{
            "type" => "card",
            "attrs" => %{"isPublic" => false},
            "content" => [
              %{
                "type" => "cardTitle",
                "attrs" => %{"color" => "red"},
                "content" => [%{"type" => "text", "text" => String.duplicate("x", 10_000)}]
              },
              %{
                "type" => "paragraph",
                "content" => [%{"type" => "text", "text" => String.duplicate("y", 10_000)}]
              }
            ]
          },
          16
        ) ++
          List.duplicate(
            %{
              "type" => "card",
              "attrs" => %{"isPublic" => false},
              "content" => [
                %{
                  "type" => "cardTitle",
                  "attrs" => %{"color" => "red"},
                  "content" => [%{"type" => "text", "text" => "t"}]
                },
                %{"type" => "paragraph"}
              ]
            },
            184
          )
    }

    assert [{:ok, _}] = Tarnish.Html.to_html_batch(engine, [skewed_doc])

    bigint_update = [
      %{
        "type" => "nodeAttr",
        "elementId" => %{"bunchId" => "base.0", "counter" => 0},
        "expected" => %{"value" => true},
        "attr" => "isPublic",
        "value" => %{1 => bigint}
      }
    ]

    assert [{:ok, _}] =
             Tarnish.Articulated.apply_updates_batch(engine, [{doc, state, bigint_update}])

    # Non-JSON docs/edits/updates return {:error, _} consistently on single-item and batch NIFs.
    bad_doc = %{"type" => "doc", "content" => [{:not_json}]}
    assert {:error, _} = Tarnish.Articulated.to_xml(engine, bad_doc, state)
    assert [{:error, _}] = Tarnish.Articulated.to_xml_batch(engine, [{bad_doc, state}])

    # Streaming to_xml and to_xml_batch match handle-based doc_to_xml byte-for-byte.
    assert {:ok, handle} = Tarnish.Articulated.open(engine, doc, state)
    assert {:ok, handle_xml} = Tarnish.Articulated.doc_to_xml(engine, handle)
    assert {:ok, ^handle_xml} = Tarnish.Articulated.to_xml(engine, doc, state)
    assert [{:ok, ^handle_xml}] = Tarnish.Articulated.to_xml_batch(engine, [{doc, state}])

    # Huge unvalidated signedCounts returns {:error, _} cleanly without OOM.
    huge_state =
      Jason.encode!(%{
        bunchIds: ["base.0"],
        signedCounts: [1_000_000_000_000],
        startCounterDeltas: [],
        startCounterValues: []
      })

    assert {:error, _} = Tarnish.Articulated.to_xml(engine, doc, huge_state)

    # Split `]]>` across adjacent equal-mark text nodes escapes identically to doc_to_xml,
    # and atom vs binary mark attrs coalesce identically to doc_to_xml.
    edge_doc = %{
      "type" => "doc",
      "content" => [
        %{
          "type" => "card",
          "attrs" => %{"isPublic" => true},
          "content" => [
            %{
              "type" => "cardTitle",
              "attrs" => %{"color" => "red"},
              "content" => [
                %{"type" => "text", "text" => "]]"},
                %{"type" => "text", "text" => ">"}
              ]
            },
            %{
              "type" => "paragraph",
              "content" => [
                %{
                  "type" => "text",
                  "text" => "a",
                  "marks" => [%{"type" => "highlight", "attrs" => %{"color" => :yellow}}]
                },
                %{
                  "type" => "text",
                  "text" => "b",
                  "marks" => [%{"type" => "highlight", "attrs" => %{"color" => "yellow"}}]
                }
              ]
            }
          ]
        }
      ]
    }

    edge_state =
      Jason.encode!(%{
        bunchIds: ["base.0"],
        signedCounts: [11],
        startCounterDeltas: [],
        startCounterValues: []
      })

    assert {:ok, edge_handle} = Tarnish.Articulated.open(engine, edge_doc, edge_state)
    assert {:ok, edge_handle_xml} = Tarnish.Articulated.doc_to_xml(engine, edge_handle)
    assert {:ok, ^edge_handle_xml} = Tarnish.Articulated.to_xml(engine, edge_doc, edge_state)
    assert edge_handle_xml =~ "]]&gt;"
    assert edge_handle_xml =~ ~s(<highlight color="yellow">ab</highlight>)

    # Non-JSON term inside attrs of an attr-less node is rejected identically to open/3.
    bad_attr_doc = %{
      "type" => "doc",
      "content" => [
        %{
          "type" => "card",
          "attrs" => %{"isPublic" => true},
          "content" => [
            %{
              "type" => "cardTitle",
              "attrs" => %{"color" => "red"},
              "content" => [%{"type" => "text", "text" => "T"}]
            },
            %{
              "type" => "paragraph",
              "attrs" => %{"x" => {:not_json}},
              "content" => [%{"type" => "text", "text" => "hi"}]
            }
          ]
        }
      ]
    }

    assert {:error, _} = Tarnish.Articulated.to_xml(engine, bad_attr_doc, edge_state)

    # Passing keyword opts in the skip_first (5th) arg fails loudly instead of silently dropping opts.
    assert_raise FunctionClauseError, fn ->
      Tarnish.Articulated.apply_updates_with_children_html(
        engine,
        doc,
        state,
        [],
        require_targets: false
      )
    end
  end
end
