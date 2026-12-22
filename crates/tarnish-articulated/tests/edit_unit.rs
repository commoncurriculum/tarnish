//! Unit and regression tests for `tarnish_articulated` edits, replay, IdList, and schema validation.

use tarnish::{Node, Schema, SchemaSpec, Value, json};
use tarnish_articulated::{
    AnchorPolicy, ApplyOptions, ApplyResult, AttrSchemas, EditOptions, EditResult, IdList,
    TargetsPolicy, XmlOptions, apply_updates_atomic, to_xml, updates_from_edit,
};

fn test_schema() -> Schema {
    let spec = SchemaSpec::from_json(&json::json!({
        "nodes": {
            "doc": { "content": "section+" },
            "section": {
                "content": "block+",
                "attrs": {
                    "id": { "default": "" },
                    "title": { "default": "" },
                    "isPublic": { "default": false }
                }
            },
            "paragraph": { "group": "block", "content": "inline*" },
            "codeBlock": { "group": "block", "content": "text*", "code": true },
            "heading": { "group": "block", "content": "inline*", "attrs": { "level": { "default": 1 } } },
            "listItem": { "group": "block", "content": "inline*", "attrs": { "indent": {} } },
            "text": { "group": "inline" }
        },
        "marks": {
            "strong": {},
            "em": {},
            "code": { "excludes": "_" },
            "highlight": { "attrs": { "color": { "default": null } } }
        }
    }))
    .expect("spec");
    Schema::new(spec).expect("schema")
}

fn sample_doc(schema: &Schema) -> (Node<'static>, IdList) {
    let doc_json = json::json!({
        "type": "doc",
        "content": [{
            "type": "section",
            "attrs": { "id": "507f1f77bcf86cd799439011", "title": "A", "isPublic": false },
            "content": [
                { "type": "paragraph", "content": [{ "type": "text", "text": "Hello world" }] },
                { "type": "paragraph", "content": [{ "type": "text", "text": "Second line" }] }
            ]
        }]
    });
    let doc = Node::from_json(schema, &doc_json).expect("doc");
    let n = doc.content().size() as i64;
    let state = json::json!({
        "bunchIds": ["base.0"],
        "signedCounts": [n],
        "startCounterDeltas": [],
        "startCounterValues": []
    });
    let ids = IdList::from_compact_value(&state).expect("ids");
    (doc, ids)
}

fn apply_edit_roundtrip(
    doc: &Node<'static>,
    ids: &IdList,
    edit: Value,
    prefix: &str,
) -> (Node<'static>, IdList, String) {
    let updates = match updates_from_edit(doc, ids, &edit, prefix, &EditOptions::default()) {
        EditResult::Ok { updates, .. } => updates,
        EditResult::Refused { reason } => panic!("edit refused for {edit}: {reason}"),
        other => panic!("unexpected edit result: {other:?}"),
    };
    let (after, after_ids) = match apply_updates_atomic(
        &updates,
        doc,
        ids,
        &ApplyOptions::new()
            .with_anchor(AnchorPolicy::Required)
            .with_targets(TargetsPolicy::Required),
    ) {
        ApplyResult::Ok { doc, id_list } => (doc, id_list),
        ApplyResult::Conflict { reason } => panic!("apply conflicted for {edit}: {reason}"),
        other => panic!("unexpected apply result: {other:?}"),
    };
    let xml = to_xml(&after, &after_ids, &XmlOptions::default()).expect("xml");
    (after, after_ids, xml)
}

#[test]
fn supports_all_xml_edit_ops_including_keep_and_colored_mark_remove() {
    let schema = test_schema();
    let (doc, ids) = sample_doc(&schema);

    let (doc, ids, xml) = apply_edit_roundtrip(
        &doc,
        &ids,
        json::json!({ "op": "replace", "in": "base.0:1", "find": "world", "content": "<strong>Rust</strong>" }),
        "e1",
    );
    assert!(xml.contains("Hello <strong>Rust</strong>"));

    let (doc, ids, xml) = apply_edit_roundtrip(
        &doc,
        &ids,
        json::json!({
            "op": "mark",
            "in": "base.0:1",
            "find": "Hello",
            "action": "add",
            "mark": "highlight",
            "attrs": [{ "name": "color", "value": "#ffff00" }]
        }),
        "e2a",
    );
    assert!(xml.contains("<highlight color=\"#ffff00\">Hello</highlight>"));

    let (doc, ids, xml) = apply_edit_roundtrip(
        &doc,
        &ids,
        json::json!({
            "op": "mark",
            "in": "base.0:1",
            "find": "Hello",
            "action": "remove",
            "mark": "highlight"
        }),
        "e2b",
    );
    assert!(!xml.contains("<highlight"));

    let (doc, ids, xml) = apply_edit_roundtrip(
        &doc,
        &ids,
        json::json!({
            "op": "set",
            "ids": ["base.0:1"],
            "type": "heading",
            "attrs": [{ "name": "level", "value": "2" }]
        }),
        "e3",
    );
    assert!(xml.contains("<heading "));
    assert!(xml.contains("level=\"2\""));

    let (doc, ids, xml) = apply_edit_roundtrip(
        &doc,
        &ids,
        json::json!({ "op": "insert", "at": "after", "id": "base.0:14", "content": "<paragraph>Third line</paragraph>" }),
        "e4",
    );
    assert!(xml.contains("Third line"));

    let third_id = xml
        .lines()
        .find(|l| l.contains("Third line"))
        .and_then(|l| l.split("id=\"").nth(1))
        .and_then(|s| s.split('"').next())
        .expect("third id")
        .to_owned();
    let (doc, ids, xml) = apply_edit_roundtrip(
        &doc,
        &ids,
        json::json!({ "op": "join", "first": "base.0:14", "second": third_id, "separator": " / " }),
        "e5",
    );
    assert!(xml.contains("Second line / Third line"));

    let (doc, ids, xml) = apply_edit_roundtrip(
        &doc,
        &ids,
        json::json!({ "op": "split", "before": "base.0:14", "into": "<section title=\"B\"></section>" }),
        "e6",
    );
    assert!(xml.contains("title=\"B\""));

    let section_b_id = xml
        .lines()
        .find(|l| l.contains("title=\"B\""))
        .and_then(|l| l.split("id=\"").nth(1))
        .and_then(|s| s.split('"').next())
        .expect("section B id")
        .to_owned();

    // Rewrite using <keep id="base.0:14"/> preserves the kept paragraph untouched.
    let (_doc, _ids, xml) = apply_edit_roundtrip(
        &doc,
        &ids,
        json::json!({
            "op": "rewrite",
            "content": format!("<section id=\"{section_b_id}\" title=\"Final\"><keep id=\"base.0:14\"/><paragraph>Done</paragraph></section>")
        }),
        "e8",
    );
    assert!(xml.contains("title=\"Final\""));
    assert!(xml.contains("Second line / Third line"));
    assert!(xml.contains("Done"));
}

