//! Conformance suite generated directly from `commoncurriculum/articulated-ops` (the TypeScript
//! reference implementation). Locks `tarnish-articulated` to 1:1 parity on:
//! - `to_xml` (defaults, JSON attrs, escaping, mark coalescing across inline nodes, leaf blocks)
//! - All 7 `Xml.edit` ops (`replace`, `mark`, `set`, `insert`, `delete`, `split`, `join`, `rewrite`)
//! - Refusal cases
//! - Cross-replay of TypeScript-generated updates in Rust (`apply_updates_atomic`)

use tarnish::{Node, Schema, SchemaSpec, Value, json};
use tarnish_articulated::{
    AnchorPolicy, ApplyOptions, ApplyResult, EditOptions, EditResult, IdList, TargetsPolicy,
    XmlOptions, apply_updates_atomic, to_xml, to_xml_from_json, updates_from_edit,
};

const FIXTURE: &str = include_str!("fixtures/conformance.json");

fn load_fixture() -> Value {
    json::from_str(FIXTURE).expect("valid conformance.json")
}

fn load_schema(fixture: &Value) -> Schema {
    let spec = SchemaSpec::from_json(&fixture["schema"]).expect("schema spec");
    Schema::new(spec).expect("schema")
}

#[test]
fn xml_conformance_matches_articulated_ops_byte_for_byte() {
    let fixture = load_fixture();
    let schema = load_schema(&fixture);
    let cases = fixture["xml_cases"].as_array().expect("xml_cases");
    assert!(!cases.is_empty());

    for case in cases {
        let name = case["name"].as_str().expect("case name");
        let doc = Node::from_json(&schema, &case["doc"]).expect(name);
        let ids =
            IdList::from_compact_json_str(case["state"].as_str().expect("state")).expect(name);
        let expected = case["expected_xml"].as_str().expect("expected_xml");
        let actual = to_xml(&doc, &ids, &XmlOptions::default()).expect(name);
        assert_eq!(actual, expected, "XML mismatch in case `{name}`");
        let direct =
            to_xml_from_json(&schema, &case["doc"], &ids, &XmlOptions::default()).expect(name);
        assert_eq!(
            direct, expected,
            "to_xml_from_json mismatch in case `{name}`"
        );
    }
}

#[test]
fn edit_and_replay_conformance_matches_articulated_ops() {
    let fixture = load_fixture();
    let schema = load_schema(&fixture);
    let cases = fixture["edit_cases"].as_array().expect("edit_cases");
    assert!(!cases.is_empty());

    let edit_opts = EditOptions::new();
    let apply_opts = ApplyOptions::new()
        .with_anchor(AnchorPolicy::Required)
        .with_targets(TargetsPolicy::Optional);

    let mut failures = Vec::new();

    for case in cases {
        let name = case["name"].as_str().expect("case name");
        let doc = Node::from_json(&schema, &case["doc"]).expect(name);
        let ids =
            IdList::from_compact_json_str(case["state"].as_str().expect("state")).expect(name);
        let edit = &case["edit"];
        let expect_refused = case["expect_refused"].as_bool().unwrap_or(false);

        if expect_refused {
            match updates_from_edit(&doc, &ids, edit, "rs", &edit_opts) {
                EditResult::Refused { .. } => {}
                EditResult::Ok { updates, .. } => {
                    failures.push(format!(
                        "[{name}] expected Refused, got {} updates",
                        updates.len()
                    ));
                }
                _ => {}
            }
            continue;
        }

        let expected_doc = &case["expected_doc"];

        // 1. Cross-replay TS-generated updates through Rust's apply_updates_atomic
        let ts_updates = case["ts_updates"].as_array().expect("ts_updates");
        match apply_updates_atomic(ts_updates, &doc, &ids, &apply_opts) {
            ApplyResult::Ok { doc: after, .. } => {
                let actual_doc = after.to_json().to_value();
                if &actual_doc != expected_doc {
                    failures.push(format!(
                        "[{name}] TS-update cross-replay doc mismatch:\n  actual:   {actual_doc}\n  expected: {expected_doc}"
                    ));
                }
            }
            ApplyResult::Conflict { reason } => {
                failures.push(format!(
                    "[{name}] TS-update cross-replay conflicted: {reason}"
                ));
            }
            _ => {}
        }

        // 2. Run Rust's updates_from_edit and replay Rust's own updates
        match updates_from_edit(&doc, &ids, edit, "rs", &edit_opts) {
            EditResult::Refused { reason } => {
                failures.push(format!("[{name}] Rust updates_from_edit refused: {reason}"));
            }
            EditResult::Ok { updates, .. } => {
                match apply_updates_atomic(&updates, &doc, &ids, &apply_opts) {
                    ApplyResult::Ok { doc: after, .. } => {
                        let actual_doc = after.to_json().to_value();
                        if &actual_doc != expected_doc {
                            failures.push(format!(
                                "[{name}] Rust edit+replay doc mismatch:\n  actual:   {actual_doc}\n  expected: {expected_doc}"
                            ));
                        }
                    }
                    ApplyResult::Conflict { reason } => {
                        failures.push(format!("[{name}] Rust self-replay conflicted: {reason}"));
                    }
                    _ => {}
                }
            }
            _ => {}
        }
    }

    assert!(
        failures.is_empty(),
        "Conformance failures ({}):\n{}",
        failures.len(),
        failures.join("\n")
    );
}

