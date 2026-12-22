//! Tests for `DynamicHtml`, including security/OOM hardening and `htmlOptions` parity.

use std::collections::HashMap;

use tarnish::{Node, Value, json};
use tarnish_html::DynamicHtml;

fn sample_spec() -> Value {
    json::json!({
        "schema": {
            "nodes": {
                "doc": { "content": "block+" },
                "paragraph": { "group": "block", "content": "inline*" },
                "blockquote": { "group": "block", "content": "block+" },
                "heading": {
                    "group": "block",
                    "content": "inline*",
                    "attrs": { "level": { "default": 1 } }
                },
                "hardBreak": { "group": "inline", "inline": true },
                "linkInline": {
                    "group": "inline",
                    "inline": true,
                    "atom": true,
                    "attrs": {
                        "url": { "default": "" },
                        "title": { "default": null }
                    }
                },
                "standard": {
                    "group": "block",
                    "attrs": {
                        "standard": { "default": {} },
                        "emphasisLevel": { "default": null }
                    }
                },
                "flatListItemUnordered": {
                    "group": "block",
                    "content": "inline*",
                    "attrs": { "indent": { "hasDefault": true } }
                },
                "flatListItemTask": {
                    "group": "block",
                    "content": "inline*",
                    "attrs": {
                        "indent": { "hasDefault": true },
                        "checked": { "default": false }
                    }
                },
                "text": { "group": "inline" }
            },
            "marks": {
                "strong": {},
                "link": {
                    "attrs": {
                        "href": {},
                        "renderAs": { "default": null }
                    }
                },
                "highlight": { "attrs": { "color": { "default": null } } }
            }
        },
        "toDOM": {
            "nodes": {
                "paragraph": ["p", 0],
                "blockquote": ["blockquote", 0],
                "heading": ["h${level}", 0],
                "hardBreak": ["br"],
                "linkInline": [
                    "a",
                    { "href": { "$attr": "url" } },
                    { "$text": "title", "$fallbackAttr": "url" }
                ],
                "standard": [
                    "div",
                    {
                        "class": "standard-row",
                        "data-standard": { "$attr": "standard", "json": true },
                        "data-emphasis-level": { "$attr": "emphasisLevel" }
                    },
                    { "$if": "emphasisLevel", "eq": "STARRED", "then": ["span", { "class": "standard-star" }, "★ "] },
                    ["span", { "class": "standard-code" }, { "$text": "standard.code", "$fallback": "" }],
                    ["span", {}, { "$text": "standard.statement", "$fallback": "" }],
                    [
                        "span",
                        { "class": "standard-set-info" },
                        {
                            "$concat": [
                                { "$text": "standard.jurisdiction", "$fallback": "" },
                                ". ",
                                { "$text": "standard.subject", "$fallback": "" },
                                ". ",
                                { "$text": "standard.grades", "$fallback": "" }
                            ]
                        }
                    ]
                ],
                "flatListItemUnordered": ["li", 0],
                "flatListItemTask": ["li", 0]
            },
            "marks": {
                "strong": ["strong", 0],
                "link": [
                    "a",
                    {
                        "href": { "$attr": "href" },
                        "data-render-as": {
                            "$attr": "renderAs",
                            "clampEnum": { "allowed": ["hyperlink", "block"], "default": "hyperlink" }
                        }
                    },
                    0
                ],
                "highlight": [
                    "mark",
                    {
                        "data-color": { "$attr": "color" },
                        "style": {
                            "$style": {
                                "background-color": "color",
                                "color": { "$lit": "inherit" }
                            }
                        }
                    },
                    0
                ]
            }
        },
        "parseDOM": {
            "nodes": {
                "paragraph": [{ "tag": "p" }],
                "blockquote": [{ "tag": "blockquote" }],
                "heading": [
                    { "tag": "h1", "attrs": { "level": 1 } },
                    { "tag": "h2", "attrs": { "level": 2 } }
                ]
            },
            "marks": {
                "strong": [{ "tag": "strong" }, { "tag": "b" }],
                "link": [{
                    "tag": "a[href]",
                    "getAttrs": {
                        "forbidAttr": ["data-ignore"],
                        "extract": { "href": { "attr": "href" } }
                    }
                }],
                "highlight": [{
                    "tag": "mark",
                    "getAttrs": {
                        "extract": { "color": { "style": "background-color" } }
                    }
                }]
            }
        },
        "htmlOptions": {
            "trailingBreak": {
                "html": "<br data-external-trailing-break=\"\">",
                "emptyFallbackHtml": "<p><br data-external-trailing-break=\"\"></p>"
            },
            "flatLists": {
                "flatListItemUnordered": { "tag": "ul", "listStyleType": "disc", "task": false },
                "flatListItemTask": { "tag": "ul", "listStyleType": "none", "task": true }
            }
        }
    })
}