#[test]
fn enforces_managed_attrs_attr_schemas_and_adversarial_guards() {
    let schema = test_schema();
    let (doc, ids) = sample_doc(&schema);
    let xml_opts = XmlOptions::from_json(Some(&json::json!({
        "section": ["id", "isPublic"]
    })));
    let attr_schemas = AttrSchemas::from_json(Some(&json::json!({
        "nodes": {
            "section": {
                "type": "object",
                "properties": {
                    "title": { "type": "string" }
                }
            },
            "heading": {
                "type": "object",
                "properties": { "level": { "type": "number", "enum": [1, 2, 3, 4] } },
                "required": ["level"]
            }
        },
        "marks": {}
    })))
    .expect("attr schemas");
    let id_types = vec!["section".to_owned()];

    let edit_opts = EditOptions::new()
        .with_xml_opts(&xml_opts)
        .with_attr_schemas(&attr_schemas)
        .with_new_block_id_types(&id_types);

    // 1. Edit-time refusal of managed attr mutation, including `id`.
    let res = updates_from_edit(
        &doc,
        &ids,
        &json::json!({
            "op": "set",
            "ids": ["base.0:0"],
            "attrs": [{ "name": "isPublic", "value": "true" }]
        }),
        "m1",
        &edit_opts,
    );
    assert!(matches!(res, EditResult::Refused { .. }));

    let res_set_id = updates_from_edit(
        &doc,
        &ids,
        &json::json!({
            "op": "set",
            "ids": ["base.0:0"],
            "attrs": [{ "name": "id", "value": "507f1f77bcf86cd799439099" }]
        }),
        "m1b",
        &edit_opts,
    );
    assert!(
        matches!(res_set_id, EditResult::Refused { .. }),
        "set must refuse mutating managed `id`: {res_set_id:?}"
    );

    // 2. Untrusted `newBlockAttrs` field in edit JSON must be refused.
    let res_forged = updates_from_edit(
        &doc,
        &ids,
        &json::json!({
            "op": "insert",
            "at": "after",
            "id": "base.0:0",
            "content": "<section title=\"New\"><paragraph>Hi</paragraph></section>",
            "newBlockAttrs": { "section": [{ "id": "507f1f77bcf86cd799439022", "isPublic": true }] }
        }),
        "m1c",
        &edit_opts,
    );
    assert!(
        matches!(res_forged, EditResult::Refused { .. }),
        "untrusted newBlockAttrs must be refused: {res_forged:?}"
    );

    // 3. Schema-driven string decoding keeps numeric/boolean/null strings verbatim for string attrs.
    let res_str = updates_from_edit(
        &doc,
        &ids,
        &json::json!({
            "op": "set",
            "ids": ["base.0:0"],
            "attrs": [{ "name": "title", "value": "2026" }]
        }),
        "m1d",
        &edit_opts,
    );
    let EditResult::Ok {
        updates: str_updates,
        ..
    } = res_str
    else {
        panic!("expected title=\"2026\" to succeed as string: {res_str:?}");
    };
    assert_eq!(
        str_updates[0].get("value"),
        Some(&Value::String("2026".into()))
    );

    // 4. Rewrite omitting `title` resets it back to its schema default `""`.
    let res_reset = updates_from_edit(
        &doc,
        &ids,
        &json::json!({
            "op": "rewrite",
            "content": "<section id=\"base.0:0\"><keep id=\"base.0:1\"/><keep id=\"base.0:14\"/></section>"
        }),
        "m1e",
        &edit_opts,
    );
    let EditResult::Ok {
        updates: reset_updates,
        ..
    } = res_reset
    else {
        panic!("expected rewrite default reset to succeed: {res_reset:?}");
    };
    assert_eq!(reset_updates.len(), 1);
    assert_eq!(
        reset_updates[0].get("attr"),
        Some(&Value::String("title".into()))
    );
    assert_eq!(
        reset_updates[0].get("value"),
        Some(&Value::String("".into()))
    );

    // 5. Edit-time refusal of invalid heading level.
    let res = updates_from_edit(
        &doc,
        &ids,
        &json::json!({
            "op": "set",
            "ids": ["base.0:1"],
            "type": "heading",
            "attrs": [{ "name": "level", "value": "9" }]
        }),
        "m2",
        &edit_opts,
    );
    assert!(matches!(res, EditResult::Refused { .. }));

    // 6. Apply-time refusal of nodeAttr mutating managed attr or omitting expected.
    let apply_opts = ApplyOptions::new()
        .with_anchor(AnchorPolicy::Required)
        .with_targets(TargetsPolicy::Required)
        .with_xml_opts(&xml_opts)
        .with_attr_schemas(&attr_schemas)
        .with_unique_object_id_attr("id");

    let forged_managed = vec![json::json!({
        "type": "nodeAttr",
        "elementId": { "bunchId": "base.0", "counter": 0 },
        "expected": { "value": false },
        "attr": "isPublic",
        "value": true
    })];
    assert!(matches!(
        apply_updates_atomic(&forged_managed, &doc, &ids, &apply_opts),
        ApplyResult::Conflict { .. }
    ));

    let missing_expected = vec![json::json!({
        "type": "nodeAttr",
        "elementId": { "bunchId": "base.0", "counter": 0 },
        "attr": "title",
        "value": "Hacked"
    })];
    assert!(matches!(
        apply_updates_atomic(&missing_expected, &doc, &ids, &apply_opts),
        ApplyResult::Conflict { .. }
    ));

    // 7. Inserting a new section automatically generates a fresh valid lowercase 24-hex ObjectId.
    let res = updates_from_edit(
        &doc,
        &ids,
        &json::json!({
            "op": "insert",
            "at": "after",
            "id": "base.0:0",
            "content": "<section title=\"New\"><paragraph>Hi</paragraph></section>"
        }),
        "m3",
        &edit_opts,
    );
    let EditResult::Ok { updates, .. } = res else {
        panic!("expected insert with auto ObjectId to succeed");
    };
    let applied = apply_updates_atomic(&updates, &doc, &ids, &apply_opts);
    assert!(
        matches!(applied, ApplyResult::Ok { .. }),
        "got: {applied:?}"
    );
}

