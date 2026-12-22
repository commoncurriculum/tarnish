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
        "expected": false,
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
    assert_eq!(updates[0]["expectedAbsent"], json::json!(true));
    assert!(
        updates[0]
            .as_object()
            .is_some_and(|m| !m.contains_key("expected"))
    );

    let apply_opts = ApplyOptions::new()
        .with_anchor(AnchorPolicy::Required)
        .with_targets(TargetsPolicy::Required);
    let ApplyResult::Ok { doc: after, .. } =
        apply_updates_atomic(&updates, &doc, &ids, &apply_opts)
    else {
        panic!("expected expectedAbsent update to apply cleanly");
    };
    assert_eq!(
        after
            .node_at(0)
            .expect("node_at")
            .and_then(|n| n.attrs().get("indent").map(|v| v.to_value())),
        Some(json::json!(2))
    );

    // Replaying the same expectedAbsent update against the already-indented doc must conflict.
    match apply_updates_atomic(&updates, &after, &ids, &apply_opts) {
        ApplyResult::Conflict { reason } => {
            assert!(
                reason.contains("attribute changed: indent"),
                "unexpected conflict reason: {reason}"
            );
        }
        other => panic!("expected Conflict, got: {other:?}"),
    }

    // Omitting both expected and expectedAbsent must conflict under TargetsPolicy::Required.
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

    // Providing both expected and expectedAbsent must conflict.
    let conflicting = vec![json::json!({
        "type": "nodeAttr",
        "elementId": { "bunchId": "base.0", "counter": 0 },
        "expected": 1,
        "expectedAbsent": true,
        "attr": "indent",
        "value": 2
    })];
    match apply_updates_atomic(&conflicting, &doc, &ids, &apply_opts) {
        ApplyResult::Conflict { reason } => {
            assert!(
                reason.contains("conflicting expected attribute: indent"),
                "unexpected conflict reason: {reason}"
            );
        }
        other => panic!("expected Conflict, got: {other:?}"),
    }
}