#[test]
fn round_trips_dynamic_html_and_clamps_null_enum_default() {
    let html_engine = DynamicHtml::from_json(&sample_spec()).expect("compile dynamic html");
    let input = r#"<h2>Title</h2><p>Read <b>carefully</b> and visit <a href="https://example.com">docs</a>.</p>"#;
    let doc = html_engine.parse_html(input).expect("parse html");
    let out = html_engine.to_html(&doc).expect("to html");
    assert_eq!(
        out,
        r#"<h2>Title</h2><p>Read <strong>carefully</strong> and visit <a href="https://example.com" data-render-as="hyperlink">docs</a>.</p>"#
    );
}

#[test]
fn respects_forbid_attr_and_sanitizes_css_style_injection() {
    let html_engine = DynamicHtml::from_json(&sample_spec()).expect("compile dynamic html");
    let input = r#"<p><a href="https://x.test" data-ignore="1">plain</a> <mark style="background-color: yellow">hi</mark></p>"#;
    let doc = html_engine.parse_html(input).expect("parse html");
    let out = html_engine.to_html(&doc).expect("to html");
    assert_eq!(
        out,
        r#"<p>plain <mark data-color="yellow" style="background-color: yellow; color: inherit;">hi</mark></p>"#
    );

    // Malicious CSS property injection in highlight color must NOT emit an inline style attribute.
    let evil_doc = Node::from_json(
        html_engine.schema(),
        &json::json!({
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [{
                    "type": "text",
                    "text": "xss",
                    "marks": [{
                        "type": "highlight",
                        "attrs": { "color": "yellow; background-image: url(https://evil.test)" }
                    }]
                }]
            }]
        }),
    )
    .expect("evil doc");
    let evil_html = html_engine.to_html(&evil_doc).expect("render");
    assert!(
        !evil_html.contains("style="),
        "injected CSS must be stripped: {evil_html}"
    );
}

#[test]
fn rejects_html_tag_injection_in_interpolated_tag_names() {
    let html_engine = DynamicHtml::from_json(&sample_spec()).expect("compile");
    let evil_doc = Node::from_json(
        html_engine.schema(),
        &json::json!({
            "type": "doc",
            "content": [{
                "type": "heading",
                "attrs": { "level": "1><script>alert(1)</script><h1" },
                "content": [{ "type": "text", "text": "boom" }]
            }]
        }),
    )
    .expect("doc");
    assert!(
        html_engine.to_html(&evil_doc).is_err(),
        "interpolated tag injection must fail validation"
    );
}