#[test]
fn node_attr_expected_absent_round_trips_and_detects_conflicts() {
    let spec = SchemaSpec::from_json(&json::json!({
        "nodes": {
            "doc": { "content": "item+" },
            "item": {
                "content": "text*",
                "attrs": { "indent": { "hasDefault": true } }
            },
            "text": {}
        },
        "marks": {}
    }))
    .expect("spec");
    let schema = Schema::new(spec).expect("schema");
    let doc = Node::from_json(
        &schema,
        &json::json!({
            "type": "doc",
            "content": [{ "type": "item", "content": [{ "type": "text", "text": "alpha" }] }]
        }),
    )
    .expect("doc");
    let ids = IdList::from_compact_value(&json::json!({
        "bunchIds": ["base.0"],
        "signedCounts": [doc.content().size()],
        "startCounterDeltas": [],
        "startCounterValues": []
    }))
    .expect("ids");

    let edit_opts = EditOptions::new();
    let EditResult::Ok { updates, .. } = updates_from_edit(
        &doc,
        &ids,
        &json::json!({
            "op": "set",
            "ids": ["base.0:0"],
            "attrs": [{ "name": "indent", "value": "2" }]
        }),
        "ea1",
        &edit_opts,
    ) else {
        panic!("expected set indent to produce updates");
    };
    assert_eq!(updates.len(), 1);
    assert_eq!(updates[0]["expected"], json::json!({}));
    assert!(
        updates[0]
            .as_object()
            .is_some_and(|m| !m.contains_key("expectedAbsent"))
    );

    let apply_opts = ApplyOptions::new()
        .with_anchor(AnchorPolicy::Required)
        .with_targets(TargetsPolicy::Required);
    let ApplyResult::Ok { doc: after, .. } =
        apply_updates_atomic(&updates, &doc, &ids, &apply_opts)
    else {
        panic!("expected boxed empty expected update to apply cleanly");
    };
    assert_eq!(
        after
            .node_at(0)
            .expect("node_at")
            .and_then(|n| n.attrs().get("indent").map(|v| v.to_value())),
        Some(json::json!(2))
    );

    // Replaying the same boxed-empty expected update against the already-indented doc must conflict.
    match apply_updates_atomic(&updates, &after, &ids, &apply_opts) {
        ApplyResult::Conflict { reason } => {
            assert!(
                reason.contains("attribute changed: indent"),
                "unexpected conflict reason: {reason}"
            );
        }
        other => panic!("expected Conflict, got: {other:?}"),
    }

    // Omitting expected must conflict under TargetsPolicy::Required.
    let omitted = vec![json::json!({
        "type": "nodeAttr",
        "elementId": { "bunchId": "base.0", "counter": 0 },
        "attr": "indent",
        "value": 2
    })];
    assert!(matches!(
        apply_updates_atomic(&omitted, &doc, &ids, &apply_opts),
        ApplyResult::Conflict { .. }
    ));

    // Unboxed expected values (e.g. number or null) must be rejected.
    for unboxed in [json::json!(1), json::json!(null), json::json!("x")] {
        let bad = vec![json::json!({
            "type": "nodeAttr",
            "elementId": { "bunchId": "base.0", "counter": 0 },
            "expected": unboxed.clone(),
            "attr": "indent",
            "value": 2
        })];
        assert!(
            matches!(
                apply_updates_atomic(&bad, &doc, &ids, &apply_opts),
                ApplyResult::Conflict { .. }
            ),
            "unboxed expected {unboxed} must be rejected"
        );
    }
}