#[test]
fn collab_conformance_matches_articulated_ops() {
    let fixture = load_fixture();
    let schema = load_schema(&fixture);
    let cases = fixture["collab_cases"].as_array().expect("collab_cases");
    assert!(!cases.is_empty());

    let edit_opts = EditOptions::new();

    for case in cases {
        let name = case["name"].as_str().expect("case name");
        let doc = Node::from_json(&schema, &case["doc"]).expect(name);
        let ids =
            IdList::from_compact_json_str(case["state"].as_str().expect("state")).expect(name);
        let require_anchor = case["require_anchor"].as_bool().expect("require_anchor");
        let expect_ok = case["expect_ok"].as_bool().expect("expect_ok");

        let apply_opts = ApplyOptions::new()
            .with_anchor(if require_anchor {
                AnchorPolicy::Required
            } else {
                AnchorPolicy::Optional
            })
            .with_targets(TargetsPolicy::Optional);

        let EditResult::Ok {
            updates: updates_a, ..
        } = updates_from_edit(&doc, &ids, &case["edit_a"], "ra", &edit_opts)
        else {
            panic!("[{name}] edit_a refused");
        };
        let EditResult::Ok {
            updates: updates_b, ..
        } = updates_from_edit(&doc, &ids, &case["edit_b"], "rb", &edit_opts)
        else {
            panic!("[{name}] edit_b refused");
        };

        let ApplyResult::Ok {
            doc: doc_a,
            id_list: ids_a,
        } = apply_updates_atomic(&updates_a, &doc, &ids, &apply_opts)
        else {
            panic!("[{name}] apply edit_a conflicted");
        };

        let roundtrip_ids =
            IdList::from_compact_json_str(&ids_a.save_compact_json_string()).expect(name);
        assert_eq!(
            roundtrip_ids.len(),
            doc_a.content().size(),
            "[{name}] id_list len"
        );

        match apply_updates_atomic(&updates_b, &doc_a, &roundtrip_ids, &apply_opts) {
            ApplyResult::Ok {
                doc: doc_ab,
                id_list: ids_ab,
            } => {
                assert!(expect_ok, "[{name}] expected conflict, but merged ok");
                assert_eq!(
                    doc_ab.to_json().to_value(),
                    case["expected_doc"],
                    "[{name}] merged doc mismatch"
                );
                let rt2 =
                    IdList::from_compact_json_str(&ids_ab.save_compact_json_string()).expect(name);
                assert_eq!(rt2.len(), doc_ab.content().size());
            }
            ApplyResult::Conflict { reason } => {
                assert!(
                    !expect_ok,
                    "[{name}] expected merge ok, got conflict: {reason}"
                );
            }
            _ => {}
        }
    }
}