#[test]
fn handles_huge_flat_list_indent_without_oom_and_recurses_into_containers() {
    let engine = DynamicHtml::from_json(&sample_spec()).expect("compile");
    let doc = Node::from_json(
        engine.schema(),
        &json::json!({
            "type": "doc",
            "content": [
                { "type": "paragraph" },
                { "type": "blockquote", "content": [
                    { "type": "paragraph" },
                    { "type": "flatListItemUnordered", "attrs": { "indent": 999_999_999 }, "content": [{ "type": "text", "text": "huge" }] }
                ]},
                { "type": "paragraph", "content": [{ "type": "linkInline", "attrs": { "url": "https://ex.com", "title": null } }] },
                { "type": "standard", "attrs": {
                    "standard": { "id": "s1", "code": "CC.1", "statement": "Learn", "jurisdiction": "US", "subject": "Math", "grades": "3" },
                    "emphasisLevel": "STARRED"
                }},
                { "type": "flatListItemUnordered", "content": [{ "type": "text", "text": "top0" }] },
                { "type": "flatListItemUnordered", "attrs": { "indent": 2 }, "content": [{ "type": "text", "text": "jump2" }] },
                { "type": "flatListItemUnordered", "content": [{ "type": "text", "text": "back0" }] },
                { "type": "flatListItemTask", "attrs": { "checked": true }, "content": [
                    { "type": "text", "text": "A & B" },
                    { "type": "linkInline", "attrs": { "url": "https://x.com", "title": "X" } }
                ]},
                { "type": "flatListItemTask", "attrs": { "checked": false } }
            ]
        }),
    )
    .expect("doc");

    let html = engine.to_html(&doc).expect("html");
    assert!(
        html.contains(r#"<p><br data-external-trailing-break=""></p>"#),
        "got: {html}"
    );
    assert!(
        html.contains(r#"<blockquote><p><br data-external-trailing-break=""></p><ul style="margin-bottom: 0; list-style-type: disc;"><li>huge</li></ul></blockquote>"#),
        "got: {html}"
    );
    assert!(html.contains(r#"<p><a href="https://ex.com">https://ex.com</a><br data-external-trailing-break=""></p>"#), "got: {html}");
    assert!(html.contains(r#"<span class="standard-star">★ </span><span class="standard-code">CC.1</span><span>Learn</span><span class="standard-set-info">US. Math. 3</span>"#), "got: {html}");
    assert!(html.contains(r#"<ul style="margin-bottom: 0; list-style-type: disc;"><li>top0</li><li>back0</li></ul><ul style="margin-bottom: 0; list-style-type: disc;"><li>jump2</li></ul>"#), "got: {html}");
    assert!(
        html.contains(r#"aria-label="Task item checkbox for A &amp; B""#),
        "got: {html}"
    );
    assert!(
        html.contains(r#"aria-label="Task item checkbox for empty task item""#),
        "got: {html}"
    );

    // Generic std::collections::HashMap works with to_html_children and returns Vec<Option<String>>.
    let children = engine
        .to_html_children(&doc, &HashMap::new(), "", "")
        .expect("children");
    assert_eq!(children.len(), 9);
    // `standard` is a leaf node (no content) -> None
    assert!(children[3].is_none());
    assert!(children[0].is_some());
}

#[test]
fn attr_text_never_injects_raw_elements_and_holeless_block_marks_preserve_children() {
    let spec = json::json!({
        "schema": {
            "nodes": {
                "doc": { "content": "block+" },
                "box": { "group": "block", "content": "paragraph+", "marks": "wrap" },
                "paragraph": { "group": "block", "content": "inline*" },
                "badge": { "group": "inline", "inline": true, "atom": true, "attrs": { "label": { "default": "" } } },
                "dyn": { "group": "block", "content": "inline*", "attrs": { "tag": { "default": "p" } } },
                "text": { "group": "inline" }
            },
            "marks": {
                "wrap": {}
            }
        },
        "toDOM": {
            "nodes": {
                "box": ["section", 0],
                "paragraph": ["p", 0],
                "badge": ["span", { "$text": "label" }],
                "dyn": ["${tag}", 0]
            },
            "marks": {
                "wrap": ["aside"]
            }
        },
        "parseDOM": { "nodes": {}, "marks": {} },
        "htmlOptions": {
            "trailingBreak": {
                "html": "<br data-external-trailing-break=\"\">",
                "emptyFallbackHtml": "<p><br data-external-trailing-break=\"\"></p>"
            }
        }
    });
    let engine = DynamicHtml::from_json(&spec).expect("compile");

    // 1. Array-valued attribute in {$text} must render as escaped text, never as a DOM element.
    let xss_doc = Node::from_json(
        engine.schema(),
        &json::json!({
            "type": "doc",
            "content": [{
                "type": "paragraph",
                "content": [{
                    "type": "badge",
                    "attrs": { "label": ["script", "alert(1)"] }
                }]
            }]
        }),
    )
    .expect("xss doc");
    let rendered = engine.to_html(&xss_doc).expect("render");
    assert!(
        !rendered.contains("<script"),
        "XSS element injected: {rendered}"
    );
    assert!(
        rendered.contains("<span>[&quot;script&quot;,&quot;alert(1)&quot;]</span>")
            || rendered.contains(r#"<span>["script","alert(1)"]</span>"#),
        "got: {rendered}"
    );

    // 2. Hole-less mark on a container block must still emit children under htmlOptions.
    let marked_doc = Node::from_json(
        engine.schema(),
        &json::json!({
            "type": "doc",
            "content": [{
                "type": "box",
                "marks": [{ "type": "wrap" }],
                "content": [{
                    "type": "paragraph",
                    "content": [{ "type": "text", "text": "inside" }]
                }]
            }]
        }),
    )
    .expect("marked doc");
    let marked_html = engine.to_html(&marked_doc).expect("render marked");
    assert_eq!(
        marked_html,
        "<aside><section><p>inside</p></section></aside>"
    );

    // 3. Unclamped ${tag} rejects all raw-text and dangerous HTML tags (case-insensitively).
    for bad_tag in [
        "script",
        "XMP",
        "xmp",
        "noembed",
        "noframes",
        "plaintext",
        "svg",
        "template",
    ] {
        let bad_doc = Node::from_json(
            engine.schema(),
            &json::json!({
                "type": "doc",
                "content": [{
                    "type": "dyn",
                    "attrs": { "tag": bad_tag },
                    "content": [{ "type": "text", "text": "alert(1)" }]
                }]
            }),
        )
        .expect("bad tag doc");
        assert!(
            engine.to_html(&bad_doc).is_err(),
            "expected unclamped tag {bad_tag:?} to be rejected"
        );
    }

    // 4. Spanning marks coalesce across adjacent plain siblings under htmlOptions.
    let sibling_marks_doc = Node::from_json(
        engine.schema(),
        &json::json!({
            "type": "doc",
            "content": [
                { "type": "paragraph", "marks": [{ "type": "wrap" }], "content": [{ "type": "text", "text": "a" }] },
                { "type": "paragraph", "marks": [{ "type": "wrap" }], "content": [{ "type": "text", "text": "b" }] }
            ]
        }),
    )
    .expect("sibling marks doc");
    assert_eq!(
        engine.to_html(&sibling_marks_doc).expect("render siblings"),
        "<aside><p>a</p><p>b</p></aside>"
    );

    // 5. Top-level non-element toDOM specs, void/raw-text flatLists tags, and mistyped parseDOM tag are rejected at compile time.
    for bad_to_dom in [
        json::json!({ "$text": "label" }),
        json::json!({ "$if": "label", "then": ["div", 0] }),
    ] {
        let bad_spec = json::json!({
            "schema": {
                "nodes": {
                    "doc": { "content": "paragraph+" },
                    "paragraph": { "content": "text*", "attrs": { "label": { "default": "" } } },
                    "text": {}
                },
                "marks": {}
            },
            "toDOM": { "nodes": { "paragraph": bad_to_dom.clone() }, "marks": {} },
            "parseDOM": { "nodes": {}, "marks": {} }
        });
        assert!(
            DynamicHtml::from_json(&bad_spec).is_err(),
            "expected non-element root toDOM {bad_to_dom} to fail compile"
        );
    }

    for bad_list_tag in ["br", "script"] {
        let bad_list_spec = json::json!({
            "schema": {
                "nodes": {
                    "doc": { "content": "item+" },
                    "item": { "content": "text*" },
                    "text": {}
                },
                "marks": {}
            },
            "toDOM": { "nodes": { "item": ["li", 0] }, "marks": {} },
            "parseDOM": { "nodes": {}, "marks": {} },
            "htmlOptions": {
                "flatLists": { "item": { "tag": bad_list_tag, "listStyleType": "disc" } }
            }
        });
        assert!(
            DynamicHtml::from_json(&bad_list_spec).is_err(),
            "expected flatLists tag {bad_list_tag:?} to fail compile"
        );
    }

    let mistyped_parse_tag = json::json!({
        "schema": {
            "nodes": { "doc": { "content": "paragraph+" }, "paragraph": { "content": "text*" }, "text": {} },
            "marks": {}
        },
        "toDOM": { "nodes": { "paragraph": ["p", 0] }, "marks": {} },
        "parseDOM": { "nodes": { "paragraph": [{ "tag": 123 }] }, "marks": {} }
    });
    let err = DynamicHtml::from_json(&mistyped_parse_tag)
        .expect_err("mistyped parseDOM tag must fail")
        .to_string();
    assert!(
        err.contains("\"tag\" must be a string"),
        "unexpected error: {err}"
    );
}