#[test]
fn rejects_excessive_xml_nesting_depth_and_overlapping_id_list_runs() {
    let schema = test_schema();
    let (doc, ids) = sample_doc(&schema);

    let mut deep_xml = String::new();
    for _ in 0..260 {
        deep_xml.push_str("<strong>");
    }
    deep_xml.push('x');
    for _ in 0..260 {
        deep_xml.push_str("</strong>");
    }
    let res = updates_from_edit(
        &doc,
        &ids,
        &json::json!({
            "op": "replace",
            "in": "base.0:1",
            "find": "Hello",
            "content": deep_xml
        }),
        "d1",
        &EditOptions::default(),
    );
    assert!(
        matches!(res, EditResult::Refused { ref reason } if reason.contains("depth")),
        "expected depth refusal, got: {res:?}"
    );

    let overlapping = json::json!({
        "bunchIds": ["b", "b"],
        "signedCounts": [10, 5],
        "startCounterDeltas": [0, -6],
        "startCounterValues": []
    });
    assert!(
        IdList::from_compact_value(&overlapping).is_err(),
        "overlapping IdList runs must be rejected"
    );
}

#[test]
fn enforces_op_set_leaf_retype_id_reservation_and_managed_attr_guards() {
    let spec = SchemaSpec::from_json(&json::json!({
        "nodes": {
            "doc": { "content": "section+", "attrs": { "locked": { "default": false } } },
            "section": {
                "content": "block+",
                "attrs": { "id": { "default": "" }, "title": { "default": "" } }
            },
            "dividerA": { "group": "block", "atom": true, "marks": "_" },
            "dividerB": { "group": "block", "atom": true, "marks": "_" },
            "paragraph": {
                "group": "block",
                "content": "inline*",
                "marks": "_",
                "attrs": { "id": { "default": null }, "secret": { "default": null } }
            },
            "callout": {
                "group": "block",
                "content": "inline*",
                "marks": "_",
                "attrs": { "secret": { "default": "safe" } }
            },
            "text": { "group": "inline" }
        },
        "marks": {
            "strong": {}
        }
    }))
    .expect("spec");
    let schema = Schema::new(spec).expect("schema");
    let doc = Node::from_json(
        &schema,
        &json::json!({
            "type": "doc",
            "content": [{
                "type": "section",
                "attrs": { "id": "507f1f77bcf86cd799439011", "title": "S" },
                "content": [
                    { "type": "dividerA" },
                    { "type": "paragraph", "content": [{ "type": "text", "text": "hi" }] }
                ]
            }]
        }),
    )
    .expect("doc");
    let ids = IdList::from_compact_value(&json::json!({
        "bunchIds": ["base.0"],
        "signedCounts": [doc.content().size()],
        "startCounterDeltas": [],
        "startCounterValues": []
    }))
    .expect("ids");

    // 1. op_set leaf block retype (node_size == 1) works cleanly.
    let EditResult::Ok { updates, .. } = updates_from_edit(
        &doc,
        &ids,
        &json::json!({ "op": "set", "ids": ["base.0:1"], "type": "dividerB" }),
        "leaf1",
        &EditOptions::default(),
    ) else {
        panic!("leaf block retype should succeed");
    };
    let ApplyResult::Ok { doc: after, .. } = apply_updates_atomic(
        &updates,
        &doc,
        &ids,
        &ApplyOptions::new()
            .with_anchor(AnchorPolicy::Required)
            .with_targets(TargetsPolicy::Required),
    ) else {
        panic!("leaf block retype updates should apply");
    };
    assert_eq!(
        after
            .node_at(1)
            .expect("node_at")
            .map(|n| n.node_type().name().to_owned()),
        Some("dividerB".to_owned())
    );

    // 2. op_set refuses mutating block `id` even if not listed in managedBlockAttrs,
    //    and refuses retyping into inline or top node types.
    for bad_edit in [
        json::json!({
            "op": "set",
            "ids": ["base.0:2"],
            "attrs": [{ "name": "id", "value": "forged" }]
        }),
        json::json!({ "op": "set", "ids": ["base.0:2"], "type": "text" }),
        json::json!({ "op": "set", "ids": ["base.0:2"], "type": "doc" }),
    ] {
        assert!(
            matches!(
                updates_from_edit(&doc, &ids, &bad_edit, "bad", &EditOptions::default()),
                EditResult::Refused { .. }
            ),
            "expected refusal for {bad_edit}"
        );
    }

    // 3. Replay refuses retyping paragraph -> callout with a managed `callout.secret` override,
    //    and refuses docAttr mutating a managed doc attribute.
    let xml_opts = XmlOptions::try_from_json(Some(&json::json!({
        "doc": ["locked"],
        "callout": ["secret"]
    })))
    .expect("valid xml_opts");
    let apply_opts = ApplyOptions::new()
        .with_anchor(AnchorPolicy::Required)
        .with_targets(TargetsPolicy::Required)
        .with_xml_opts(&xml_opts);

    let retype_bypass = vec![json::json!({
        "type": "retype",
        "elementId": { "bunchId": "base.0", "counter": 2 },
        "oldType": "paragraph",
        "newType": "callout",
        "attrs": { "secret": "pwned" }
    })];
    assert!(
        matches!(
            apply_updates_atomic(&retype_bypass, &doc, &ids, &apply_opts),
            ApplyResult::Conflict { .. }
        ),
        "retype from unmanaged attr to managed attr must conflict"
    );

    let doc_attr_bypass = vec![json::json!({
        "type": "docAttr",
        "attr": "locked",
        "value": true
    })];
    assert!(
        matches!(
            apply_updates_atomic(&doc_attr_bypass, &doc, &ids, &apply_opts),
            ApplyResult::Conflict { .. }
        ),
        "docAttr mutating managed doc attr must conflict"
    );

    // 4. XmlOptions::try_from_json fails closed on malformed input.
    assert!(XmlOptions::try_from_json(Some(&json::json!("bad"))).is_err());
    assert!(XmlOptions::try_from_json(Some(&json::json!({ "section": "not-array" }))).is_err());
    assert!(XmlOptions::try_from_json(Some(&json::json!({ "section": [123] }))).is_err());
}

#[test]
fn id_list_delete_range_rebuilds_bunch_index_past_threshold() {
    // Build an IdList with >32 runs so bunch_index is active, then delete across runs and insert.
    let mut ids = IdList::from_compact_value(&json::json!({
        "bunchIds": ["b0"],
        "signedCounts": [2],
        "startCounterDeltas": [],
        "startCounterValues": []
    }))
    .expect("ids");
    for i in 1..=50 {
        let prev = ids.at(ids.len() - 1).expect("at");
        let prev_id = tarnish_articulated::ElementId::new(prev.0.to_owned(), prev.1);
        ids.insert_after(
            Some(&prev_id),
            tarnish_articulated::ElementId::new(format!("b{i}"), 0),
            2,
        )
        .expect("insert");
    }
    assert!(ids.run_count() > 32);

    // Delete a range in the middle (splits and coalesces runs), then query and insert relative to it.
    let anchor = ids.at(19).expect("anchor before delete");
    let anchor_id = tarnish_articulated::ElementId::new(anchor.0.to_owned(), anchor.1);
    let deleted = ids.at(25).expect("deleted target");
    let deleted_id = tarnish_articulated::ElementId::new(deleted.0.to_owned(), deleted.1);

    ids.delete_range(20, 40).expect("delete_range");
    assert!(ids.has(&anchor_id));
    assert!(!ids.has(&deleted_id));
    assert_eq!(
        ids.index_of(&anchor_id, tarnish_articulated::Bias::None),
        Some(19)
    );
    ids.insert_after(
        Some(&anchor_id),
        tarnish_articulated::ElementId::new("fresh".to_owned(), 0),
        3,
    )
    .expect("insert_after after delete_range must not panic or corrupt index");
    assert_eq!(ids.len(), 102 - 20 + 3);
}

#[test]
fn populates_nested_json_schema_defaults_preserves_inline_spaces_and_rejects_extra_keys() {
    let spec = SchemaSpec::from_json(&json::json!({
        "nodes": {
            "doc": { "content": "block+" },
            "paragraph": { "group": "block", "content": "inline*" },
            "standard": {
                "group": "block",
                "atom": true,
                "attrs": { "standard": {} }
            },
            "text": { "group": "inline" }
        },
        "marks": {}
    }))
    .expect("spec");
    let schema = Schema::new(spec).expect("schema");
    let doc = Node::from_json(
        &schema,
        &json::json!({
            "type": "doc",
            "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "old" }] }]
        }),
    )
    .expect("doc");
    let ids = IdList::from_compact_value(&json::json!({
        "bunchIds": ["base.0"],
        "signedCounts": [doc.content().size()],
        "startCounterDeltas": [],
        "startCounterValues": []
    }))
    .expect("ids");
    let attr_schemas = AttrSchemas::from_json(Some(&json::json!({
        "nodes": {
            "standard": {
                "type": "object",
                "properties": {
                    "standard": {
                        "type": "object",
                        "properties": {
                            "id": { "type": "string" },
                            "code": { "anyOf": [{ "type": "string" }, { "type": "null" }], "default": null },
                            "grades": { "type": "string", "default": "" }
                        },
                        "required": ["id"]
                    }
                },
                "required": ["standard"]
            }
        }
    })))
    .expect("attr schemas");
    let edit_opts = EditOptions::new().with_attr_schemas(&attr_schemas);

    // 1. Nested JSON Schema defaults populate missing subfields on insert.
    let EditResult::Ok { updates, .. } = updates_from_edit(
        &doc,
        &ids,
        &json::json!({
            "op": "insert",
            "at": "after",
            "id": "base.0:0",
            "content": "<standard standard='{\"id\":\"s1\"}'/>"
        }),
        "std1",
        &edit_opts,
    ) else {
        panic!("expected standard insert to succeed");
    };
    let ApplyResult::Ok { doc: after_std, .. } = apply_updates_atomic(
        &updates,
        &doc,
        &ids,
        &ApplyOptions::new()
            .with_anchor(AnchorPolicy::Required)
            .with_targets(TargetsPolicy::Required)
            .with_attr_schemas(&attr_schemas),
    ) else {
        panic!("expected apply to succeed");
    };
    let std_node = after_std.child(1).expect("standard child");
    assert_eq!(
        std_node.attrs().get("standard").map(|v| v.to_value()),
        Some(json::json!({ "id": "s1", "code": null, "grades": "" }))
    );

    // 2. Whole-block replace without newlines preserves intentional leading/trailing spaces.
    let EditResult::Ok {
        updates: sp_updates,
        ..
    } = updates_from_edit(
        &doc,
        &ids,
        &json::json!({
            "op": "replace",
            "in": "base.0:0",
            "content": " hello "
        }),
        "sp1",
        &edit_opts,
    )
    else {
        panic!("expected spaced replace to succeed");
    };
    let ApplyResult::Ok { doc: after_sp, .. } = apply_updates_atomic(
        &sp_updates,
        &doc,
        &ids,
        &ApplyOptions::new()
            .with_anchor(AnchorPolicy::Required)
            .with_targets(TargetsPolicy::Required),
    ) else {
        panic!("apply spaced replace");
    };
    assert_eq!(
        after_sp.text_content().expect("text").as_str(),
        Some(" hello ")
    );

    // 3. EditOp rejects explicit null optional fields and extra keys inside attrs entries.
    for bad_edit in [
        json::json!({ "op": "replace", "in": "base.0:0", "find": null, "content": "x" }),
        json::json!({ "op": "set", "ids": ["base.0:0"], "type": null, "attrs": [{ "name": "a", "value": "b" }] }),
        json::json!({ "op": "set", "ids": ["base.0:0"], "attrs": [{ "name": "a", "value": "b", "extra": 1 }] }),
    ] {
        assert!(
            matches!(
                updates_from_edit(&doc, &ids, &bad_edit, "bad", &edit_opts),
                EditResult::Refused { .. }
            ),
            "expected refusal for {bad_edit}"
        );
    }

    // 4. Boxed expected rejects extra/unknown keys.
    for bad_expected in [
        json::json!({ "val": 1 }),
        json::json!({ "value": 1, "extra": 2 }),
    ] {
        let bad = vec![json::json!({
            "type": "nodeAttr",
            "elementId": { "bunchId": "base.0", "counter": 0 },
            "expected": bad_expected,
            "attr": "x",
            "value": 1
        })];
        assert!(matches!(
            apply_updates_atomic(
                &bad,
                &doc,
                &ids,
                &ApplyOptions::new().with_targets(TargetsPolicy::Required)
            ),
            ApplyResult::Conflict { .. }
        ));
    }
}

#[test]
fn enforces_inline_xml_parity_retype_guards_union_defaults_and_strict_update_parsing() {
    let spec = SchemaSpec::from_json(&json::json!({
        "nodes": {
            "doc": { "content": "(card | leafCard)+" },
            "card": { "content": "title paragraph+" },
            "leafCard": { "atom": true },
            "title": { "content": "text*", "marks": "" },
            "paragraph": { "content": "text*" },
            "text": {}
        },
        "marks": {
            "bold": {},
            "highlight": { "attrs": { "color": { "default": "yellow" } } }
        }
    }))
    .expect("spec");
    let schema = Schema::new(spec).expect("schema");
    let doc = Node::from_json(
        &schema,
        &json::json!({
            "type": "doc",
            "content": [
                {
                    "type": "card",
                    "content": [
                        { "type": "title", "content": [{ "type": "text", "text": "Heading" }] },
                        { "type": "paragraph", "content": [{ "type": "text", "text": "First" }] },
                        { "type": "paragraph", "content": [{ "type": "text", "text": "Second" }] }
                    ]
                },
                { "type": "leafCard" }
            ]
        }),
    )
    .expect("doc");
    let ids = IdList::from_compact_json_str(&format!(
        r#"{{"bunchIds":["b.0"],"signedCounts":[{}],"startCounterDeltas":[],"startCounterValues":[]}}"#,
        doc.content().size()
    ))
    .expect("ids");
    let edit_opts = EditOptions::new();
    let apply_opts = ApplyOptions::new()
        .with_anchor(AnchorPolicy::Required)
        .with_targets(TargetsPolicy::Required);

    // 1. <text/> is rejected in both replace and insert.
    for bad in [
        json::json!({ "op": "replace", "in": "b.0:10", "content": "hi <text/>" }),
        json::json!({ "op": "insert", "at": "after", "id": "b.0:10", "content": "<paragraph><text/></paragraph>" }),
    ] {
        assert!(matches!(
            updates_from_edit(&doc, &ids, &bad, "e1", &edit_opts),
            EditResult::Refused { .. }
        ));
    }

    // 2. Escaped &#10; edge newlines survive insert and rewrite.
    let EditResult::Ok {
        updates: ins_updates,
        ..
    } = updates_from_edit(
        &doc,
        &ids,
        &json::json!({
            "op": "insert",
            "at": "after",
            "id": "b.0:10",
            "content": "<paragraph>&#10;edge&#10;</paragraph>"
        }),
        "e2",
        &edit_opts,
    )
    else {
        panic!("expected &#10; insert to succeed");
    };
    let ApplyResult::Ok { doc: after_ins, .. } =
        apply_updates_atomic(&ins_updates, &doc, &ids, &apply_opts)
    else {
        panic!("expected &#10; insert to apply");
    };
    let inserted_para = after_ins
        .child(0)
        .expect("card")
        .child(2)
        .expect("inserted paragraph");
    assert_eq!(
        inserted_para.text_content().expect("text").as_str(),
        Some("\nedge\n")
    );

    // 3. Disallowed marks inside title (marks: ""), escaped schema tags, U+FFFC, and nested conflicting marks are refused.
    for bad in [
        json::json!({ "op": "replace", "in": "b.0:1", "find": "Heading", "content": "<bold>Heading</bold>" }),
        json::json!({ "op": "replace", "in": "b.0:10", "find": "First", "content": "&lt;bold&gt;First&lt;/bold&gt;" }),
        json::json!({ "op": "replace", "in": "b.0:10", "find": "First", "content": "a\u{FFFC}b" }),
        json::json!({ "op": "replace", "in": "b.0:10", "content": "<highlight color=\"red\"><highlight color=\"blue\">x</highlight></highlight>" }),
    ] {
        assert!(
            matches!(
                updates_from_edit(&doc, &ids, &bad, "e3", &edit_opts),
                EditResult::Refused { .. }
            ),
            "expected refusal for {bad}"
        );
    }

    // 4. set retype refuses invalid parent (title -> paragraph) and leaf-to-non-empty (leafCard -> card).
    let leaf_pos = doc.child(0).expect("card").node_size();
    for bad in [
        json::json!({ "op": "set", "ids": ["b.0:1"], "type": "paragraph" }),
        json::json!({ "op": "set", "ids": [format!("b.0:{leaf_pos}")], "type": "card" }),
    ] {
        assert!(
            matches!(
                updates_from_edit(&doc, &ids, &bad, "e4", &edit_opts),
                EditResult::Refused { .. }
            ),
            "expected retype refusal for {bad}"
        );
    }

    // 5. delete deduplicates repeated block IDs.
    assert!(matches!(
        updates_from_edit(
            &doc,
            &ids,
            &json::json!({ "op": "delete", "ids": ["b.0:17", "b.0:17"] }),
            "e5",
            &edit_opts
        ),
        EditResult::Ok { .. }
    ));

    // 6. anyOf / oneOf / additionalProperties nested defaults populate cleanly.
    let union_val = json::json!({
        "nodes": {
            "card": {
                "type": "object",
                "properties": {
                    "config": {
                        "anyOf": [
                            {
                                "type": "object",
                                "properties": { "theme": { "type": "string", "default": "light" } },
                                "required": ["theme"]
                            },
                            { "type": "null" }
                        ]
                    },
                    "bag": {
                        "type": "object",
                        "additionalProperties": {
                            "type": "object",
                            "properties": { "enabled": { "type": "boolean", "default": true } }
                        }
                    }
                }
            }
        }
    });
    let union_schemas =
        tarnish_articulated::AttrSchemas::from_json(Some(&union_val)).expect("union attr schemas");
    let mut cfg = json::json!({});
    union_schemas.apply_attr_defaults(
        tarnish_articulated::TypeKind::Node,
        "card",
        "config",
        &mut cfg,
    );
    assert_eq!(cfg, json::json!({ "theme": "light" }));
    let mut bag = json::json!({ "k": {} });
    union_schemas.apply_attr_defaults(tarnish_articulated::TypeKind::Node, "card", "bag", &mut bag);
    assert_eq!(bag, json::json!({ "k": { "enabled": true } }));

    // 7. Update::from_json rejects malformed null/coerced fields at parse time.
    for bad_update in [
        json::json!({ "type": "changeMark", "fromId": { "bunchId": "b.0", "counter": 0 }, "mark": { "type": "bold" }, "action": "add" }),
        json::json!({ "type": "changeMark", "fromId": { "bunchId": "b.0", "counter": 0 }, "toId": null, "mark": "bold", "action": "add" }),
        json::json!({ "type": "replace", "range": { "type": "empty", "anchorId": null }, "intent": "bogus" }),
        json::json!({ "type": "replace", "range": { "type": "empty", "anchorId": null }, "structure": "yes" }),
        json::json!({ "type": "replace", "range": { "type": "empty", "anchorId": null }, "slice": null }),
        json::json!({ "type": "replace", "range": { "type": "empty", "anchorId": null }, "matches": null }),
        json::json!({ "type": "replace", "range": { "type": "empty", "anchorId": null } }),
        json::json!({
            "type": "replace",
            "range": {
                "type": "insert",
                "anchorId": null,
                "newId": { "bunchId": "b.0", "counter": 0 }
            },
            "slice": {}
        }),
        json::json!({
            "type": "replace",
            "range": {
                "type": "delete",
                "anchorId": { "bunchId": "b.0", "counter": 0 },
                "headInclId": { "bunchId": "b.0", "counter": 0 },
                "targetIds": [{ "bunchId": "b.0", "counter": 0, "count": 1 }],
                "expected": null
            }
        }),
    ] {
        assert!(
            tarnish_articulated::Update::from_json(&bad_update).is_err(),
            "expected Update::from_json to reject {bad_update}"
        );
    }
}

#[test]
fn streaming_xml_from_json_matches_node_from_json_on_edge_cases() {
    let mut nodes = tarnish::json::Map::new();
    nodes.insert("doc".into(), json::json!({ "content": "block+" }));
    nodes.insert(
        "paragraph".into(),
        json::json!({ "group": "block", "content": "inline*" }),
    );
    nodes.insert(
        "heading".into(),
        json::json!({
            "group": "block",
            "content": "inline*",
            "attrs": { "level": { "default": 1, "validate": "number" } }
        }),
    );
    nodes.insert("hr".into(), json::json!({ "group": "block" }));
    nodes.insert("text".into(), json::json!({ "group": "inline" }));

    let mut marks = tarnish::json::Map::new();
    marks.insert("bold".into(), json::json!({}));
    marks.insert("code".into(), json::json!({ "excludes": "_" }));

    let schema = tarnish::Schema::new(
        tarnish::SchemaSpec::from_json(&json::json!({
            "nodes": nodes,
            "marks": marks
        }))
        .expect("parse schema spec"),
    )
    .expect("compile schema");
    let xml_opts = tarnish_articulated::XmlOptions::default();

    // 1. Huge unvalidated id_list length returns Err cleanly without OOM/panic.
    let small_doc = json::json!({
        "type": "doc",
        "content": [{ "type": "paragraph", "content": [{ "type": "text", "text": "a" }] }]
    });
    let huge_ids = tarnish_articulated::IdList::from_compact_json_str(
        r#"{"bunchIds":["a"],"signedCounts":[1000000000000],"startCounterDeltas":[],"startCounterValues":[]}"#,
    )
    .expect("parse huge id list");
    assert!(
        tarnish_articulated::to_xml_from_json(&schema, &small_doc, &huge_ids, &xml_opts).is_err()
    );

    // 2. Adjacent equal-mark text nodes merge so split `]]>` escapes identically to Node::from_json + to_xml.
    let cdata_doc = json::json!({
        "type": "doc",
        "content": [{
            "type": "paragraph",
            "content": [
                { "type": "text", "text": "]]" },
                { "type": "text", "text": ">" }
            ]
        }]
    });
    let cdata_ids = tarnish_articulated::IdList::from_compact_json_str(
        r#"{"bunchIds":["a"],"signedCounts":[5],"startCounterDeltas":[],"startCounterValues":[]}"#,
    )
    .expect("parse ids");
    let parsed_doc = tarnish::Node::from_json(&schema, &cdata_doc).expect("from_json");
    let via_node = tarnish_articulated::to_xml(&parsed_doc, &cdata_ids, &xml_opts).expect("to_xml");
    let via_stream =
        tarnish_articulated::to_xml_from_json(&schema, &cdata_doc, &cdata_ids, &xml_opts)
            .expect("to_xml_from_json");
    assert_eq!(via_stream, via_node);
    assert!(via_stream.contains("]]&gt;"));

    // 3. AttributeSpec::validate (Validate::Types) is enforced identically to Node::from_json.
    let bad_attr_doc = json::json!({
        "type": "doc",
        "content": [{
            "type": "heading",
            "attrs": { "level": "not-a-number" },
            "content": [{ "type": "text", "text": "hi" }]
        }]
    });
    let ids4 = tarnish_articulated::IdList::from_compact_json_str(
        r#"{"bunchIds":["a"],"signedCounts":[4],"startCounterDeltas":[],"startCounterValues":[]}"#,
    )
    .expect("parse ids");
    assert!(tarnish::Node::from_json(&schema, &bad_attr_doc).is_err());
    assert!(
        tarnish_articulated::to_xml_from_json(&schema, &bad_attr_doc, &ids4, &xml_opts).is_err()
    );

    // 4. Marks preserve order/rank parity with Node::from_json without excludes filtering, and root marks are validated.
    let marks_doc = json::json!({
        "type": "doc",
        "content": [{
            "type": "paragraph",
            "content": [{
                "type": "text",
                "text": "x",
                "marks": [{ "type": "bold" }, { "type": "code" }]
            }]
        }]
    });
    let ids3 = tarnish_articulated::IdList::from_compact_json_str(
        r#"{"bunchIds":["a"],"signedCounts":[3],"startCounterDeltas":[],"startCounterValues":[]}"#,
    )
    .expect("parse ids");
    let parsed_marks = tarnish::Node::from_json(&schema, &marks_doc).expect("from_json marks");
    assert_eq!(
        tarnish_articulated::to_xml_from_json(&schema, &marks_doc, &ids3, &xml_opts)
            .expect("stream marks"),
        tarnish_articulated::to_xml(&parsed_marks, &ids3, &xml_opts).expect("node marks")
    );
    let bad_root_marks = json::json!({
        "type": "doc",
        "marks": [{ "type": "nonexistent" }],
        "content": []
    });
    let empty_ids = tarnish_articulated::IdList::from_compact_json_str(
        r#"{"bunchIds":[],"signedCounts":[],"startCounterDeltas":[],"startCounterValues":[]}"#,
    )
    .expect("parse empty ids");
    assert!(
        tarnish_articulated::to_xml_from_json(&schema, &bad_root_marks, &empty_ids, &xml_opts)
            .is_err()
    );

    // 5. Invalid leaf content is rejected identically to Node::from_json.
    let bad_leaf = json::json!({
        "type": "doc",
        "content": [{ "type": "hr", "content": "not-an-array" }]
    });
    let ids1 = tarnish_articulated::IdList::from_compact_json_str(
        r#"{"bunchIds":["a"],"signedCounts":[1],"startCounterDeltas":[],"startCounterValues":[]}"#,
    )
    .expect("parse ids");
    assert!(tarnish::Node::from_json(&schema, &bad_leaf).is_err());
    assert!(tarnish_articulated::to_xml_from_json(&schema, &bad_leaf, &ids1, &xml_opts).is_err());
}
